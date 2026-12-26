#include "syzygy.hpp"
#include "petir.hpp"
#include "search_tools.hpp"
#include "../third_party/fathom/tbprobe.h"
#include <algorithm>
#include <filesystem>
#include <vector>

namespace petir_syzygy {
int maxPieces = 0;
bool searchProbes = false;

namespace {
// Scores of won positions: 0 .. wonScoreKept become wonScoreFloor .. wonScoreKept,
// higher ones stay. The same rule as in tools/nnue/convert/src/syzygy.rs.
constexpr int wonScoreFloor = 600, wonScoreKept = 900;
int wonScore(int score) {
    return score >= wonScoreKept ? score : wonScoreFloor + std::max(score, 0) * (wonScoreKept - wonScoreFloor) / wonScoreKept;
}

// Every set of up to three pieces besides the king, strongest piece first.
std::vector<std::string> pieceSets() {
    static const std::string letters = "QRBNP";
    std::vector<std::string> sets = {""};
    for (std::size_t index = 0; index < sets.size(); ++index) {
        const std::string set = sets[index];
        if (set.size() == 3) continue;
        for (std::size_t letter = set.empty() ? 0 : letters.find(set.back()); letter < letters.size(); ++letter) sets.push_back(set + letters[letter]);
    }
    return sets;
}
}

bool open(const std::string& directory, std::string& error) {
    namespace fs = std::filesystem;
    maxPieces = 0;
    std::error_code ignored;
    const auto exists = [&](const std::string& strong, const std::string& weak) {
        return fs::exists(fs::path(directory) / ("K" + strong + "vK" + weak + ".rtbw"), ignored);
    };
    const auto sets = pieceSets();
    for (const auto& strong : sets) for (const auto& weak : sets) {
        if (strong.empty() || strong.size() + weak.size() > 3 || strong.size() < weak.size()) continue;
        if (exists(strong, weak) || exists(weak, strong)) continue;
        error = "missing endgame table K" + strong + "vK" + weak + ".rtbw in " + directory;
        return false;
    }
    if (!tb_init(directory.c_str()) || TB_LARGEST < 5) {
        error = "cannot read the endgame tables in " + directory;
        return false;
    }
    maxPieces = 5;
    return true;
}

bool covers(const petir_header::tdata& position) {
    return std::popcount(position.allPieces) <= maxPieces && (position.castleRights & 15) == 0;
}

bool probe(petir_header::tdata& position, int sideToMove, int& outcome) {
    if (!covers(position)) return false;
    // The search can reach boards with a king captured or left in check.
    const auto kings = position.whiteKingBoard | position.blackKingBoard;
    if (!std::has_single_bit(position.whiteKingBoard) || !std::has_single_bit(position.blackKingBoard)) return false;
    if (position.board[std::countr_zero(position.whiteKingBoard)] != petir_header::whiteKing) return false;
    if (position.board[std::countr_zero(position.blackKingBoard)] != petir_header::blackKing) return false;
    if (petir_search::isInCheck(3 - sideToMove, position)) return false;
    const bool whiteToMove = sideToMove == petir_header::whiteSide;
    // Fathom needs the en passant square only when a pawn can really capture there.
    unsigned enPassant = 0;
    if (position.enPassantFile != petir_header::noEnPassant) enPassant = position.enPassantFile + (whiteToMove ? 40u : 16u);
    const unsigned value = tb_probe_wdl(position.whitePieces, position.blackPieces, kings,
        position.whiteQueens | position.blackQueens, position.whiteRooks | position.blackRooks,
        position.whiteBishops | position.blackBishops, position.whiteKnights | position.blackKnights,
        position.whitePawns | position.blackPawns, 0, 0, enPassant, whiteToMove);
    if (value == TB_RESULT_FAILED) return false;
    outcome = value == TB_WIN ? 1 : value == TB_LOSS ? -1 : 0;
    return true;
}

bool probeScore(petir_header::tdata& position, int sideToMove, int ply, int& score) {
    if (!covers(position) || petir_search::isInCheck(sideToMove, position)) return false;
    int outcome = 0;
    if (!probe(position, sideToMove, outcome)) return false;
    if (outcome == 0) {
        score = petir_header::drawScore;
        return true;
    }
    const int staticEval = petir_ueval::evaluate(position, sideToMove, -petir_header::infinity, petir_header::infinity, false, ply);
    score = outcome * wonScore(outcome * staticEval);
    return true;
}
}
