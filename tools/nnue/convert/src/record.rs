// Petir datagen records (32 bytes, White-relative): decoding and conversion to
// bullet's ChessBoard. Shared by petir-convert and netcheck.

use bulletformat::ChessBoard;

pub const RECORD_SIZE: usize = 32;
// Byte offsets: result, side to move, and the last two bytes, the fifty-move clock
// (halfmoves since a capture or pawn move) and the move number.
pub const RESULT: usize = 26;
pub const SIDE_TO_MOVE: usize = 27;
pub const FULL_MOVE_NUMBER: usize = 31;
pub const HALFMOVE_CLOCK: usize = 30;
pub const CASTLE_RIGHTS: usize = 28; // 0 when neither side can castle any more
pub const EN_PASSANT_FILE: usize = 29; // 0..7, 255 none

// Probe records (datagen --probe, wNN_probe.dat): a 32-byte record, then fullScore i16,
// netEval i16, game u32, ply u16, kind u8, moveType u8, capturedType u8, fullDepth u8,
// quietDepth u8, quietMoveCount u8. Kind 0: the best move is quiet, the record is the
// normal one. Kind 1: a capture or promotion is best, the record's score is the value
// of the best quiet move (a second search limited to quiet root moves).
pub const PROBE_SIZE: usize = 48;
pub const PROBE_GAME: usize = 36;
pub const PROBE_KIND: usize = 42;

// Set in bullet's ChessBoard.extra[0] for capture-best positions; petir-train gives
// them WDL 0, so they train on their score alone. bullet itself never reads extra.
pub const CAPTURE_BEST_FLAG: u8 = 1;

// One Petir record, decoded. Bitboards in bullet's order: White, Black, P, N, B, R, Q, K.
pub struct Position {
    pub boards: [u64; 8],
    pub whiteScore: i16,
    pub result: u8, // 0 Black won, 1 draw, 2 White won
    pub sideToMove: u8,
}

pub const REJECT_REASONS: [&str; 7] = [
    "piece count",
    "bad piece code",
    "king count",
    "pawn on rank 1 or 8",
    "bad result",
    "bad side to move",
    "mate-range score",
];

pub fn decode(bytes: &[u8; RECORD_SIZE]) -> Result<Position, usize> {
    let occupancy = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let count = occupancy.count_ones();
    if !(2..=32).contains(&count) {
        return Err(0);
    }
    let mut boards = [0u64; 8];
    let mut rest = occupancy;
    let mut index = 0;
    while rest != 0 {
        let square = rest.trailing_zeros();
        rest &= rest - 1;
        let nibble = (bytes[8 + index / 2] >> (4 * (index & 1))) & 15;
        let pieceType = (nibble & 7) as usize;
        if pieceType > 5 {
            return Err(1);
        }
        boards[(nibble >> 3) as usize] |= 1 << square;
        boards[2 + pieceType] |= 1 << square;
        index += 1;
    }
    let kings = boards[7];
    if (kings & boards[0]).count_ones() != 1 || (kings & boards[1]).count_ones() != 1 {
        return Err(2);
    }
    if boards[2] & 0xff00_0000_0000_00ff != 0 {
        return Err(3);
    }
    let whiteScore = i16::from_le_bytes([bytes[24], bytes[25]]);
    let result = bytes[26];
    let sideToMove = bytes[27];
    if result > 2 {
        return Err(4);
    }
    if sideToMove > 1 {
        return Err(5);
    }
    if whiteScore.unsigned_abs() >= 20000 {
        return Err(6);
    }
    Ok(Position { boards, whiteScore, result, sideToMove })
}

// The side (0 White, 1 Black) with enough pieces to mate a bare king, as in datagen: a
// rook or queen, bishops on both square colours, or a bishop and a knight.
pub fn matesBareKing(position: &Position) -> Option<usize> {
    const DARK_SQUARES: u64 = 0xaa55_aa55_aa55_aa55;
    (0..2).find(|&side| {
        let own = position.boards[side];
        let bishops = own & position.boards[4];
        let heavy = own & (position.boards[5] | position.boards[6]);
        position.boards[1 - side].count_ones() == 1
            && (heavy != 0
                || (bishops & DARK_SQUARES != 0 && bishops & !DARK_SQUARES != 0)
                || (bishops != 0 && own & position.boards[3] != 0))
    })
}

pub fn toBullet(position: &Position) -> ChessBoard {
    ChessBoard::from_raw(
        position.boards,
        position.sideToMove as usize,
        position.whiteScore,
        position.result as f32 / 2.0,
    )
    .expect("decode() already checked every square")
}

// The board part of the position's FEN.
pub fn fenBoard(position: &Position) -> String {
    let mut fen = String::new();
    for rank in (0..8).rev() {
        let mut empty = 0;
        for file in 0..8 {
            let bit = 1u64 << (rank * 8 + file);
            let Some(pieceType) = (2..8).position(|board| position.boards[board] & bit != 0) else {
                empty += 1;
                continue;
            };
            if empty > 0 {
                fen.push_str(&empty.to_string());
                empty = 0;
            }
            let letter = b"PNBRQK"[pieceType] as char;
            fen.push(if position.boards[1] & bit != 0 { letter.to_ascii_lowercase() } else { letter });
        }
        if empty > 0 {
            fen.push_str(&empty.to_string());
        }
        if rank > 0 {
            fen.push('/');
        }
    }
    fen
}
