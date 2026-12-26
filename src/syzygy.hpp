#pragma once
// Syzygy endgame tables (win/draw/loss), read by Fathom in third_party/fathom.
#include <bit>
#include <string>

namespace petir_header { struct tdata; }

namespace petir_syzygy {
// Most pieces the tables cover, kings included; 0 until open() succeeds.
extern int maxPieces;
// Whether the search looks positions up. Off when the root itself is covered:
// every winning move would look the same there.
extern bool searchProbes;

// Opens the complete set of tables for 3 to 5 pieces. False with the reason in
// error when a file is missing.
bool open(const std::string& directory, std::string& error);
// Few enough pieces for the tables and no castling right left.
bool covers(const petir_header::tdata& position);
// The exact outcome for the side to move with a fresh fifty-move counter: 1 won,
// 0 drawn, -1 lost. A win that the fifty-move rule spoils is a draw. False when the
// tables do not cover the position or it is not legal.
bool probe(petir_header::tdata& position, int sideToMove, int& outcome);
// The same as a score for the search. A win keeps the order of the evaluations, but
// is worth at least wonScoreFloor. False also in check, so that a mate is still found.
bool probeScore(petir_header::tdata& position, int sideToMove, int ply, int& score);
}
