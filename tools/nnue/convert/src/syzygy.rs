// Exact results of positions with few pieces, from the Syzygy win/draw/loss tables
// (read by Fathom, third_party/fathom), and the training labels made from them.

use crate::record::{Position, CASTLE_RIGHTS, EN_PASSANT_FILE, RECORD_SIZE};
use std::ffi::CString;
use std::path::Path;

unsafe extern "C" {
    static TB_LARGEST: u32;
    fn tb_init(path: *const std::ffi::c_char) -> bool;
    fn tb_probe_wdl_impl(
        white: u64, black: u64, kings: u64, queens: u64, rooks: u64, bishops: u64, knights: u64, pawns: u64, enPassant: u32, whiteToMove: bool,
    ) -> u32;
}

// The least score of a won position. Lower scores are raised into WON_SCORE_FLOOR ..
// WON_SCORE_KEPT with their order kept, so the net still learns which won position is
// closer to the goal; from WON_SCORE_KEPT on (datagen's own win limit) they stay.
const WON_SCORE_FLOOR: i32 = 600;
const WON_SCORE_KEPT: i32 = 900;

pub struct Tables {
    maxPieces: u32,
}

impl Tables {
    pub fn open(directory: &Path) -> Result<Tables, String> {
        let path = CString::new(directory.to_string_lossy().as_bytes()).map_err(|_| "bad --syzygy path")?;
        let ready = unsafe { tb_init(path.as_ptr()) };
        let maxPieces = unsafe { TB_LARGEST };
        if !ready || maxPieces < 3 {
            return Err(format!("no Syzygy tables in {}", directory.display()));
        }
        Ok(Tables { maxPieces })
    }

    pub fn maxPieces(&self) -> u32 {
        self.maxPieces
    }

    // The exact result (0 Black wins, 1 draw, 2 White wins) with a fresh fifty-move clock,
    // since the net does not see the clock. A win that the fifty-move rule spoils is a
    // draw. None: too many pieces, or castling is still possible. An error: a table is missing.
    pub fn result(&self, record: &[u8; RECORD_SIZE], position: &Position) -> Result<Option<u8>, String> {
        let [white, black, pawns, knights, bishops, rooks, queens, kings] = position.boards;
        if (white | black).count_ones() > self.maxPieces || record[CASTLE_RIGHTS] != 0 {
            return Ok(None);
        }
        let whiteToMove = position.sideToMove == 0;
        let enPassant = match record[EN_PASSANT_FILE] {
            file @ 0..=7 => u32::from(file) + if whiteToMove { 40 } else { 16 },
            _ => 0,
        };
        let value = unsafe { tb_probe_wdl_impl(white, black, kings, queens, rooks, bishops, knights, pawns, enPassant, whiteToMove) };
        match value {
            0 => Ok(Some(if whiteToMove { 0 } else { 2 })),
            1..=3 => Ok(Some(1)),
            4 => Ok(Some(if whiteToMove { 2 } else { 0 })),
            _ => Err(format!("a Syzygy table is missing or damaged: {}", crate::record::fenBoard(position))),
        }
    }
}

// The White-relative score a position with this exact result is trained on.
pub fn exactScore(result: u8, whiteScore: i16) -> i16 {
    let raised = |score: i32| {
        if score >= WON_SCORE_KEPT { score } else { WON_SCORE_FLOOR + score.max(0) * (WON_SCORE_KEPT - WON_SCORE_FLOOR) / WON_SCORE_KEPT }
    };
    match result {
        2 => raised(i32::from(whiteScore)) as i16,
        0 => -raised(-i32::from(whiteScore)) as i16,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::exactScore;

    #[test]
    fn scores() {
        assert_eq!((exactScore(1, 250), exactScore(1, -3000)), (0, 0));
        assert_eq!((exactScore(2, -400), exactScore(2, 0), exactScore(2, 450), exactScore(2, 900), exactScore(2, 2500)), (600, 600, 750, 900, 2500));
        let mut previous = 0;
        for score in -20000..20000i16 {
            let label = exactScore(2, score);
            assert!(label >= previous && label >= score);
            assert_eq!(exactScore(0, -score), -label);
            previous = label;
        }
    }
}
