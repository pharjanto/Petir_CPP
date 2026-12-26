#pragma once
// Syzygy endgame tables, read by Fathom in third_party/fathom. The WDL files
// (.rtbw) tell who wins; the DTZ files (.rtbz) give the distance to the next
// capture or pawn move and are used only at the root.
#include "petir.hpp"
#include <bit>
#include <string>
#include <vector>

namespace petir_syzygy {
// Most pieces the open tables cover, kings included; 0 without tables.
extern int maxPieces;
// Whether the search looks positions up. Set for each search: off without
// tables, and off when the tables already chose the root moves.
extern bool searchProbes;
// Lookups that gave a result in this search.
extern std::int64_t hits;

// Opens the tables in a directory, or in several separated by ";" (":" outside
// Windows). An empty path or "<empty>" closes them. False when a path was given
// but holds no tables.
bool open(const std::string& path);

// The outcome of a position right after a capture or pawn move, as a score for
// the search: a table win at this ply, a table loss, or a draw. A win that the
// fifty-move rule spoils is a draw. False when the tables do not know, and at
// checkmate, which the search scores itself.
bool probeScore(petir_header::tdata& position, std::int32_t sideToMove, std::int32_t ply, std::int32_t& score);

// Few enough pieces, no castling right, and a fresh fifty-move counter: only
// then is a stored win certain to be a win under the fifty-move rule.
inline bool mayKnow(const petir_header::tdata& position) {
    return searchProbes && (position.fiftyMoveCounter == 0) && (std::popcount(position.allPieces) <= maxPieces)
        && ((position.castleRights & 15) == 0);
}

// What the tables say about the root.
struct RootResult {
    std::vector<int> moves; // The moves to search: all that keep the result.
    // The only good moves promote to a rook or bishop, which the search cannot
    // generate; moves then holds one of them, to be played without a search.
    bool playAtOnce = false;
    bool usedDtz = false;   // False when a DTZ file is missing and only WDL answered.
    std::int32_t score = 0; // tableWinScore, drawScore or -tableWinScore.
};
// Ranks the root moves and keeps the best ones among searchable (the legal moves
// the search can generate). onlySearchable: never look outside that list. After
// a repetition since the last capture or pawn move, only the moves that make the
// fastest progress are kept, so a win is never shuffled away.
bool probeRoot(const petir_header::tdata& position, std::int32_t sideToMove, bool hasRepeated,
    const std::vector<int>& searchable, bool onlySearchable, RootResult& result);
}
