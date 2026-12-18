#include "nnue.hpp"
#include "petir.hpp"
#include <algorithm>
#include <bit>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <iterator>
#include <memory>
#include <vector>
#include <immintrin.h>

namespace petir_nnue {
bool enabled = true;
// The net built into the executable (generated from PETIR_NNUE_FILE by CMake).
extern const unsigned char embeddedNet[];
extern const std::size_t embeddedNetSize;

namespace {
constexpr int inputCount = 768;
constexpr int hiddenSize = 256;
constexpr int otherSideOffset = 384;     // first input of the other side's pieces
constexpr std::int64_t qa = 255;         // first-layer quantisation, also where the activation clips
constexpr std::int64_t qb = 64;          // output-layer quantisation
constexpr std::int64_t evalScale = 400;  // centipawns per unit of net output

struct alignas(64) Net {
    std::int16_t featureWeights[inputCount][hiddenSize];
    std::int16_t featureBias[hiddenSize];
    std::int16_t outputWeights[2 * hiddenSize];  // side to move's accumulator first
    std::int16_t outputBias;
};
constexpr std::size_t netBytes = sizeof(std::int16_t) * (inputCount * hiddenSize + hiddenSize + 2 * hiddenSize + 1);
Net net;

// First-layer sums from both sides' views, and the board they were built for.
struct alignas(64) Accumulators {
    std::int16_t white[hiddenSize];
    std::int16_t black[hiddenSize];
    std::int8_t board[64];
};
// The accumulators of the last evaluated position. Every evaluation brings
// them up to date by the squares that changed, so after a move only two to
// four squares are worked on. The sums are exact integer sums that never
// overflow (loadNet checks the weights), so the order of updates does not
// matter and they always equal sums built from scratch.
Accumulators lastEvaluated;

// The input of a piece (+1..+6 White, -1..-6 Black, as in tdata::board) on a
// square, seen from White's and from Black's side.
int whiteInput(int piece, int square) {
    return piece > 0 ? 64 * (piece - 1) + square : otherSideOffset + 64 * (-piece - 1) + square;
}
int blackInput(int piece, int square) {
    return piece < 0 ? 64 * (-piece - 1) + (square ^ 56) : otherSideOffset + 64 * (piece - 1) + (square ^ 56);
}

#if defined(__AVX2__)
using Vector = __m256i;
inline Vector loadVector(const std::int16_t* values) { return _mm256_load_si256(reinterpret_cast<const Vector*>(values)); }
inline void storeVector(std::int16_t* values, Vector vector) { _mm256_store_si256(reinterpret_cast<Vector*>(values), vector); }
inline Vector add16(Vector left, Vector right) { return _mm256_add_epi16(left, right); }
inline Vector subtract16(Vector left, Vector right) { return _mm256_sub_epi16(left, right); }
inline Vector add32(Vector left, Vector right) { return _mm256_add_epi32(left, right); }
inline Vector clipped(Vector values) { return _mm256_min_epi16(_mm256_max_epi16(values, _mm256_setzero_si256()), _mm256_set1_epi16(qa)); }
inline Vector multiply16(Vector left, Vector right) { return _mm256_mullo_epi16(left, right); }
inline Vector multiplyAddPairs(Vector left, Vector right) { return _mm256_madd_epi16(left, right); }
inline Vector zeroVector() { return _mm256_setzero_si256(); }
#else
using Vector = __m128i;
inline Vector loadVector(const std::int16_t* values) { return _mm_load_si128(reinterpret_cast<const Vector*>(values)); }
inline void storeVector(std::int16_t* values, Vector vector) { _mm_store_si128(reinterpret_cast<Vector*>(values), vector); }
inline Vector add16(Vector left, Vector right) { return _mm_add_epi16(left, right); }
inline Vector subtract16(Vector left, Vector right) { return _mm_sub_epi16(left, right); }
inline Vector add32(Vector left, Vector right) { return _mm_add_epi32(left, right); }
inline Vector clipped(Vector values) { return _mm_min_epi16(_mm_max_epi16(values, _mm_setzero_si128()), _mm_set1_epi16(qa)); }
inline Vector multiply16(Vector left, Vector right) { return _mm_mullo_epi16(left, right); }
inline Vector multiplyAddPairs(Vector left, Vector right) { return _mm_madd_epi16(left, right); }
inline Vector zeroVector() { return _mm_setzero_si128(); }
#endif
constexpr int vectorValues = sizeof(Vector) / sizeof(std::int16_t);

void addInput(std::int16_t* accumulator, int input) {
    const std::int16_t* row = net.featureWeights[input];
    for (int index = 0; index < hiddenSize; index += vectorValues) {
        storeVector(accumulator + index, add16(loadVector(accumulator + index), loadVector(row + index)));
    }
}

void subtractInput(std::int16_t* accumulator, int input) {
    const std::int16_t* row = net.featureWeights[input];
    for (int index = 0; index < hiddenSize; index += vectorValues) {
        storeVector(accumulator + index, subtract16(loadVector(accumulator + index), loadVector(row + index)));
    }
}

void addPiece(Accumulators& accumulators, int piece, int square) {
    addInput(accumulators.white, whiteInput(piece, square));
    addInput(accumulators.black, blackInput(piece, square));
}

void removePiece(Accumulators& accumulators, int piece, int square) {
    subtractInput(accumulators.white, whiteInput(piece, square));
    subtractInput(accumulators.black, blackInput(piece, square));
}

void clearAccumulators(Accumulators& accumulators) {
    std::memcpy(accumulators.white, net.featureBias, sizeof(accumulators.white));
    std::memcpy(accumulators.black, net.featureBias, sizeof(accumulators.black));
    std::memset(accumulators.board, 0, sizeof(accumulators.board));
}

// Bit n set when square n holds different pieces on the two boards.
std::uint64_t changedSquares(const std::int8_t* board, const std::int8_t* otherBoard) {
    std::uint64_t sameSquares = 0;
    for (int part = 0; part < 4; ++part) {
        const __m128i left = _mm_loadu_si128(reinterpret_cast<const __m128i*>(board + 16 * part));
        const __m128i right = _mm_loadu_si128(reinterpret_cast<const __m128i*>(otherBoard + 16 * part));
        const auto equalBytes = static_cast<std::uint16_t>(_mm_movemask_epi8(_mm_cmpeq_epi8(left, right)));
        sameSquares |= std::uint64_t(equalBytes) << (16 * part);
    }
    return ~sameSquares;
}

void updateToBoard(Accumulators& accumulators, const std::int8_t* board) {
    for (std::uint64_t changed = changedSquares(board, accumulators.board); changed; changed &= changed - 1) {
        const int square = std::countr_zero(changed);
        if (accumulators.board[square]) removePiece(accumulators, accumulators.board[square], square);
        if (board[square]) addPiece(accumulators, board[square], square);
        accumulators.board[square] = board[square];
    }
}

// Output layer: sum of clip(x)^2 * weight over both accumulators, then the
// quantisation is taken out. Each 32-bit lane collects at most 32 pairs of
// products below 255 * 255 * 127, so no lane overflows.
std::int32_t output(const std::int16_t* sideToMove, const std::int16_t* otherSide) {
    Vector sum = zeroVector();
    auto addHalf = [&sum](const std::int16_t* accumulator, const std::int16_t* weights) {
        for (int index = 0; index < hiddenSize; index += vectorValues) {
            const Vector value = clipped(loadVector(accumulator + index));
            // value * weight fits in 16 bits (loadNet checks |weight| <= 127);
            // madd multiplies by value once more and adds pairs into 32 bits.
            sum = add32(sum, multiplyAddPairs(multiply16(value, loadVector(weights + index)), value));
        }
    };
    addHalf(sideToMove, net.outputWeights);
    addHalf(otherSide, net.outputWeights + hiddenSize);
    alignas(32) std::int32_t lanes[sizeof(Vector) / sizeof(std::int32_t)];
    std::memcpy(lanes, &sum, sizeof(lanes));
    std::int64_t total = 0;
    for (const std::int32_t lane : lanes) total += lane;
    total /= qa;
    total += net.outputBias;
    total *= evalScale;
    total /= qa * qb;
    return static_cast<std::int32_t>(total);
}

std::int32_t outputFor(const Accumulators& accumulators, std::int32_t sideToMove) {
    return sideToMove == petir_header::whiteSide ? output(accumulators.white, accumulators.black)
                                                 : output(accumulators.black, accumulators.white);
}

struct EmbeddedNetLoader {
    EmbeddedNetLoader() {
        std::string error;
        if (!loadNet(embeddedNet, embeddedNetSize, error)) {
            std::cerr << "built-in NNUE net: " << error << '\n';
            std::abort();
        }
    }
} embeddedNetLoader;
}

bool loadNet(const unsigned char* data, std::size_t size, std::string& error) {
    if (size < netBytes || size - netBytes >= 64) {
        error = "net has " + std::to_string(size) + " bytes, expected " + std::to_string(netBytes) + " plus up to 63 bytes of padding";
        return false;
    }
    auto candidate = std::make_unique<Net>();
    const unsigned char* reader = data;
    auto read = [&reader](void* target, std::size_t bytes) {
        std::memcpy(target, reader, bytes);
        reader += bytes;
    };
    read(candidate->featureWeights, sizeof(candidate->featureWeights));
    read(candidate->featureBias, sizeof(candidate->featureBias));
    read(candidate->outputWeights, sizeof(candidate->outputWeights));
    read(&candidate->outputBias, sizeof(candidate->outputBias));
    // The sums must stay exact in 16 bits: bias plus 32 pieces, and the output
    // layer's clip(x) * weight.
    auto largest = [](const std::int16_t* values, std::size_t count) {
        int result = 0;
        for (std::size_t index = 0; index < count; ++index) result = std::max(result, std::abs(int(values[index])));
        return result;
    };
    const int accumulatorBound = largest(candidate->featureBias, hiddenSize) + 32 * largest(&candidate->featureWeights[0][0], inputCount * hiddenSize);
    if (accumulatorBound > 32767) {
        error = "first-layer weights too large for 16-bit sums (bound " + std::to_string(accumulatorBound) + ")";
        return false;
    }
    if (largest(candidate->outputWeights, 2 * hiddenSize) > 127) {
        error = "output weights outside -127..127";
        return false;
    }
    net = *candidate;
    clearAccumulators(lastEvaluated);
    return true;
}

bool loadNetFile(const std::string& path, std::string& error) {
    std::ifstream file(path, std::ios::binary);
    if (!file) {
        error = "cannot open " + path;
        return false;
    }
    const std::vector<unsigned char> data{std::istreambuf_iterator<char>(file), std::istreambuf_iterator<char>()};
    return loadNet(data.data(), data.size(), error);
}

std::int32_t evaluate(const petir_header::tdata& position, std::int32_t sideToMove) {
    updateToBoard(lastEvaluated, position.board.values);
#ifdef PETIR_NNUE_VERIFY
    if (outputFor(lastEvaluated, sideToMove) != evaluateFromScratch(position, sideToMove)) {
        std::cerr << "NNUE accumulators differ from a fresh build\n";
        std::abort();
    }
#endif
    return outputFor(lastEvaluated, sideToMove);
}

std::int32_t evaluateFromScratch(const petir_header::tdata& position, std::int32_t sideToMove) {
    auto fresh = std::make_unique<Accumulators>();
    clearAccumulators(*fresh);
    updateToBoard(*fresh, position.board.values);
    return outputFor(*fresh, sideToMove);
}
}
