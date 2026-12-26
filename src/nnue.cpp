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
// Vector code for x86 (AVX2 or SSE2) or ARM NEON (Apple M1). PETIR_PORTABLE
// asks for plain C++ instead, which other CPUs use, so it can be checked on
// x64 as well. PETIR_NEON_MOCK (tests only, tools/neon_check) builds the NEON
// code on x64 against plain C++ stand-ins for the intrinsics.
#if defined(PETIR_PORTABLE)
#elif defined(__ARM_NEON) || defined(PETIR_NEON_MOCK)
#define PETIR_NNUE_NEON 1
#include <arm_neon.h>
#elif defined(__AVX2__) || defined(__SSE2__) || defined(_M_X64)
#define PETIR_NNUE_X86 1
#include <immintrin.h>
#endif

namespace petir_nnue {
bool enabled = true;
// The net built into the executable (generated from PETIR_NNUE_FILE by CMake).
extern const unsigned char embeddedNet[];
extern const std::size_t embeddedNetSize;

namespace {
constexpr int inputCount = 768;
#ifndef PETIR_NNUE_HIDDEN
#define PETIR_NNUE_HIDDEN 256
#endif
constexpr int hiddenSize = PETIR_NNUE_HIDDEN;  // accumulator width, set by CMake (256, 512 or 1024)
constexpr int otherSideOffset = 384;     // first input of the other side's pieces
constexpr std::int64_t qa = 255;         // first-layer quantisation, also where the activation clips
constexpr std::int64_t qb = 64;          // output-layer quantisation
constexpr std::int64_t evalScale = 400;  // centipawns per unit of net output

// The output layer is picked by the number of pieces on the board, kings and
// pawns included: bucket = (pieces - 2) / ceil(32 / buckets), as bullet's
// MaterialCount picks it (8 buckets: 2-5 pieces bucket 0, ..., 30-32
// bucket 7). The bucket count is read from the net's size; petir256a has one.
constexpr int maxOutputBuckets = 8;

struct alignas(64) Net {
    std::int16_t featureWeights[inputCount][hiddenSize];
    std::int16_t featureBias[hiddenSize];
    std::int16_t outputWeights[maxOutputBuckets][2 * hiddenSize];  // side to move's accumulator first
    std::int16_t outputBias[maxOutputBuckets];
    int outputBuckets;
    int piecesPerBucket;
};
constexpr std::size_t firstLayerBytes = sizeof(std::int16_t) * (inputCount * hiddenSize + hiddenSize);
constexpr std::size_t bucketBytes = sizeof(std::int16_t) * (2 * hiddenSize + 1);
Net net;

// First-layer sums from both sides' views, and the board they were built for.
struct alignas(64) Accumulators {
    std::int16_t white[hiddenSize];
    std::int16_t black[hiddenSize];
    std::int8_t board[64];
};
// One slot per search ply, holding the accumulators of the last position
// evaluated at that ply, plus a slot for callers outside the search (ply < 0).
// An evaluation at ply p starts from whichever of the slots p, p - 1, p - 2
// and the last one written differs from the board in the fewest squares
// (usually the previous sibling or the parent, two to four squares), and
// writes the result into slot p. The sums are exact integer sums that never
// overflow (loadNet checks the weights), so the order of updates does not
// matter and every slot always equals sums built from scratch for its board.
constexpr int plySlots = 64;               // plies 0..63; deeper plies share slot 63
constexpr int outsideSearchSlot = plySlots;
Accumulators slots[plySlots + 1];
int lastWritten = outsideSearchSlot;

// The input of a piece (+1..+6 White, -1..-6 Black, as in tdata::board) on a
// square, seen from White's and from Black's side.
int whiteInput(int piece, int square) {
    return piece > 0 ? 64 * (piece - 1) + square : otherSideOffset + 64 * (-piece - 1) + square;
}
int blackInput(int piece, int square) {
    return piece < 0 ? 64 * (-piece - 1) + (square ^ 56) : otherSideOffset + 64 * (piece - 1) + (square ^ 56);
}

// Output layer: sum of clip(x)^2 * weight over both accumulators, then the
// quantisation is taken out (output below). The plain C++ code builds the sum
// per chunk of 256 values; a chunk sum is below 256 * 255 * 255 * 127 < 2^31.
constexpr int outputChunk = 256;
static_assert(hiddenSize % outputChunk == 0);

#if defined(PETIR_NNUE_X86) || defined(PETIR_NNUE_NEON)
#if defined(PETIR_NNUE_NEON)
using Vector = int16x8_t;
inline Vector loadVector(const std::int16_t* values) { return vld1q_s16(values); }
inline void storeVector(std::int16_t* values, Vector vector) { vst1q_s16(values, vector); }
inline Vector add16(Vector left, Vector right) { return vaddq_s16(left, right); }
inline Vector subtract16(Vector left, Vector right) { return vsubq_s16(left, right); }
#elif defined(__AVX2__)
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

// Registers worked on at once: a block of the accumulator is loaded once,
// gets every removed and added row, and is stored once.
constexpr int blockVectors = 8;
constexpr int blockValues = blockVectors * vectorValues;
static_assert(hiddenSize % blockValues == 0);

// target = base - removed rows + added rows (target may be base).
void applyRows(const std::int16_t* base, std::int16_t* target, const int* removed, int removedCount, const int* added, int addedCount) {
    for (int block = 0; block < hiddenSize; block += blockValues) {
        Vector values[blockVectors];
        for (int part = 0; part < blockVectors; ++part) values[part] = loadVector(base + block + part * vectorValues);
        for (int index = 0; index < removedCount; ++index) {
            const std::int16_t* row = net.featureWeights[removed[index]] + block;
            for (int part = 0; part < blockVectors; ++part) values[part] = subtract16(values[part], loadVector(row + part * vectorValues));
        }
        for (int index = 0; index < addedCount; ++index) {
            const std::int16_t* row = net.featureWeights[added[index]] + block;
            for (int part = 0; part < blockVectors; ++part) values[part] = add16(values[part], loadVector(row + part * vectorValues));
        }
        for (int part = 0; part < blockVectors; ++part) storeVector(target + block + part * vectorValues, values[part]);
    }
}
#endif

#if defined(PETIR_NNUE_X86)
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

// Number of occupied squares.
int occupiedSquares(const std::int8_t* board) {
    std::uint64_t emptySquares = 0;
    for (int part = 0; part < 4; ++part) {
        const __m128i squares = _mm_loadu_si128(reinterpret_cast<const __m128i*>(board + 16 * part));
        const auto emptyBytes = static_cast<std::uint16_t>(_mm_movemask_epi8(_mm_cmpeq_epi8(squares, _mm_setzero_si128())));
        emptySquares |= std::uint64_t(emptyBytes) << (16 * part);
    }
    return 64 - std::popcount(emptySquares);
}

// Sum of clip(x)^2 * weight over one accumulator. A 32-bit lane collects
// hiddenSize / lanes products below 255 * 255 * 127, so it cannot overflow
// before the lanes are added into the 64-bit total.
constexpr int outputLanes = sizeof(Vector) / sizeof(std::int32_t);
static_assert(std::int64_t(hiddenSize / outputLanes) * qa * qa * 127 < (std::int64_t(1) << 31));
static_assert(hiddenSize % (4 * vectorValues) == 0);
std::int64_t outputHalf(const std::int16_t* accumulator, const std::int16_t* weights) {
    // value * weight fits in 16 bits (loadNet checks |weight| <= 127); it is
    // then multiplied by value once more.
    auto addTo = [&](Vector sum, int index) {
        const Vector value = clipped(loadVector(accumulator + index));
        return add32(sum, multiplyAddPairs(multiply16(value, loadVector(weights + index)), value));
    };
    Vector sum0 = zeroVector(), sum1 = sum0, sum2 = sum0, sum3 = sum0;
    for (int index = 0; index < hiddenSize; index += 4 * vectorValues) {
        sum0 = addTo(sum0, index);
        sum1 = addTo(sum1, index + vectorValues);
        sum2 = addTo(sum2, index + 2 * vectorValues);
        sum3 = addTo(sum3, index + 3 * vectorValues);
    }
    const Vector sum = add32(add32(sum0, sum1), add32(sum2, sum3));
    alignas(32) std::int32_t lanes[outputLanes];
    std::memcpy(lanes, &sum, sizeof(lanes));
    std::int64_t total = 0;
    for (const std::int32_t lane : lanes) total += lane;
    return total;
}
#elif defined(PETIR_NNUE_NEON)
// Sum of clip(x)^2 * weight over one accumulator. value * weight fits in 16
// bits (loadNet checks |weight| <= 127); vmlal multiplies by value once more
// into 32-bit lanes. A lane collects hiddenSize / 4 products below
// 255 * 255 * 127, so it cannot overflow. Four separate sums, so the
// multiply-adds do not wait for each other.
static_assert(std::int64_t(hiddenSize / 4) * qa * qa * 127 < (std::int64_t(1) << 31));
static_assert(hiddenSize % (4 * vectorValues) == 0);
std::int64_t outputHalf(const std::int16_t* accumulator, const std::int16_t* weights) {
    const int16x8_t low = vdupq_n_s16(0), high = vdupq_n_s16(static_cast<std::int16_t>(qa));
    auto addTo = [&](int32x4_t sum, int index) {
        const int16x8_t value = vminq_s16(vmaxq_s16(vld1q_s16(accumulator + index), low), high);
        const int16x8_t product = vmulq_s16(value, vld1q_s16(weights + index));
        return vmlal_high_s16(vmlal_s16(sum, vget_low_s16(product), vget_low_s16(value)), product, value);
    };
    int32x4_t sum0 = vdupq_n_s32(0), sum1 = sum0, sum2 = sum0, sum3 = sum0;
    for (int index = 0; index < hiddenSize; index += 4 * vectorValues) {
        sum0 = addTo(sum0, index);
        sum1 = addTo(sum1, index + vectorValues);
        sum2 = addTo(sum2, index + 2 * vectorValues);
        sum3 = addTo(sum3, index + 3 * vectorValues);
    }
    return vaddlvq_s32(vaddq_s32(vaddq_s32(sum0, sum1), vaddq_s32(sum2, sum3)));
}
#else
// Plain C++ with the same integer results; compilers turn these loops into
// the CPU's own vector instructions. 16-bit sums wrap as the x86 ones do
// (they never overflow: loadNet checks the weights).
constexpr int blockValues = 64;
static_assert(hiddenSize % blockValues == 0);

// target = base - removed rows + added rows (target may be base).
void applyRows(const std::int16_t* base, std::int16_t* target, const int* removed, int removedCount, const int* added, int addedCount) {
    for (int block = 0; block < hiddenSize; block += blockValues) {
        std::int16_t values[blockValues];
        for (int lane = 0; lane < blockValues; ++lane) values[lane] = base[block + lane];
        for (int index = 0; index < removedCount; ++index) {
            const std::int16_t* row = net.featureWeights[removed[index]] + block;
            for (int lane = 0; lane < blockValues; ++lane) values[lane] = static_cast<std::int16_t>(values[lane] - row[lane]);
        }
        for (int index = 0; index < addedCount; ++index) {
            const std::int16_t* row = net.featureWeights[added[index]] + block;
            for (int lane = 0; lane < blockValues; ++lane) values[lane] = static_cast<std::int16_t>(values[lane] + row[lane]);
        }
        for (int lane = 0; lane < blockValues; ++lane) target[block + lane] = values[lane];
    }
}

// Sum of clip(x)^2 * weight over one accumulator; each chunk sum fits in 32 bits.
std::int64_t outputHalf(const std::int16_t* accumulator, const std::int16_t* weights) {
    std::int64_t total = 0;
    for (int chunk = 0; chunk < hiddenSize; chunk += outputChunk) {
        std::int32_t sum = 0;
        for (int index = chunk; index < chunk + outputChunk; ++index) {
            const std::int32_t value = std::clamp<std::int32_t>(accumulator[index], 0, static_cast<std::int32_t>(qa));
            sum += value * weights[index] * value;
        }
        total += sum;
    }
    return total;
}
#endif

#if !defined(PETIR_NNUE_X86)
// Bit n set when square n holds different pieces on the two boards.
std::uint64_t changedSquares(const std::int8_t* board, const std::int8_t* otherBoard) {
    std::uint64_t changed = 0;
    for (int square = 0; square < 64; ++square) changed |= std::uint64_t(board[square] != otherBoard[square]) << square;
    return changed;
}

// Number of occupied squares.
int occupiedSquares(const std::int8_t* board) {
    int pieces = 0;
    for (int square = 0; square < 64; ++square) pieces += board[square] != 0;
    return pieces;
}
#endif

void clearAccumulators(Accumulators& accumulators) {
    std::memcpy(accumulators.white, net.featureBias, sizeof(accumulators.white));
    std::memcpy(accumulators.black, net.featureBias, sizeof(accumulators.black));
    std::memset(accumulators.board, 0, sizeof(accumulators.board));
}

// Sets target to the accumulators of board, starting from base (target may be
// base); changed = changedSquares(board, base.board).
void updateFrom(const Accumulators& base, Accumulators& target, const std::int8_t* board, std::uint64_t changed) {
    int whiteRemoved[64], whiteAdded[64], blackRemoved[64], blackAdded[64];
    int removedCount = 0, addedCount = 0;
    for (; changed; changed &= changed - 1) {
        const int square = std::countr_zero(changed);
        if (const int piece = base.board[square]) {
            whiteRemoved[removedCount] = whiteInput(piece, square);
            blackRemoved[removedCount++] = blackInput(piece, square);
        }
        if (const int piece = board[square]) {
            whiteAdded[addedCount] = whiteInput(piece, square);
            blackAdded[addedCount++] = blackInput(piece, square);
        }
    }
    applyRows(base.white, target.white, whiteRemoved, removedCount, whiteAdded, addedCount);
    applyRows(base.black, target.black, blackRemoved, removedCount, blackAdded, addedCount);
    std::memcpy(target.board, board, sizeof(target.board));
}

std::int32_t output(const std::int16_t* sideToMove, const std::int16_t* otherSide, int bucket) {
    const std::int16_t* outputWeights = net.outputWeights[bucket];
    std::int64_t total = outputHalf(sideToMove, outputWeights);
    total += outputHalf(otherSide, outputWeights + hiddenSize);
    total /= qa;
    total += net.outputBias[bucket];
    total *= evalScale;
    total /= qa * qb;
    return static_cast<std::int32_t>(total);
}

// The output bucket for the pieces on the board.
int outputBucket(const std::int8_t* board) {
    const int pieces = occupiedSquares(board);
    return std::clamp((pieces - 2) / net.piecesPerBucket, 0, net.outputBuckets - 1);
}

std::int32_t outputFor(const Accumulators& accumulators, std::int32_t sideToMove) {
    const int bucket = outputBucket(accumulators.board);
    return sideToMove == petir_header::whiteSide ? output(accumulators.white, accumulators.black, bucket)
                                                 : output(accumulators.black, accumulators.white, bucket);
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
    // First layer, then per bucket 512 output weights and later one bias each,
    // padded to a multiple of 64 bytes (less than one bucket).
    const int buckets = size < firstLayerBytes ? 0 : static_cast<int>((size - firstLayerBytes) / bucketBytes);
    if (buckets < 1 || buckets > maxOutputBuckets || size - (firstLayerBytes + buckets * bucketBytes) >= 64) {
        error = "net has " + std::to_string(size) + " bytes, expected " + std::to_string(firstLayerBytes) + " plus "
            + std::to_string(bucketBytes) + " per output bucket (1 to " + std::to_string(maxOutputBuckets) + ") plus up to 63 bytes of padding";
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
    read(candidate->outputWeights, buckets * sizeof(candidate->outputWeights[0]));
    read(candidate->outputBias, buckets * sizeof(candidate->outputBias[0]));
    candidate->outputBuckets = buckets;
    candidate->piecesPerBucket = (32 + buckets - 1) / buckets;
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
    if (largest(&candidate->outputWeights[0][0], buckets * 2 * hiddenSize) > 127) {
        error = "output weights outside -127..127";
        return false;
    }
    net = *candidate;
    for (Accumulators& slot : slots) clearAccumulators(slot);
    lastWritten = outsideSearchSlot;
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

std::int32_t evaluate(const petir_header::tdata& position, std::int32_t sideToMove, std::int32_t ply) {
    const std::int8_t* board = position.board.values;
    const int target = ply < 0 ? outsideSearchSlot : std::min(ply, plySlots - 1);
    // Candidates in order of preference on a tie: the target itself, the
    // parent, the grandparent, the last slot written.
    int candidates[4] = {target, target - 1, target - 2, lastWritten};
    int candidateCount = target == outsideSearchSlot ? 1 : std::min(target, 2) + 1;
    if (lastWritten != target) candidates[candidateCount++] = lastWritten;
    int base = target;
    std::uint64_t changed = changedSquares(board, slots[target].board);
    for (int index = 1; index < candidateCount && changed; ++index) {
        const std::uint64_t candidateChanged = changedSquares(board, slots[candidates[index]].board);
        if (std::popcount(candidateChanged) < std::popcount(changed)) {
            base = candidates[index];
            changed = candidateChanged;
        }
    }
    int result = base;
    if (changed || base != target) {
        updateFrom(slots[base], slots[target], board, changed);
        result = target;
    }
    lastWritten = result;
#ifdef PETIR_NNUE_VERIFY
    if (outputFor(slots[result], sideToMove) != evaluateFromScratch(position, sideToMove)) {
        std::cerr << "NNUE accumulators differ from a fresh build\n";
        std::abort();
    }
#endif
    return outputFor(slots[result], sideToMove);
}

std::int32_t evaluateFromScratch(const petir_header::tdata& position, std::int32_t sideToMove) {
    auto fresh = std::make_unique<Accumulators>();
    clearAccumulators(*fresh);
    updateFrom(*fresh, *fresh, position.board.values, changedSquares(position.board.values, fresh->board));
    return outputFor(*fresh, sideToMove);
}
}
