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
// Input layout, set by CMake to match the net (petir-train's inputs argument).
// Mirrored: each side's view is flipped left to right when that side's own king
// stands on files e-h, so the net always sees it on a-d. King zones: one set of
// 768 inputs per zone of that king, picked by kingZones below.
#ifndef PETIR_NNUE_MIRRORED
#define PETIR_NNUE_MIRRORED 0
#endif
#ifndef PETIR_NNUE_KING_BUCKETS
#define PETIR_NNUE_KING_BUCKETS 1
#endif
constexpr bool mirroredInputs = PETIR_NNUE_MIRRORED != 0;
constexpr int kingBuckets = PETIR_NNUE_KING_BUCKETS;
static_assert(kingBuckets == 1 || (kingBuckets == 4 && mirroredInputs));
constexpr int inputsPerBucket = 768;
constexpr int inputCount = inputsPerBucket * kingBuckets;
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

// How a side sees the board: 2 * king zone + 1 when flipped left to right. All
// inputs of that side depend on it, so sums can only be updated from sums with
// the same view. Always 0 for plain inputs.
using View = std::uint8_t;
constexpr int viewCount = mirroredInputs ? 2 * kingBuckets : 1;

// The zone of a side's own king after mirroring, seen from that side: files
// a-d, rank 1 first. The same table is in tools/nnue/train and netcheck.
constexpr std::uint8_t kingZones[32] = {
    0, 0, 0, 1,
    2, 2, 2, 2,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
};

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
struct Views {
    View white;
    View black;
};
Views slotViews[plySlots + 1];  // the views each slot was built in
int lastWritten = outsideSearchSlot;

// The last sums built for each side and view, with the board they were built
// for: the starting point when no slot has the view, as after a king move over
// the middle or into another zone.
struct alignas(64) ViewSums {
    std::int16_t values[hiddenSize];
    std::int8_t board[64];
};
ViewSums viewSums[2][viewCount];  // White's, Black's
// When the nearest slot with both views is further than this many squares from
// the board, each side looks for its own nearest sums, the view's last included.
constexpr int nearbySquares = 4;

// The view of a side whose king is on this board. Search can reach positions
// where a king has been captured; its bitboard then still holds the last
// square, which gives a view as good as any. An empty bitboard counts as a1.
template<bool white>
View viewFor(std::uint64_t kingBoard) {
    if constexpr (!mirroredInputs) return 0;
    const int square = (std::countr_zero(kingBoard) & 63) ^ (white ? 0 : 56);
    const bool flipped = (square & 7) > 3;
    if constexpr (kingBuckets == 1) return flipped;
    const int seen = flipped ? square ^ 7 : square;
    return static_cast<View>(2 * kingZones[(seen >> 3) * 4 + (seen & 7)] + flipped);
}

// The input of a piece (+1..+6 White, -1..-6 Black, as in tdata::board) on a
// square, seen from White's or from Black's side.
template<bool white>
int inputFor(int piece, int square, View view) {
    const int ownPiece = white ? piece : -piece;
    int seen = white ? square : square ^ 56;
    int first = 0;
    if constexpr (mirroredInputs) {
        seen ^= view & 1 ? 7 : 0;
        first = (view >> 1) * inputsPerBucket;
    }
    return first + (ownPiece > 0 ? 64 * (ownPiece - 1) : otherSideOffset + 64 * (-ownPiece - 1)) + seen;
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

// One side's sums for board in the given view, starting from base's sums of the
// same view (target may be base); changed = changedSquares(board, baseBoard).
template<bool white>
void updateSums(const std::int16_t* base, const std::int8_t* baseBoard, std::int16_t* target, const std::int8_t* board, std::uint64_t changed, View view) {
    int removed[64], added[64];
    int removedCount = 0, addedCount = 0;
    for (; changed; changed &= changed - 1) {
        const int square = std::countr_zero(changed);
        if (const int piece = baseBoard[square]) removed[removedCount++] = inputFor<white>(piece, square, view);
        if (const int piece = board[square]) added[addedCount++] = inputFor<white>(piece, square, view);
    }
    applyRows(base, target, removed, removedCount, added, addedCount);
}

// Both sides at once, when base has both views: sets target to the sums of board
// (target may be base).
void updateBoth(const Accumulators& base, Accumulators& target, const std::int8_t* board, std::uint64_t changed, Views views) {
    int whiteRemoved[64], whiteAdded[64], blackRemoved[64], blackAdded[64];
    int removedCount = 0, addedCount = 0;
    for (; changed; changed &= changed - 1) {
        const int square = std::countr_zero(changed);
        if (const int piece = base.board[square]) {
            whiteRemoved[removedCount] = inputFor<true>(piece, square, views.white);
            blackRemoved[removedCount++] = inputFor<false>(piece, square, views.black);
        }
        if (const int piece = board[square]) {
            whiteAdded[addedCount] = inputFor<true>(piece, square, views.white);
            blackAdded[addedCount++] = inputFor<false>(piece, square, views.black);
        }
    }
    applyRows(base.white, target.white, whiteRemoved, removedCount, whiteAdded, addedCount);
    applyRows(base.black, target.black, blackRemoved, removedCount, blackAdded, addedCount);
    std::memcpy(target.board, board, sizeof(target.board));
}

// Brings the view's last sums up to date with board and copies them to target.
template<bool white>
void updateFromView(std::int16_t* target, const std::int8_t* board, std::uint64_t changed, View view) {
    ViewSums& last = viewSums[white ? 0 : 1][view];
    updateSums<white>(last.values, last.board, last.values, board, changed, view);
    std::memcpy(last.board, board, sizeof(last.board));
    std::memcpy(target, last.values, sizeof(last.values));
}

// One side of slot target for board, from the nearest of the candidate slots that
// have the view, or from the view's last sums. The slot's board is not touched.
template<bool white>
void updateSide(int target, const int* candidates, int candidateCount, const std::int8_t* board, View view) {
    ViewSums& last = viewSums[white ? 0 : 1][view];
    int base = -1;
    std::uint64_t changed = changedSquares(board, last.board);
    for (int index = 0; index < candidateCount; ++index) {
        const Views views = slotViews[candidates[index]];
        if ((white ? views.white : views.black) != view) continue;
        const std::uint64_t candidateChanged = changedSquares(board, slots[candidates[index]].board);
        if (std::popcount(candidateChanged) <= std::popcount(changed)) {
            base = candidates[index];
            changed = candidateChanged;
        }
    }
    std::int16_t* sums = white ? slots[target].white : slots[target].black;
    if (base < 0) updateFromView<white>(sums, board, changed, view);
    else if (changed || base != target) updateSums<white>(white ? slots[base].white : slots[base].black, slots[base].board, sums, board, changed, view);
}

// Output layer: sum of clip(x)^2 * weight over both accumulators, then the
// quantisation is taken out. The 32-bit lanes are added into a 64-bit total
// after every 256 values; until then a lane holds at most 64 products below
// 255 * 255 * 127 (128-bit vectors; 32 with 256-bit ones), so no lane
// overflows at any hidden size.
constexpr int outputChunk = 256;
static_assert(hiddenSize % outputChunk == 0);

std::int32_t output(const std::int16_t* sideToMove, const std::int16_t* otherSide, int bucket) {
    const std::int16_t* outputWeights = net.outputWeights[bucket];
    std::int64_t total = 0;
    auto addHalf = [&total](const std::int16_t* accumulator, const std::int16_t* weights) {
        for (int chunk = 0; chunk < hiddenSize; chunk += outputChunk) {
            Vector sum = zeroVector();
            for (int index = chunk; index < chunk + outputChunk; index += vectorValues) {
                const Vector value = clipped(loadVector(accumulator + index));
                // value * weight fits in 16 bits (loadNet checks |weight| <= 127);
                // madd multiplies by value once more and adds pairs into 32 bits.
                sum = add32(sum, multiplyAddPairs(multiply16(value, loadVector(weights + index)), value));
            }
            alignas(32) std::int32_t lanes[sizeof(Vector) / sizeof(std::int32_t)];
            std::memcpy(lanes, &sum, sizeof(lanes));
            for (const std::int32_t lane : lanes) total += lane;
        }
    };
    addHalf(sideToMove, outputWeights);
    addHalf(otherSide, outputWeights + hiddenSize);
    total /= qa;
    total += net.outputBias[bucket];
    total *= evalScale;
    total /= qa * qb;
    return static_cast<std::int32_t>(total);
}

// The output bucket for the pieces on the board.
int outputBucket(const std::int8_t* board) {
    std::uint64_t emptySquares = 0;
    for (int part = 0; part < 4; ++part) {
        const __m128i squares = _mm_loadu_si128(reinterpret_cast<const __m128i*>(board + 16 * part));
        const auto emptyBytes = static_cast<std::uint16_t>(_mm_movemask_epi8(_mm_cmpeq_epi8(squares, _mm_setzero_si128())));
        emptySquares |= std::uint64_t(emptyBytes) << (16 * part);
    }
    const int pieces = 64 - std::popcount(emptySquares);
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
    // The file does not say which inputs the net was trained with. Weights that
    // training never touches decay to 0 or +-1, and a mirrored net never sees its
    // own king on files e-h; a plain net has weights in the hundreds there.
    int ownKingWeight = 0;
    for (int bucket = 0; bucket < kingBuckets; ++bucket) {
        for (int square = 0; square < 64; ++square) {
            if ((square & 7) > 3) ownKingWeight = std::max(ownKingWeight, largest(candidate->featureWeights[bucket * inputsPerBucket + 64 * 5 + square], hiddenSize));
        }
    }
    if ((ownKingWeight <= 16) != mirroredInputs) {
        error = mirroredInputs ? "net has plain inputs, this build needs a mirrored net" : "net has mirrored inputs, this build needs a plain net";
        return false;
    }
    net = *candidate;
    for (Accumulators& slot : slots) clearAccumulators(slot);
    std::fill(std::begin(slotViews), std::end(slotViews), Views{});
    for (auto& side : viewSums) {
        for (ViewSums& last : side) {
            std::memcpy(last.values, net.featureBias, sizeof(last.values));
            std::memset(last.board, 0, sizeof(last.board));
        }
    }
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
    const Views views{viewFor<true>(position.whiteKingBoard), viewFor<false>(position.blackKingBoard)};
    const int target = ply < 0 ? outsideSearchSlot : std::min(ply, plySlots - 1);
    // Candidates in order of preference on a tie: the target itself, the
    // parent, the grandparent, the last slot written.
    int candidates[4] = {target, target - 1, target - 2, lastWritten};
    int candidateCount = target == outsideSearchSlot ? 1 : std::min(target, 2) + 1;
    if (lastWritten != target) candidates[candidateCount++] = lastWritten;
    // The nearest one that has both views (-1: none, only with mirrored inputs).
    auto hasViews = [&views](int slot) {
        return !mirroredInputs || (slotViews[slot].white == views.white && slotViews[slot].black == views.black);
    };
    int base = -1;
    std::uint64_t changed = ~UINT64_C(0);
    for (int index = 0; index < candidateCount && changed; ++index) {
        if (!hasViews(candidates[index])) continue;
        const std::uint64_t candidateChanged = changedSquares(board, slots[candidates[index]].board);
        if (base < 0 || std::popcount(candidateChanged) < std::popcount(changed)) {
            base = candidates[index];
            changed = candidateChanged;
        }
    }
    Accumulators& result = slots[target];
    if (!mirroredInputs || (base >= 0 && std::popcount(changed) <= nearbySquares)) {
        if (changed || base != target) updateBoth(slots[base], result, board, changed, views);
    } else {
        updateSide<true>(target, candidates, candidateCount, board, views.white);
        updateSide<false>(target, candidates, candidateCount, board, views.black);
        std::memcpy(result.board, board, sizeof(result.board));
    }
    slotViews[target] = views;
    lastWritten = target;
#ifdef PETIR_NNUE_VERIFY
    if (outputFor(result, sideToMove) != evaluateFromScratch(position, sideToMove)) {
        std::cerr << "NNUE accumulators differ from a fresh build\n";
        std::abort();
    }
#endif
    return outputFor(result, sideToMove);
}

std::int32_t evaluateFromScratch(const petir_header::tdata& position, std::int32_t sideToMove) {
    auto fresh = std::make_unique<Accumulators>();
    clearAccumulators(*fresh);
    const std::int8_t* board = position.board.values;
    const std::uint64_t changed = changedSquares(board, fresh->board);
    updateSums<true>(fresh->white, fresh->board, fresh->white, board, changed, viewFor<true>(position.whiteKingBoard));
    updateSums<false>(fresh->black, fresh->board, fresh->black, board, changed, viewFor<false>(position.blackKingBoard));
    std::memcpy(fresh->board, board, sizeof(fresh->board));
    return outputFor(*fresh, sideToMove);
}
}
