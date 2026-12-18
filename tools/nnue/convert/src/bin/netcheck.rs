// Scores a quantised net (bullet's quantised.bin, (768 -> 256)x2 -> 1 SCReLU) on a
// bulletformat data file with plain integer inference, the same arithmetic the engine
// uses, and prints reference evals for FENs to test the engine's NNUE code against.
//
//   netcheck --net quantised.bin --data check.data [--wdl 0.2] [--fens file]
//
// Loss = mean (sigmoid(eval / 400) - target)^2, target = wdl * result + (1 - wdl) * sigmoid(score / 400),
// as in training; also shown for wdl 0 (score only) and wdl 1 (result only).

#![allow(non_snake_case)] // camelCase names, as in the engine

use bulletformat::ChessBoard;
use std::str::FromStr;

const HIDDEN_SIZE: usize = 256;
const SCALE: i64 = 400;
const QA: i64 = 255;
const QB: i64 = 64;

struct Net {
    featureWeights: Vec<i16>, // [768][HIDDEN_SIZE]
    featureBias: Vec<i16>,    // [HIDDEN_SIZE]
    outputWeights: Vec<i16>,  // [2 * HIDDEN_SIZE], side to move first
    outputBias: i16,
}

impl Net {
    fn load(path: &str) -> Net {
        let bytes = std::fs::read(path).expect("cannot read net");
        let values: Vec<i16> = bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect();
        let needed = 768 * HIDDEN_SIZE + HIDDEN_SIZE + 2 * HIDDEN_SIZE + 1;
        assert!(values.len() >= needed && bytes.len() - 2 * needed < 64, "net size {} does not fit this shape", bytes.len());
        let (featureWeights, rest) = values.split_at(768 * HIDDEN_SIZE);
        let (featureBias, rest) = rest.split_at(HIDDEN_SIZE);
        let (outputWeights, rest) = rest.split_at(2 * HIDDEN_SIZE);
        Net {
            featureWeights: featureWeights.to_vec(),
            featureBias: featureBias.to_vec(),
            outputWeights: outputWeights.to_vec(),
            outputBias: rest[0],
        }
    }

    // Eval in centipawns from the side to move, for a side-to-move-relative board.
    fn evaluate(&self, board: &ChessBoard) -> i32 {
        let mut us: Vec<i16> = self.featureBias.clone();
        let mut them: Vec<i16> = self.featureBias.clone();
        for (piece, square) in *board {
            let colour = usize::from(piece & 8 > 0);
            let pieceType = usize::from(piece & 7);
            let square = usize::from(square);
            let usFeature = [0, 384][colour] + 64 * pieceType + square;
            let themFeature = [384, 0][colour] + 64 * pieceType + (square ^ 56);
            for index in 0..HIDDEN_SIZE {
                us[index] += self.featureWeights[usFeature * HIDDEN_SIZE + index];
                them[index] += self.featureWeights[themFeature * HIDDEN_SIZE + index];
            }
        }
        let screlu = |value: i16| {
            let clipped = i64::from(value).clamp(0, QA);
            clipped * clipped
        };
        let mut output: i64 = 0;
        for index in 0..HIDDEN_SIZE {
            output += screlu(us[index]) * i64::from(self.outputWeights[index]);
            output += screlu(them[index]) * i64::from(self.outputWeights[HIDDEN_SIZE + index]);
        }
        output /= QA;
        output += i64::from(self.outputBias);
        output *= SCALE;
        output /= QA * QB;
        output as i32
    }
}

fn sigmoid(value: f64) -> f64 {
    1.0 / (1.0 + (-value).exp())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let option = |key: &str| args.iter().position(|arg| arg == key).map(|index| args[index + 1].clone());
    let net = Net::load(&option("--net").expect("--net quantised.bin"));
    let wdl: f64 = option("--wdl").map_or(0.2, |value| value.parse().unwrap());

    if let Some(path) = option("--data") {
        let bytes = std::fs::read(&path).expect("cannot read data");
        let (records, _) = bytes.as_chunks::<32>();
        let mut losses = [0.0f64; 3]; // wdl, score only, result only
        let mut absoluteError = 0.0f64;
        for record in records {
            let board: ChessBoard = unsafe { std::mem::transmute(*record) };
            let eval = net.evaluate(&board);
            let predicted = sigmoid(eval as f64 / SCALE as f64);
            let scoreTarget = sigmoid(board.score as f64 / SCALE as f64);
            let result = board.result as f64 / 2.0;
            for (loss, blend) in losses.iter_mut().zip([wdl, 0.0, 1.0]) {
                let target = blend * result + (1.0 - blend) * scoreTarget;
                *loss += (predicted - target).powi(2);
            }
            absoluteError += (eval - board.score as i32).abs() as f64;
        }
        let count = records.len().max(1) as f64;
        println!(
            "{path}: {} positions, loss (wdl {wdl}) {:.6}, score-only {:.6}, result-only {:.6}, mean |eval - score| {:.1} cp",
            records.len(),
            losses[0] / count,
            losses[1] / count,
            losses[2] / count,
            absoluteError / count
        );
    }

    // "eval | FEN" for the first N positions of a data file. Boards are stored
    // from the side to move, so the FEN shows them with White to move; the net
    // sees the same inputs either way.
    if let (Some(path), Some(count)) = (option("--dump"), option("--count")) {
        let bytes = std::fs::read(&path).expect("cannot read data");
        let (records, _) = bytes.as_chunks::<32>();
        for record in records.iter().take(count.parse().unwrap()) {
            let board: ChessBoard = unsafe { std::mem::transmute(*record) };
            let mut squares = ['.'; 64];
            for (piece, square) in board {
                squares[usize::from(square)] = b"PNBRQK??pnbrqk"[usize::from(piece)] as char;
            }
            let ranks: Vec<String> = (0..8)
                .rev()
                .map(|rank| {
                    let mut text = String::new();
                    let mut empty = 0;
                    for file in 0..8 {
                        let square = squares[rank * 8 + file];
                        if square == '.' {
                            empty += 1;
                            continue;
                        }
                        if empty > 0 {
                            text.push_str(&empty.to_string());
                            empty = 0;
                        }
                        text.push(square);
                    }
                    if empty > 0 {
                        text.push_str(&empty.to_string());
                    }
                    text
                })
                .collect();
            println!("{} | {} w - - 0 1", net.evaluate(&board), ranks.join("/"));
        }
    }

    if let Some(path) = option("--fens") {
        for line in std::fs::read_to_string(&path).expect("cannot read fens").lines() {
            let fen = line.trim();
            if fen.is_empty() {
                continue;
            }
            let board = ChessBoard::from_str(&format!("{fen} | 0 | 0.5")).expect("bad fen");
            println!("{} | {fen}", net.evaluate(&board));
        }
    }
}
