// Win-chance curve per number of pieces for the score labels of a bulletformat file.
//
// Training reads a score as the win chance sigmoid(score / K), with one K for the whole
// file. The games say otherwise: with K 174 a score of +200 counts as 76% everywhere, but
// with 6-9 pieces it brings far less and with 26 or more it brings more. This tool fits
//
//   p(score) = (sigmoid((score - draw) / width) + sigmoid((score + draw) / width)) / 2
//
// to the results, separately for every number of pieces from 6 to 32 (kings and pawns
// included), and writes each score as the one that means p at a new scale:
// scale * ln(p / (1 - p)). petir-train, netcheck and the engine need no change, but the net
// must be trained and checked with the new scale as its win scale. "draw" is the score at
// which a win and a draw are about equally likely; draw 0 is a plain K = width.
//
// The scale is chosen so that scores up to 400 keep their mean size in positions with 14
// pieces or more: the engine's search margins are in those units. Positions with 5 pieces or
// fewer keep their labels: petir-convert --syzygy made them exact.
//
//   labelcurve --fit train.data --check check.data --win-scale 174 --out curve.txt
//              [--sample 0.1]         share of train.data to read, in blocks over the file
//   labelcurve --apply curve.txt --in train.data --out new.data
//
// --win-scale is the K the scores are read with today (netcheck --fit-scale). curve.txt: a
// line "scale N", then a line "pieces draw width" per number of pieces; # starts a comment.

#![allow(non_snake_case)] // camelCase names, as in the engine

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};

const RECORD_SIZE: usize = 32;
const SCORE: usize = 24; // i16, from the side to move
const RESULT: usize = 26; // 0 lost, 1 draw, 2 won, for the side to move
const FIRST_PIECES: usize = 6;
const MAX_PIECES: usize = 32;
const LIMIT: usize = 3000; // larger scores are left out of the fit
const MAX_LABEL: f64 = 19999.0; // petir-convert rejects scores from 20000 on (mates)
const UNIT_PIECES: usize = 14; // the scale keeps the score units from this many pieces on,
const UNIT_SCORE: usize = 400; // over scores up to this size
const BLOCK: usize = RECORD_SIZE << 15; // 1 MB

fn sigmoid(value: f64) -> f64 {
    1.0 / (1.0 + (-value).exp())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Curve {
    draw: f64,
    width: f64,
}

impl Curve {
    fn winChance(&self, score: f64) -> f64 {
        (sigmoid((score - self.draw) / self.width) + sigmoid((score + self.draw) / self.width)) / 2.0
    }

    // ln(p / (1 - p)). The chance of not winning is added up on its own, because 1 - p loses
    // all its digits for large scores.
    fn logOdds(&self, score: f64) -> f64 {
        let notWon = (sigmoid((self.draw - score) / self.width) + sigmoid((-self.draw - score) / self.width)) / 2.0;
        (self.winChance(score) / notWon).ln()
    }

    // The score that means the same win chance at the given scale.
    fn label(&self, score: i16, scale: f64) -> i16 {
        (scale * self.logOdds(f64::from(score))).clamp(-MAX_LABEL, MAX_LABEL).round() as i16
    }
}

// Results by number of pieces and |score|, seen from the side the score favours.
struct Histogram {
    bins: Vec<[f64; 3]>, // positions, sum of results, sum of squared results
}

impl Histogram {
    fn new() -> Histogram {
        Histogram { bins: vec![[0.0; 3]; (MAX_PIECES + 1) * (LIMIT + 1)] }
    }

    fn add(&mut self, bytes: &[u8]) {
        for record in bytes.chunks_exact(RECORD_SIZE) {
            let pieces = u64::from_le_bytes(record[..8].try_into().unwrap()).count_ones() as usize;
            let score = i32::from(i16::from_le_bytes([record[SCORE], record[SCORE + 1]]));
            let size = score.unsigned_abs() as usize;
            if pieces > MAX_PIECES || size > LIMIT {
                continue;
            }
            let own = f64::from(record[RESULT]) / 2.0;
            let result = if score < 0 { 1.0 - own } else { own };
            let bin = &mut self.bins[pieces * (LIMIT + 1) + size];
            bin[0] += 1.0;
            bin[1] += result;
            bin[2] += result * result;
        }
    }

    fn of(&self, pieces: usize) -> &[[f64; 3]] {
        &self.bins[pieces * (LIMIT + 1)..][..LIMIT + 1]
    }

    fn count(&self, pieces: usize) -> f64 {
        self.of(pieces).iter().map(|bin| bin[0]).sum()
    }

    // Sum over the positions of (chance - result)^2.
    fn loss(&self, pieces: usize, chance: impl Fn(f64) -> f64) -> f64 {
        let squares = |(score, bin): (usize, &[f64; 3])| {
            let p = chance(score as f64);
            bin[2] - 2.0 * p * bin[1] + p * p * bin[0]
        };
        self.of(pieces).iter().enumerate().filter(|(_, bin)| bin[0] > 0.0).map(squares).sum()
    }
}

// Reads the given share of a file in blocks spread evenly over it.
fn readHistogram(path: &str, share: f64) -> Histogram {
    let mut file = File::open(path).expect("cannot read data");
    let blocks = file.metadata().unwrap().len().div_ceil(BLOCK as u64);
    let wanted = ((blocks as f64 * share).ceil() as u64).clamp(1, blocks);
    let mut histogram = Histogram::new();
    let mut buffer = Vec::with_capacity(BLOCK);
    for index in 0..wanted {
        file.seek(SeekFrom::Start(index * blocks / wanted * BLOCK as u64)).unwrap();
        buffer.clear();
        Read::by_ref(&mut file).take(BLOCK as u64).read_to_end(&mut buffer).expect("read error");
        histogram.add(&buffer);
    }
    histogram
}

// Least squares: a coarse grid, then smaller and smaller steps around the best point.
fn fitCurve(histogram: &Histogram, pieces: usize, maxDraw: f64) -> Curve {
    let loss = |curve: Curve| histogram.loss(pieces, |score| curve.winChance(score));
    let mut best = Curve { draw: 0.0, width: 150.0 };
    let mut bestLoss = loss(best);
    for draw in (0..=(maxDraw / 40.0) as usize).map(|step| 40.0 * step as f64) {
        for width in (0..20).map(|step| 40.0 + 20.0 * f64::from(step)) {
            let curve = Curve { draw, width };
            let value = loss(curve);
            if value < bestLoss {
                (best, bestLoss) = (curve, value);
            }
        }
    }
    let mut step = 16.0;
    while step >= 0.5 {
        let mut moved = false;
        for (draw, width) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 1.0)] {
            let curve = Curve {
                draw: (best.draw + step * draw).clamp(0.0, maxDraw),
                width: (best.width + step * width).max(10.0),
            };
            let value = loss(curve);
            if value < bestLoss {
                (best, bestLoss, moved) = (curve, value, true);
            }
        }
        if !moved {
            step /= 2.0;
        }
    }
    best
}

fn fit(trainPath: &str, checkPath: &str, share: f64, winScale: f64, outPath: &str) {
    let train = readHistogram(trainPath, share);
    let check = readHistogram(checkPath, 1.0);
    let range = FIRST_PIECES..=MAX_PIECES;
    let curves: Vec<Curve> = range.clone().map(|pieces| fitCurve(&train, pieces, 600.0)).collect();
    let scales: Vec<Curve> = range.clone().map(|pieces| fitCurve(&train, pieces, 0.0)).collect();

    // Labels are proportional to the scale, so one pass at scale 1 gives the factor.
    let (mut scoreSum, mut labelSum) = (0.0, 0.0);
    for pieces in UNIT_PIECES..=MAX_PIECES {
        for (score, bin) in train.of(pieces).iter().enumerate().take(UNIT_SCORE + 1) {
            scoreSum += bin[0] * score as f64;
            labelSum += bin[0] * curves[pieces - FIRST_PIECES].logOdds(score as f64);
        }
    }
    let labelScale = (scoreSum / labelSum).round();
    println!("label scale {labelScale}: keeps the units of scores up to {UNIT_SCORE} with {UNIT_PIECES} pieces or more\n");

    let mut text = format!("# win-chance curves from {trainPath}: pieces draw width\nscale {labelScale}\n");
    println!("pieces  positions    K alone |  draw width | win % at +50 +100 +200 +400 (one K: {:.0} {:.0} {:.0} {:.0}) | label of the same scores",
        100.0 * sigmoid(50.0 / winScale), 100.0 * sigmoid(100.0 / winScale), 100.0 * sigmoid(200.0 / winScale), 100.0 * sigmoid(400.0 / winScale));
    for pieces in range {
        let (curve, scale) = (curves[pieces - FIRST_PIECES], scales[pieces - FIRST_PIECES]);
        text += &format!("{pieces} {} {}\n", curve.draw, curve.width);
        print!("{pieces:>6} {:>10} {:>10.1} | {:>5.1} {:>5.1} |", train.count(pieces), scale.width, curve.draw, curve.width);
        for score in [50, 100, 200, 400] {
            print!(" {:>4.0}", 100.0 * curve.winChance(f64::from(score)));
        }
        print!(" |");
        for score in [50, 100, 200, 400, 800] {
            print!(" {:>5}", curve.label(score, labelScale));
        }
        println!();
    }
    std::fs::write(outPath, text).expect("cannot write the curve");

    println!("\nerror of the score label against the results of unseen games, x1e-5 ({checkPath})");
    println!("pieces   one K {winScale}   K per count   curve per count   best possible (own mean per score)");
    let mut sums = [0.0f64; 5];
    for (first, last) in [(6, 9), (10, 13), (14, 17), (18, 21), (22, 25), (26, 29), (30, 32)] {
        let mut group = [0.0f64; 5];
        for pieces in first..=last {
            let bins = check.of(pieces);
            // Mean result per 10 cp of the check set itself: a floor for any curve.
            let floor: f64 = bins.chunks(10).map(|part| {
                let total = part.iter().fold([0.0; 3], |sum, bin| [sum[0] + bin[0], sum[1] + bin[1], sum[2] + bin[2]]);
                if total[0] > 0.0 { total[2] - total[1] * total[1] / total[0] } else { 0.0 }
            }).sum();
            let index = pieces - FIRST_PIECES;
            group[0] += check.count(pieces);
            group[1] += check.loss(pieces, |score| sigmoid(score / winScale));
            group[2] += check.loss(pieces, |score| scales[index].winChance(score));
            group[3] += check.loss(pieces, |score| curves[index].winChance(score));
            group[4] += floor;
        }
        printErrors(&format!("{first:>2}-{last}"), &group);
        sums.iter_mut().zip(group).for_each(|(sum, value)| *sum += value);
    }
    printErrors("all", &sums);
}

fn printErrors(name: &str, sums: &[f64; 5]) {
    let mean = |index: usize| 1e5 * sums[index] / sums[0].max(1.0);
    println!("{name:<6} {:>10.1} {:>13.1} {:>17.1} {:>17.1}", mean(1), mean(2), mean(3), mean(4));
}

fn parseCurves(text: &str) -> (f64, Vec<Curve>) {
    let mut content = text.lines().filter(|line| !line.starts_with('#') && !line.trim().is_empty());
    let scale: f64 = content
        .next()
        .and_then(|line| line.strip_prefix("scale "))
        .and_then(|value| value.trim().parse().ok())
        .expect("the curve file must begin with a line \"scale N\"");
    assert!((50.0..=500.0).contains(&scale), "curve file: scale {scale} is not between 50 and 500");
    let lines: Vec<Vec<f64>> = content
        .map(|line| line.split_whitespace().map(|word| word.parse().expect("a number in the curve file")).collect())
        .collect();
    let curves: Vec<Curve> = lines.iter().map(|line| Curve { draw: line[1], width: line[2] }).collect();
    assert_eq!(curves.len(), MAX_PIECES + 1 - FIRST_PIECES, "the curve file needs one line for every number of pieces from 6 to 32");
    for (index, line) in lines.iter().enumerate() {
        assert!(line.len() == 3 && line[0] == (FIRST_PIECES + index) as f64, "curve file: wrong line for {} pieces", FIRST_PIECES + index);
        assert!(line[1] >= 0.0 && line[2] >= 10.0, "curve file: draw below 0 or width below 10");
    }
    (scale, curves)
}

// New label by number of pieces and old score; positions with 5 pieces or fewer keep theirs.
struct LabelTable {
    labels: Vec<i16>,
}

impl LabelTable {
    fn new(curves: &[Curve], scale: f64) -> LabelTable {
        let labels = curves.iter().flat_map(|curve| (i16::MIN..=i16::MAX).map(move |score| curve.label(score, scale))).collect();
        LabelTable { labels }
    }

    fn relabel(&self, record: &mut [u8]) {
        let pieces = u64::from_le_bytes(record[..8].try_into().unwrap()).count_ones() as usize;
        if pieces >= FIRST_PIECES {
            let score = i16::from_le_bytes([record[SCORE], record[SCORE + 1]]);
            let index = ((pieces - FIRST_PIECES) << 16) + (i32::from(score) - i32::from(i16::MIN)) as usize;
            record[SCORE..SCORE + 2].copy_from_slice(&self.labels[index].to_le_bytes());
        }
    }
}

fn apply(curvePath: &str, inPath: &str, outPath: &str) {
    let (scale, curves) = parseCurves(&std::fs::read_to_string(curvePath).expect("cannot read the curve file"));
    let table = LabelTable::new(&curves, scale);
    let mut input = File::open(inPath).expect("cannot read data");
    let size = input.metadata().unwrap().len();
    assert!(size % RECORD_SIZE as u64 == 0, "{inPath} is not a whole number of records");
    // create_new: never writes over an existing file.
    let mut output = BufWriter::with_capacity(BLOCK, File::create_new(outPath).expect("cannot create the output file"));
    let mut buffer = Vec::with_capacity(16 * BLOCK);
    let mut written = 0u64;
    loop {
        buffer.clear();
        Read::by_ref(&mut input).take(16 * BLOCK as u64).read_to_end(&mut buffer).expect("read error");
        if buffer.is_empty() {
            break;
        }
        buffer.chunks_exact_mut(RECORD_SIZE).for_each(|record| table.relabel(record));
        output.write_all(&buffer).expect("write error");
        written += buffer.len() as u64;
    }
    output.flush().expect("write error");
    assert_eq!(written, size, "the output is incomplete");
    println!("{outPath}: {} positions, win scale {scale}", written / RECORD_SIZE as u64);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let option = |key: &str| args.iter().position(|arg| arg == key).and_then(|index| args.get(index + 1).cloned());
    let need = |key: &str| option(key).unwrap_or_else(|| panic!("{key} is missing, see the top of labelcurve.rs"));
    if let Some(curvePath) = option("--apply") {
        apply(&curvePath, &need("--in"), &need("--out"));
    } else {
        let winScale: f64 = need("--win-scale").parse().expect("--win-scale centipawns");
        let share: f64 = option("--sample").map_or(0.1, |value| value.parse().expect("--sample share"));
        fit(&need("--fit"), &need("--check"), share, winScale, &need("--out"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDGAME: Curve = Curve { draw: 340.0, width: 78.0 };

    #[test]
    fn labelMeansTheCurvesWinChance() {
        for curve in [ENDGAME, Curve { draw: 120.0, width: 114.0 }, Curve { draw: 0.0, width: 300.0 }] {
            for score in (-1200..=1200).step_by(7) {
                let read = sigmoid(f64::from(curve.label(score, 174.0)) / 174.0);
                assert!((read - curve.winChance(f64::from(score))).abs() < 0.0008, "{curve:?} {score}: {read}");
            }
        }
    }

    #[test]
    fn labelIsSymmetricRisingAndInRange() {
        for curve in [ENDGAME, Curve { draw: 0.0, width: 50.0 }] {
            assert_eq!(curve.label(0, 174.0), 0);
            for score in 1..=i16::MAX {
                let label = curve.label(score, 174.0);
                assert_eq!(label, -curve.label(-score, 174.0));
                assert!(label >= curve.label(score - 1, 174.0) && label < 20000, "{score}: {label}");
            }
        }
    }

    #[test]
    fn widthEqualToTheScaleChangesNothing() {
        let same = Curve { draw: 0.0, width: 174.0 };
        assert!((-19999..20000).all(|score| same.label(score, 174.0) == score));
    }

    #[test]
    fn onlyScoresWithSixOrMorePiecesChange() {
        let table = LabelTable::new(&[ENDGAME; MAX_PIECES + 1 - FIRST_PIECES], 174.0);
        for pieces in 2..=32u32 {
            let mut record: Vec<u8> = (0..32).collect();
            record[..8].copy_from_slice(&(u64::MAX >> (64 - pieces)).to_le_bytes());
            record[SCORE..SCORE + 2].copy_from_slice(&(-200i16).to_le_bytes());
            let mut expected = record.clone();
            if pieces >= 6 {
                expected[SCORE..SCORE + 2].copy_from_slice(&ENDGAME.label(-200, 174.0).to_le_bytes());
            }
            table.relabel(&mut record);
            assert_eq!(record, expected, "{pieces} pieces");
        }
    }

    #[test]
    fn fitFindsTheCurveBehindTheResults() {
        let mut histogram = Histogram::new();
        for score in 0..=LIMIT {
            let chance = ENDGAME.winChance(score as f64);
            histogram.bins[7 * (LIMIT + 1) + score] = [1000.0, 1000.0 * chance, 1000.0 * chance];
        }
        let found = fitCurve(&histogram, 7, 600.0);
        assert!((found.draw - 340.0).abs() < 2.0 && (found.width - 78.0).abs() < 2.0, "{found:?}");
    }

    #[test]
    fn curveFileIsReadBackUnchanged() {
        let text: String = (6..=32).map(|pieces| format!("{pieces} {} 78.5\n", 10 * pieces)).collect();
        let (scale, curves) = parseCurves(&format!("# comment\nscale 135\n{text}"));
        assert_eq!(scale, 135.0);
        assert_eq!(curves[0], Curve { draw: 60.0, width: 78.5 });
        assert_eq!(curves[26], Curve { draw: 320.0, width: 78.5 });
    }
}
