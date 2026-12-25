#pragma once
#include <cstddef>
#include <cstdint>
#include <string>

namespace petir_header { struct tdata; }

// NNUE evaluation, compiled only into PETIR_NNUE builds.
//
// Net: (768 -> H) x 2 -> 1, H = PETIR_NNUE_HIDDEN (256, 512 or 1024; default 1024,
// the petir1024R553 net), with squared clipped ReLU and 1 to 8 output
// buckets picked by the number of pieces on the board, trained with bullet
// (tools/nnue/train). Inputs are one per piece type, colour and
// square, seen from each side: from White's view the board as it is, from
// Black's view flipped top to bottom, with "own" pieces first (index
// 0..383) and the other side's pieces after them (384..767). The two
// H-value accumulators (first layer sums) go to the output layer with the
// side to move's half first.
//
// With PETIR_NNUE_MIRRORED each side's view is also flipped left to right when
// that side's own king stands on files e-h. PETIR_NNUE_KING_BUCKETS 4 adds a
// set of 768 inputs per zone of that king. Both must match the net; loadNet
// refuses a net of the other kind.
namespace petir_nnue {
// When false, evaluation uses the hand-written terms (the selftest checks those).
extern bool enabled;
// Reads a net in bullet's quantised.bin layout. Returns false and sets error
// when the data does not fit the net shape.
bool loadNet(const unsigned char* data, std::size_t size, std::string& error);
bool loadNetFile(const std::string& path, std::string& error);
// Net output in centipawns for sideToMove (1 White, 2 Black), which must be
// the side actually to move in the position. ply is the search ply of the
// position (-1 outside the search): the accumulators are kept per ply and
// updated from the nearest kept board (same ply, parent, grandparent or the
// last one evaluated) by the squares that differ. The result does not depend
// on ply, only the work does.
std::int32_t evaluate(const petir_header::tdata& position, std::int32_t sideToMove, std::int32_t ply = -1);
// The same output with the accumulators built from scratch (tests).
std::int32_t evaluateFromScratch(const petir_header::tdata& position, std::int32_t sideToMove);
}
