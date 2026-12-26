#include "syzygy.hpp"
#include "engine.hpp"
#include "search_tools.hpp"
#include "../third_party/fathom/tbprobe.h"
#include <algorithm>
#include <memory>

namespace petir_syzygy {
int maxPieces = 0;
bool searchProbes = false;
std::int64_t hits = 0;

namespace {
// The board as Fathom takes it.
struct Board {
    std::uint64_t kings, queens, rooks, bishops, knights, pawns;
    unsigned enPassant;
    bool whiteToMove;
};
Board fathomBoard(const petir_header::tdata& position, std::int32_t sideToMove) {
    Board board{position.whiteKingBoard | position.blackKingBoard, position.whiteQueens | position.blackQueens,
        position.whiteRooks | position.blackRooks, position.whiteBishops | position.blackBishops,
        position.whiteKnights | position.blackKnights, position.whitePawns | position.blackPawns, 0,
        sideToMove == petir_header::whiteSide};
    // The square behind the pawn that just moved two squares; 0 means none.
    if (position.enPassantFile != petir_header::noEnPassant) board.enPassant = position.enPassantFile + (board.whiteToMove ? 40u : 16u);
    return board;
}
bool isCheckmate(petir_header::tdata& position, std::int32_t sideToMove) {
    if (!petir_search::isInCheck(sideToMove, position)) return false;
    petir_header::tmovelist evasions;
    std::int32_t evasionCount = 0, checkerCount = 0;
    if (sideToMove == petir_header::whiteSide) {
        petir_movgen::generateWhiteEvasions(position, evasions, evasionCount, checkerCount);
    } else {
        petir_movgen::generateBlackEvasions(position, evasions, evasionCount, checkerCount);
    }
    return evasionCount == 0;
}
std::string squareName(unsigned square) {return {char('a' + (square & 7)), char('1' + (square >> 3))};}
}

bool open(const std::string& path) {
    maxPieces = 0;
    searchProbes = false;
    const bool wanted = !path.empty() && path != "<empty>";
    if (!tb_init(wanted ? path.c_str() : "")) return false;
    maxPieces = static_cast<int>(TB_LARGEST);
    return !wanted || maxPieces > 0;
}

bool probeScore(petir_header::tdata& position, std::int32_t sideToMove, std::int32_t ply, std::int32_t& score) {
    // The search can reach boards with a king captured or left in check.
    if (!std::has_single_bit(position.whiteKingBoard) || !std::has_single_bit(position.blackKingBoard)) return false;
    if (position.board[std::countr_zero(position.whiteKingBoard)] != petir_header::whiteKing) return false;
    if (position.board[std::countr_zero(position.blackKingBoard)] != petir_header::blackKing) return false;
    if (petir_search::isInCheck(petir_search::opponentOf(sideToMove), position)) return false;
    const Board board = fathomBoard(position, sideToMove);
    const unsigned value = tb_probe_wdl(position.whitePieces, position.blackPieces, board.kings, board.queens, board.rooks,
        board.bishops, board.knights, board.pawns, 0, 0, board.enPassant, board.whiteToMove);
    if (value == TB_RESULT_FAILED) return false;
    if (value == TB_LOSS && isCheckmate(position, sideToMove)) return false;
    ++hits;
    score = value == TB_WIN ? petir_header::tableWinScore - ply
        : value == TB_LOSS ? -petir_header::tableWinScore + ply : petir_header::drawScore;
    return true;
}

bool probeRoot(const petir_header::tdata& position, std::int32_t sideToMove, bool hasRepeated,
    const std::vector<int>& searchable, bool onlySearchable, RootResult& result) {
    result = {};
    if (maxPieces == 0 || std::popcount(position.allPieces) > maxPieces || (position.castleRights & 15) != 0 || searchable.empty()) return false;
    const Board board = fathomBoard(position, sideToMove);
    const auto ranked = std::make_unique<TbRootMoves>();
    result.usedDtz = tb_probe_root_dtz(position.whitePieces, position.blackPieces, board.kings, board.queens, board.rooks, board.bishops,
        board.knights, board.pawns, position.fiftyMoveCounter, 0, board.enPassant, board.whiteToMove, hasRepeated, true, ranked.get()) != 0;
    if (!result.usedDtz && !tb_probe_root_wdl(position.whitePieces, position.blackPieces, board.kings, board.queens, board.rooks, board.bishops,
        board.knights, board.pawns, position.fiftyMoveCounter, 0, board.enPassant, board.whiteToMove, true, ranked.get())) return false;

    std::vector<std::pair<int, int>> moves; // Rank and move.
    for (unsigned index = 0; index < ranked->size; ++index) {
        const auto& entry = ranked->moves[index];
        const unsigned promotion = TB_MOVE_PROMOTES(entry.move);
        std::string text = squareName(TB_MOVE_FROM(entry.move)) + squareName(TB_MOVE_TO(entry.move));
        if (promotion != TB_PROMOTES_NONE) text += " qrbn"[promotion];
        const int move = petir::parseMove(text, position, sideToMove);
        if (move == 0) return false;
        const bool canSearch = std::find(searchable.begin(), searchable.end(), move) != searchable.end();
        if (canSearch || !onlySearchable) moves.emplace_back(entry.tbRank, move);
    }
    if (moves.empty()) return false;
    const int bestRank = std::max_element(moves.begin(), moves.end())->first;
    int anyBestMove = 0;
    for (const auto& [rank, move] : moves) {
        if (rank != bestRank) continue;
        anyBestMove = move;
        if (std::find(searchable.begin(), searchable.end(), move) != searchable.end()) result.moves.push_back(move);
    }
    if (result.moves.empty()) {
        result.moves.push_back(anyBestMove);
        result.playAtOnce = true;
    }
    // Fathom ranks certain wins 900 to 1000 and certain losses the same below
    // zero; what the fifty-move rule turns into a draw lies between.
    result.score = bestRank >= 900 ? petir_header::tableWinScore : bestRank <= -900 ? -petir_header::tableWinScore : petir_header::drawScore;
    ++hits;
    return true;
}
}
