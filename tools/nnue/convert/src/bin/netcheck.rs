// Scores a quantised net (bullet's quantised.bin, (768 -> H)x2 -> N output buckets, H = --hidden,
// SCReLU) on a bulletformat data file with plain integer inference, the same arithmetic
// the engine uses, and prints reference evals for FENs to test the engine's NNUE code
// against. N (1 for petir256a, 8 for petir256b) is read from the file size; the bucket is
// (pieces on the board - 2) / ceil(32 / N), as bullet's MaterialCount picks it.
//
//   netcheck --net quantised.bin [--hidden 256] --data check.data [--wdl 0.2] [--fens file]
//
// Loss = mean (sigmoid(eval / 400) - target)^2, target = wdl * result + (1 - wdl) * sigmoid(score / 400),
// as in training; also shown for wdl 0 (score only) and wdl 1 (result only).

#![allow(non_snake_case)] // camelCase names, as in the engine

use bulletformat::ChessBoard;
use std::str::FromStr;

const DEFAULT_HIDDEN_SIZE: usize = 256;
const SCALE: i64 = 400;
const QA: i64 = 255;
const QB: i64 = 64;

struct Net {
    featureWeights: Vec<i16>, // [768][hiddenSize]
    featureBias: Vec<i16>,    // [hiddenSize]
    outputWeights: Vec<i16>,  // [buckets][2 * hiddenSize], side to move first
    outputBias: Vec<i16>,     // [buckets]
    buckets: usize,
    hiddenSize: usize,
}

impl Net {
    fn load(path: &str, hiddenSize: usize) -> Net {
        let bytes = std::fs::read(path).expect("cannot read net");
        let values: Vec<i16> = bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect();
        // The file is padded to a multiple of 64 bytes, less than one bucket's worth.
        let firstLayer = 768 * hiddenSize + hiddenSize;
        let perBucket = 2 * hiddenSize + 1;
        assert!(values.len() >= firstLayer + perBucket, "net size {} does not fit this shape", bytes.len());
        let buckets = (values.len() - firstLayer) / perBucket;
        let needed = firstLayer + buckets * perBucket;
        assert!(bytes.len() - 2 * needed < 64 && (1..=32).contains(&buckets), "net size {} does not fit this shape", bytes.len());
        let (featureWeights, rest) = values.split_at(768 * hiddenSize);
        let (featureBias, rest) = rest.split_at(hiddenSize);
        let (outputWeights, rest) = rest.split_at(buckets * 2 * hiddenSize);
        Net {
            featureWeights: featureWeights.to_vec(),
            featureBias: featureBias.to_vec(),
            outputWeights: outputWeights.to_vec(),
            outputBias: rest[..buckets].to_vec(),
            buckets,
            hiddenSize,
        }
    }

    // Eval in centipawns from the side to move, for a side-to-move-relative board.
    fn evaluate(&self, board: &ChessBoard) -> i32 {
        let mut us: Vec<i16> = self.featureBias.clone();
        let mut them: Vec<i16> = self.featureBias.clone();
        let mut pieces = 0;
        for (piece, square) in *board {
            pieces += 1;
            let colour = usize::from(piece & 8 > 0);
            let pieceType = usize::from(piece & 7);
            let square = usize::from(square);
            let usFeature = [0, 384][colour] + 64 * pieceType + square;
            let themFeature = [384, 0][colour] + 64 * pieceType + (square ^ 56);
            for index in 0..self.hiddenSize {
                us[index] += self.featureWeights[usFeature * self.hiddenSize + index];
                them[index] += self.featureWeights[themFeature * self.hiddenSize + index];
            }
        }
        let bucket = (pieces - 2) / 32usize.div_ceil(self.buckets);
        let weights = &self.outputWeights[bucket * 2 * self.hiddenSize..(bucket + 1) * 2 * self.hiddenSize];
        let screlu = |value: i16| {
            let clipped = i64::from(value).clamp(0, QA);
            clipped * clipped
        };
        let mut output: i64 = 0;
        for index in 0..self.hiddenSize {
            output += screlu(us[index]) * i64::from(weights[index]);
            output += screlu(them[index]) * i64::from(weights[self.hiddenSize + index]);
        }
        output /= QA;
        output += i64::from(self.outputBias[bucket]);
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
    let hiddenSize: usize = option("--hidden").map_or(DEFAULT_HIDDEN_SIZE, |value| value.parse().unwrap());
    let net = Net::load(&option("--net").expect("--net quantised.bin"), hiddenSize);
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
