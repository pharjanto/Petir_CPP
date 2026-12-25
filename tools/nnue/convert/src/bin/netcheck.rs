// Scores a quantised net (bullet's quantised.bin, (768 -> H)x2 -> N output buckets, H = --hidden,
// SCReLU) on a bulletformat data file with plain integer inference, the same arithmetic
// the engine uses, and prints reference evals for FENs to test the engine's NNUE code
// against. N (1 for petir256a, 8 for petir256b) is read from the file size; the bucket is
// (pieces on the board - 2) / ceil(32 / N), as bullet's MaterialCount picks it.
//
// The kind of inputs (petir-train's inputs argument) is read from the net: the file size
// gives the number of 768-input sets, and a mirrored net has nothing in its weights for the
// own king on files e-h, which never occurs in training. It is printed to stderr.
//
//   netcheck --net quantised.bin [--hidden 256] --data check.data [--wdl 0.2] [--fens file]
//
// Loss = mean (sigmoid(eval / K) - target)^2, target = wdl * result + (1 - wdl) * sigmoid(score / K),
// as in training; also shown for wdl 0 (score only) and wdl 1 (result only). K is the win
// scale, --win-scale (default 400); give the value the net was trained with.
//
//   netcheck --fit-scale train.data      the K that fits the file's results to its scores
//
// Error bars by game: the check set (check.data) is shuffled, so this mode reads the
// original datagen files of the check set instead, where each game's positions are stored
// in order. Positions of one game share its result, so the standard errors treat a game,
// not a position, as one sample. With --net2 it also prints net2 - net and its error.
// It also prints the mean of eval - score (side to move): on petir-convert --probe's
// check-capture.raw that is the net's lean above the best quiet move's value.
//
//   netcheck --net a.bin [--hidden 256] [--net2 b.bin --hidden2 1024]
//            --raw C:\nnue\data --files C:\nnue\train\holdout.txt [--resamples 1000]

#![allow(non_snake_case)] // camelCase names, as in the engine

use bulletformat::ChessBoard;
use std::path::Path;
use std::str::FromStr;

#[allow(dead_code)] // REJECT_REASONS is only used by petir-convert
#[path = "../record.rs"]
mod record;

const DEFAULT_HIDDEN_SIZE: usize = 256;
const SCALE: i64 = 400;
const QA: i64 = 255;
const QB: i64 = 64;

// The zone of a side's own king after mirroring, seen from that side: files a-d, rank 1
// first. The same table is in src/nnue.cpp and ../../train/src/main.rs.
#[rustfmt::skip]
const KING_ZONES_4: [usize; 32] = [
    0, 0, 0, 1,
    2, 2, 2, 2,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
    3, 3, 3, 3,
];
// Weights that training never touches decay to 0 or +-1; used rows have some in the hundreds.
const UNUSED_WEIGHT_LIMIT: u16 = 16;

struct Net {
    featureWeights: Vec<i16>, // [inputSets][768][hiddenSize]
    featureBias: Vec<i16>,    // [hiddenSize]
    outputWeights: Vec<i16>,  // [buckets][2 * hiddenSize], side to move first
    outputBias: Vec<i16>,     // [buckets]
    buckets: usize,
    hiddenSize: usize,
    inputSets: usize, // 1, or 4 with one set per king zone
    mirrored: bool,
}

impl Net {
    fn load(path: &str, hiddenSize: usize) -> Net {
        let bytes = std::fs::read(path).expect("cannot read net");
        let values: Vec<i16> = bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect();
        // The file is padded to a multiple of 64 bytes, less than one bucket's worth. An
        // input set is far larger than all output buckets together, so the size decides both.
        let perSet = 768 * hiddenSize;
        let perBucket = 2 * hiddenSize + 1;
        let inputSets = values.len() / perSet;
        assert!([1, 4].contains(&inputSets), "net size {} does not fit this shape", bytes.len());
        let firstLayer = inputSets * perSet + hiddenSize;
        assert!(values.len() >= firstLayer + perBucket, "net size {} does not fit this shape", bytes.len());
        let buckets = (values.len() - firstLayer) / perBucket;
        let needed = firstLayer + buckets * perBucket;
        assert!(bytes.len() - 2 * needed < 64 && (1..=32).contains(&buckets), "net size {} does not fit this shape", bytes.len());
        let (featureWeights, rest) = values.split_at(inputSets * perSet);
        let largestOwnKingWeight = (0..inputSets * 64)
            .filter(|index| index % 8 > 3)
            .flat_map(|index| {
                let row = 768 * (index / 64) + 64 * 5 + index % 64;
                &featureWeights[row * hiddenSize..(row + 1) * hiddenSize]
            })
            .map(|weight| weight.unsigned_abs())
            .max()
            .unwrap();
        let mirrored = largestOwnKingWeight <= UNUSED_WEIGHT_LIMIT;
        assert!(mirrored || inputSets == 1, "a net with king zones must be mirrored");
        eprintln!("{path}: {} inputs, {inputSets} input set(s), {buckets} output bucket(s)", if mirrored { "mirrored" } else { "plain" });
        let (featureBias, rest) = rest.split_at(hiddenSize);
        let (outputWeights, rest) = rest.split_at(buckets * 2 * hiddenSize);
        Net {
            featureWeights: featureWeights.to_vec(),
            featureBias: featureBias.to_vec(),
            outputWeights: outputWeights.to_vec(),
            outputBias: rest[..buckets].to_vec(),
            buckets,
            hiddenSize,
            inputSets,
            mirrored,
        }
    }

    // First input of the set for a side's own king (square seen from that side), and the
    // flip of every square in that side's view.
    fn viewOf(&self, kingSquare: usize) -> (usize, usize) {
        let flip = if self.mirrored && kingSquare % 8 > 3 { 7 } else { 0 };
        let square = kingSquare ^ flip;
        let set = if self.inputSets == 1 { 0 } else { KING_ZONES_4[square / 8 * 4 + square % 8] };
        (768 * set, flip)
    }

    // Eval in centipawns from the side to move, for a side-to-move-relative board.
    fn evaluate(&self, board: &ChessBoard) -> i32 {
        let mut us: Vec<i16> = self.featureBias.clone();
        let mut them: Vec<i16> = self.featureBias.clone();
        let mut pieces = 0;
        let (usSet, usFlip) = self.viewOf(usize::from(board.our_ksq()));
        let (themSet, themFlip) = self.viewOf(usize::from(board.opp_ksq()));
        for (piece, square) in *board {
            pieces += 1;
            let colour = usize::from(piece & 8 > 0);
            let pieceType = usize::from(piece & 7);
            let square = usize::from(square);
            let usFeature = usSet + [0, 384][colour] + 64 * pieceType + (square ^ usFlip);
            let themFeature = themSet + [384, 0][colour] + 64 * pieceType + (square ^ 56 ^ themFlip);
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

// Centipawns per unit of log-odds when an eval or a score is read as a win chance:
// --win-scale, the value the net was trained with (petir-train's winScale, 400 by default).
static WIN_SCALE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

fn winChance(centipawns: f64) -> f64 {
    sigmoid(centipawns / WIN_SCALE.get().copied().unwrap_or(SCALE as f64))
}

// --fit-scale: the win scale K that best fits game results to sigmoid(score / K) over a
// whole bulletformat file (least squares, scores binned by the centipawn), and the actual
// result of the side to move by score. Train with petir-train's winScale set to K, so the
// score and result targets agree and the net keeps the units of the data's scores.
fn fitScale(path: &str) {
    use std::io::Read;
    const LIMIT: i32 = 3000;
    let mut counts = vec![0u64; (2 * LIMIT + 1) as usize];
    let mut resultSums = vec![0.0f64; (2 * LIMIT + 1) as usize];
    let mut file = std::io::BufReader::with_capacity(1 << 24, std::fs::File::open(path).expect("cannot read data"));
    let mut chunk = vec![0u8; 32 << 16];
    let mut total = 0u64;
    loop {
        let mut filled = 0;
        while filled < chunk.len() {
            let read = file.read(&mut chunk[filled..]).expect("read error");
            if read == 0 {
                break;
            }
            filled += read;
        }
        for record in chunk[..filled - filled % 32].chunks_exact(32) {
            let score = i32::from(i16::from_le_bytes([record[24], record[25]]));
            total += 1;
            if score.abs() <= LIMIT {
                let index = (score + LIMIT) as usize;
                counts[index] += 1;
                resultSums[index] += f64::from(record[26]) / 2.0;
            }
        }
        if filled < chunk.len() {
            break;
        }
    }
    println!("{path}: {total} positions");
    for limit in [1000, LIMIT] {
        let loss = |scale: f64| {
            let mut sum = 0.0;
            for score in -limit..=limit {
                let index = (score + LIMIT) as usize;
                if counts[index] > 0 {
                    let mean = resultSums[index] / counts[index] as f64;
                    sum += counts[index] as f64 * (sigmoid(f64::from(score) / scale) - mean).powi(2);
                }
            }
            sum
        };
        let best = (100..=800).min_by(|&a, &b| loss(f64::from(a)).total_cmp(&loss(f64::from(b)))).unwrap();
        let used: u64 = (-limit..=limit).map(|score| counts[(score + LIMIT) as usize]).sum();
        println!("  |score| <= {limit}: best win scale {best} cp ({used} positions)");
    }
    println!("  score band       positions  actual result  sigmoid(s/400)");
    for centre in (100..=600).step_by(100) {
        let (mut count, mut sum) = (0u64, 0.0);
        for score in centre - 25..=centre + 25 {
            for signed in [score, -score] {
                let index = (signed + LIMIT) as usize;
                // Seen from the side ahead: a -score position's result counts as 1 - result.
                count += counts[index];
                sum += if signed > 0 { resultSums[index] } else { counts[index] as f64 - resultSums[index] };
            }
        }
        println!("  {:>4} +- 25 cp {:>12} {:>13.3} {:>15.3}", centre, count, sum / count as f64, sigmoid(f64::from(centre) / 400.0));
    }
}

const LOSS_NAMES: [&str; 3] = ["blended", "score-only", "result-only"];

// The net's eval and its three losses on one position: blended (wdl), score only, result only.
fn positionLosses(net: &Net, board: &ChessBoard, wdl: f64) -> (i32, [f64; 3]) {
    let eval = net.evaluate(board);
    let predicted = winChance(eval as f64);
    let scoreTarget = winChance(board.score as f64);
    let result = board.result as f64 / 2.0;
    let losses = [wdl, 0.0, 1.0].map(|blend| {
        let target = blend * result + (1.0 - blend) * scoreTarget;
        (predicted - target).powi(2)
    });
    (eval, losses)
}

// |score| bands for the eval - score bias, in centipawns.
const BAND_LIMITS: [i32; 4] = [100, 300, 1000, i32::MAX];
const BAND_NAMES: [&str; 4] = ["|score| 0-100", "100-300", "300-1000", "over 1000"];

fn bandOf(score: i32) -> usize {
    BAND_LIMITS.iter().position(|&limit| score.abs() <= limit).unwrap()
}

struct Game {
    positions: f64,
    lossSums: Vec<[f64; 3]>,       // per net
    biasSums: Vec<f64>,            // per net: eval - score, centipawns, side to move
    probabilityBiasSums: Vec<f64>, // per net: sigmoid(eval) - sigmoid(score)
    bandPositions: [f64; 4],
    bandBiasSums: Vec<[f64; 4]>, // per net: eval - score by |score| band
}

// Mean of per-game sums over all positions (sum of values / sum of positions), and its
// standard error with each game as one sample.
fn meanByGame(values: &[f64], positions: &[f64]) -> (f64, f64) {
    let games = values.len() as f64;
    let total: f64 = positions.iter().sum();
    let mean = values.iter().sum::<f64>() / total;
    let spread: f64 = values.iter().zip(positions).map(|(value, count)| (value - mean * count).powi(2)).sum();
    (mean, (spread * games / (games - 1.0)).sqrt() / total)
}

// splitmix64, for the bootstrap.
fn nextRandom(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

// Losses of one or two nets on the check-set files in game order, with errors by game.
fn checkByGame(nets: &[&Net], directory: &str, listPath: &str, wdl: f64, resamples: usize) {
    let names: Vec<String> = std::fs::read_to_string(listPath)
        .expect("cannot read the file list")
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    let mut games: Vec<Game> = Vec::new();
    let mut positionSquares = [0.0f64; 3]; // sum over positions of (loss net2 - loss net)^2
    let mut rejected = 0u64;
    for name in &names {
        let bytes = std::fs::read(Path::new(directory).join(name)).expect("cannot read a data file");
        let (records, _) = bytes.as_chunks::<{ record::RECORD_SIZE }>();
        // A game's records are written together, in move order, all with the game's
        // result, and pieces only come off. A new game starts when the result changes,
        // the full move number drops or the piece count goes up.
        let mut previous: Option<(u8, u8, u32)> = None;
        for bytes in records {
            let Ok(position) = record::decode(bytes) else {
                rejected += 1;
                continue;
            };
            let key = (bytes[26], bytes[31], u64::from_le_bytes(bytes[0..8].try_into().unwrap()).count_ones());
            let newGame = previous.is_none_or(|(result, moveNumber, pieces)| key.0 != result || key.1 < moveNumber || key.2 > pieces);
            previous = Some(key);
            if newGame {
                games.push(Game {
                    positions: 0.0,
                    lossSums: vec![[0.0; 3]; nets.len()],
                    biasSums: vec![0.0; nets.len()],
                    probabilityBiasSums: vec![0.0; nets.len()],
                    bandPositions: [0.0; 4],
                    bandBiasSums: vec![[0.0; 4]; nets.len()],
                });
            }
            let game = games.last_mut().unwrap();
            let board = record::toBullet(&position);
            game.positions += 1.0;
            let band = bandOf(i32::from(board.score));
            game.bandPositions[band] += 1.0;
            let scoreProbability = winChance(board.score as f64);
            let mut losses = [[0.0f64; 3]; 2];
            for (index, net) in nets.iter().enumerate() {
                let (eval, positionLoss) = positionLosses(net, &board, wdl);
                losses[index] = positionLoss;
                for kind in 0..3 {
                    game.lossSums[index][kind] += losses[index][kind];
                }
                game.biasSums[index] += f64::from(eval - i32::from(board.score));
                game.probabilityBiasSums[index] += winChance(eval as f64) - scoreProbability;
                game.bandBiasSums[index][band] += f64::from(eval - i32::from(board.score));
            }
            for kind in 0..3 {
                positionSquares[kind] += (losses[1][kind] - losses[0][kind]).powi(2);
            }
        }
    }
    let positions: Vec<f64> = games.iter().map(|game| game.positions).collect();
    let total: f64 = positions.iter().sum();
    println!(
        "{} files, {} positions ({} rejected), {} games, {:.1} positions per game; +- is one standard error by game",
        names.len(),
        total,
        rejected,
        games.len(),
        total / games.len() as f64
    );
    for (index, label) in ["net", "net2"].iter().take(nets.len()).enumerate() {
        let parts: Vec<String> = (0..3)
            .map(|kind| {
                let sums: Vec<f64> = games.iter().map(|game| game.lossSums[index][kind]).collect();
                let (mean, error) = meanByGame(&sums, &positions);
                format!("{} {:.6} +- {:.6}", LOSS_NAMES[kind], mean, error)
            })
            .collect();
        let biasSums: Vec<f64> = games.iter().map(|game| game.biasSums[index]).collect();
        let (bias, biasError) = meanByGame(&biasSums, &positions);
        println!("{label}: {}, eval - score {:+.1} +- {:.1} cp", parts.join(", "), bias, biasError);
        let probabilitySums: Vec<f64> = games.iter().map(|game| game.probabilityBiasSums[index]).collect();
        let (probabilityBias, probabilityError) = meanByGame(&probabilitySums, &positions);
        let bands: Vec<String> = (0..4)
            .map(|band| {
                let sums: Vec<f64> = games.iter().map(|game| game.bandBiasSums[index][band]).collect();
                let counts: Vec<f64> = games.iter().map(|game| game.bandPositions[band]).collect();
                let (mean, error) = meanByGame(&sums, &counts);
                format!("{} {:+.1} +- {:.1}", BAND_NAMES[band], mean, error)
            })
            .collect();
        println!(
            "  {label} bias: win probability {:+.2} +- {:.2} points; cp by band: {}",
            100.0 * probabilityBias,
            100.0 * probabilityError,
            bands.join(", ")
        );
    }
    let bandCounts: Vec<String> = (0..4)
        .map(|band| format!("{} {:.1}%", BAND_NAMES[band], 100.0 * games.iter().map(|game| game.bandPositions[band]).sum::<f64>() / total))
        .collect();
    println!("  positions by band: {}", bandCounts.join(", "));
    if nets.len() < 2 {
        return;
    }
    let biasDifferences: Vec<f64> = games.iter().map(|game| game.biasSums[1] - game.biasSums[0]).collect();
    let (biasDifference, biasDifferenceError) = meanByGame(&biasDifferences, &positions);
    println!("net2 - net, eval - score: {biasDifference:+.1} +- {biasDifferenceError:.1} cp (error by game)");

    // net2 - net, paired on the same positions. Bootstrap: resample whole games.
    println!("net2 - net (negative: net2 better); error by game, by position as if positions were independent, and a bootstrap 95% interval over {resamples} game resamples");
    let mut state = 0x5eed_u64;
    for kind in 0..3 {
        let differences: Vec<f64> = games.iter().map(|game| game.lossSums[1][kind] - game.lossSums[0][kind]).collect();
        let netSums: Vec<f64> = games.iter().map(|game| game.lossSums[0][kind]).collect();
        let (difference, error) = meanByGame(&differences, &positions);
        let netLoss = netSums.iter().sum::<f64>() / total;
        let positionError = ((positionSquares[kind] / total - difference * difference) / (total - 1.0)).sqrt();
        let mut samples: Vec<f64> = (0..resamples)
            .map(|_| {
                let (mut sum, mut count) = (0.0, 0.0);
                for _ in 0..games.len() {
                    let pick = ((nextRandom(&mut state) as u128 * games.len() as u128) >> 64) as usize;
                    sum += differences[pick];
                    count += positions[pick];
                }
                sum / count
            })
            .collect();
        samples.sort_by(f64::total_cmp);
        let low = samples[(resamples as f64 * 0.025) as usize];
        let high = samples[((resamples as f64 * 0.975) as usize).min(resamples - 1)];
        println!(
            "  {:<11} {:+.6} ({:+.2}%) +- {:.6} (by position +- {:.6}), z {:+.1}, 95% {:+.6} .. {:+.6}",
            LOSS_NAMES[kind],
            difference,
            100.0 * difference / netLoss,
            error,
            positionError,
            difference / error,
            low,
            high
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let option = |key: &str| args.iter().position(|arg| arg == key).map(|index| args[index + 1].clone());
    if let Some(value) = option("--win-scale") {
        WIN_SCALE.set(value.parse().expect("--win-scale centipawns")).unwrap();
    }
    if let Some(path) = option("--fit-scale") {
        fitScale(&path);
        return;
    }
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
            let (eval, positionLoss) = positionLosses(&net, &board, wdl);
            for (loss, value) in losses.iter_mut().zip(positionLoss) {
                *loss += value;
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

    if let (Some(directory), Some(listPath)) = (option("--raw"), option("--files")) {
        let hiddenSize2: usize = option("--hidden2").map_or(DEFAULT_HIDDEN_SIZE, |value| value.parse().unwrap());
        let net2 = option("--net2").map(|path| Net::load(&path, hiddenSize2));
        let nets: Vec<&Net> = std::iter::once(&net).chain(net2.as_ref()).collect();
        let resamples: usize = option("--resamples").map_or(1000, |value| value.parse().unwrap());
        checkByGame(&nets, &directory, &listPath, wdl, resamples);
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
