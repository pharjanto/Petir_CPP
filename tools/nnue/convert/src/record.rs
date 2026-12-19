// Petir datagen records (32 bytes, White-relative): decoding and conversion to
// bullet's ChessBoard. Shared by petir-convert and netcheck.

use bulletformat::ChessBoard;

pub const RECORD_SIZE: usize = 32;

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

pub fn toBullet(position: &Position) -> ChessBoard {
    ChessBoard::from_raw(
        position.boards,
        position.sideToMove as usize,
        position.whiteScore,
        position.result as f32 / 2.0,
    )
    .expect("decode() already checked every square")
}
