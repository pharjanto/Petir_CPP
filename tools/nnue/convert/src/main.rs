// Converts Petir datagen records (32 bytes, White-relative) to bullet's ChessBoard
// format (32 bytes, side-to-move relative), checks every record, keeps a fixed set
// of whole files apart as the check set, and shuffles the training positions.
//
//   petir-convert --data C:\nnue\data --out C:\nnue\train [--check-files 5] [--bucket-gb 4] [--seed N]
//
// Output in --out: train.data (shuffled), check.data (shuffled), holdout.txt (the
// check-set file names; reused on every later run so check losses stay comparable),
// report.txt. The shuffle scatters records into random bucket files first and then
// shuffles each bucket in memory, so the data does not have to fit in RAM.

#![allow(non_snake_case)] // camelCase names, as in the engine

use bulletformat::ChessBoard;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

const RECORD_SIZE: usize = 32;
const CROSS_CHECK_EVERY: u64 = 1009;

struct Settings {
    data: PathBuf,
    out: PathBuf,
    checkFiles: usize,
    bucketBytes: u64,
    seed: u64,
}

fn parseSettings() -> Result<Settings, String> {
    let mut settings = Settings {
        data: PathBuf::new(),
        out: PathBuf::new(),
        checkFiles: 5,
        bucketBytes: 4 << 30,
        seed: 0x5eed_9e71,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        let key = args[index].as_str();
        let value = args.get(index + 1).ok_or(format!("{key} needs a value"))?;
        match key {
            "--data" => settings.data = value.into(),
            "--out" => settings.out = value.into(),
            "--check-files" => settings.checkFiles = value.parse().map_err(|_| "bad --check-files")?,
            "--bucket-gb" => {
                let gb: f64 = value.parse().map_err(|_| "bad --bucket-gb")?;
                settings.bucketBytes = (gb * (1u64 << 30) as f64) as u64;
            }
            "--seed" => settings.seed = value.parse().map_err(|_| "bad --seed")?,
            _ => return Err(format!("unknown option {key}")),
        }
        index += 2;
    }
    if settings.data.as_os_str().is_empty() || settings.out.as_os_str().is_empty() {
        return Err("usage: petir-convert --data DIR --out DIR [--check-files N] [--bucket-gb G] [--seed N]".into());
    }
    Ok(settings)
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, limit: u64) -> u64 {
        ((self.next() as u128 * limit as u128) >> 64) as u64
    }
    fn shuffle(&mut self, records: &mut [[u8; RECORD_SIZE]]) {
        for index in (1..records.len()).rev() {
            let other = self.below(index as u64 + 1) as usize;
            records.swap(index, other);
        }
    }
}

// One Petir record, decoded. Bitboards in bullet's order: White, Black, P, N, B, R, Q, K.
struct Position {
    boards: [u64; 8],
    whiteScore: i16,
    result: u8, // 0 Black won, 1 draw, 2 White won
    sideToMove: u8,
}

const REJECT_REASONS: [&str; 7] = [
    "piece count",
    "bad piece code",
    "king count",
    "pawn on rank 1 or 8",
    "bad result",
    "bad side to move",
    "mate-range score",
];

fn decode(bytes: &[u8; RECORD_SIZE]) -> Result<Position, usize> {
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

fn toBullet(position: &Position) -> ChessBoard {
    ChessBoard::from_raw(
        position.boards,
        position.sideToMove as usize,
        position.whiteScore,
        position.result as f32 / 2.0,
    )
    .expect("decode() already checked every square")
}

fn encode(board: &ChessBoard) -> [u8; RECORD_SIZE] {
    let mut bytes = [0u8; RECORD_SIZE];
    bytes[0..8].copy_from_slice(&board.occ.to_le_bytes());
    bytes[8..24].copy_from_slice(&board.pcs);
    bytes[24..26].copy_from_slice(&board.score.to_le_bytes());
    bytes[26] = board.result;
    bytes[27] = board.ksq;
    bytes[28] = board.opp_ksq;
    bytes[29..32].copy_from_slice(&board.extra);
    bytes
}

// FEN text for bullet's own parser, used to cross-check toBullet().
fn crossCheckLine(position: &Position) -> String {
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
    let side = if position.sideToMove == 0 { "w" } else { "b" };
    let result = ["0.0", "0.5", "1.0"][position.result as usize];
    format!("{fen} {side} - - 0 1 | {} | {result}", position.whiteScore)
}

#[derive(Default)]
struct Stats {
    records: u64,
    rejected: [u64; 7],
    trailingBytes: u64,
    crossChecked: u64,
    crossMismatches: u64,
    firstMismatch: Option<String>,
    results: [u64; 3],
    scoreSumByResult: [i64; 3],
    blackToMove: u64,
    scoreBands: [u64; 5], // |score| < 50, < 150, < 400, < 1000, >= 1000
    pieceCounts: [u64; 32], // index = pieces on board - 1
}

impl Stats {
    fn add(&mut self, position: &Position, board: &ChessBoard) {
        self.records += 1;
        self.results[position.result as usize] += 1;
        self.scoreSumByResult[position.result as usize] += position.whiteScore as i64;
        self.blackToMove += position.sideToMove as u64;
        let magnitude = position.whiteScore.unsigned_abs();
        let band = [50, 150, 400, 1000].iter().position(|&limit| magnitude < limit).unwrap_or(4);
        self.scoreBands[band] += 1;
        self.pieceCounts[board.occ.count_ones() as usize - 1] += 1;
        if self.records % CROSS_CHECK_EVERY == 0 {
            let line = crossCheckLine(position);
            self.crossChecked += 1;
            if ChessBoard::from_str(&line).ok().as_ref() != Some(board) {
                self.crossMismatches += 1;
                self.firstMismatch.get_or_insert(line);
            }
        }
    }

    fn summary(&self, title: &str) -> String {
        let mut text = format!("{title}\n");
        let percent = |count: u64| 100.0 * count as f64 / self.records.max(1) as f64;
        text += &format!("  positions: {}\n", self.records);
        let rejected: u64 = self.rejected.iter().sum();
        text += &format!("  rejected: {rejected}");
        for (count, reason) in self.rejected.iter().zip(REJECT_REASONS) {
            if *count > 0 {
                text += &format!(" ({reason}: {count})");
            }
        }
        text += &format!("; trailing partial bytes: {}\n", self.trailingBytes);
        text += &format!(
            "  cross-check with bullet's FEN parser: {} checked, {} mismatches\n",
            self.crossChecked, self.crossMismatches
        );
        if let Some(line) = &self.firstMismatch {
            text += &format!("  first mismatch: {line}\n");
        }
        text += &format!(
            "  results (White's view): win {:.1}%, draw {:.1}%, loss {:.1}%; Black to move {:.1}%\n",
            percent(self.results[2]),
            percent(self.results[1]),
            percent(self.results[0]),
            percent(self.blackToMove)
        );
        let mean = |result: usize| self.scoreSumByResult[result] as f64 / self.results[result].max(1) as f64;
        text += &format!(
            "  mean White score by result: White won {:+.0}, draw {:+.0}, Black won {:+.0}\n",
            mean(2),
            mean(1),
            mean(0)
        );
        text += &format!(
            "  |score|: <50 {:.1}%, 50-149 {:.1}%, 150-399 {:.1}%, 400-999 {:.1}%, 1000+ {:.1}%\n",
            percent(self.scoreBands[0]),
            percent(self.scoreBands[1]),
            percent(self.scoreBands[2]),
            percent(self.scoreBands[3]),
            percent(self.scoreBands[4])
        );
        let band = |low: usize, high: usize| percent(self.pieceCounts[low - 1..high].iter().sum());
        text += &format!(
            "  pieces on board: 2-10 {:.1}%, 11-20 {:.1}%, 21-26 {:.1}%, 27-32 {:.1}%\n",
            band(2, 10),
            band(11, 20),
            band(21, 26),
            band(27, 32)
        );
        text
    }
}

// Reads one data file and calls `sink` with every valid converted record.
fn convertFile(path: &Path, stats: &mut Stats, mut sink: impl FnMut([u8; RECORD_SIZE]) -> std::io::Result<()>) -> std::io::Result<()> {
    let bytes = fs::read(path)?;
    let (records, trailing) = bytes.as_chunks::<RECORD_SIZE>();
    stats.trailingBytes += trailing.len() as u64;
    for record in records {
        match decode(record) {
            Ok(position) => {
                let board = toBullet(&position);
                stats.add(&position, &board);
                sink(encode(&board))?;
            }
            Err(reason) => stats.rejected[reason] += 1,
        }
    }
    Ok(())
}

fn readRecords(path: &Path) -> std::io::Result<Vec<[u8; RECORD_SIZE]>> {
    let bytes = fs::read(path)?;
    let (records, _) = bytes.as_chunks::<RECORD_SIZE>();
    Ok(records.to_vec())
}

fn writeRecords(writer: &mut impl Write, records: &[[u8; RECORD_SIZE]]) -> std::io::Result<()> {
    for record in records {
        writer.write_all(record)?;
    }
    Ok(())
}

fn run(settings: &Settings) -> Result<String, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut random = Random(settings.seed);

    let mut dataFiles: Vec<(String, u64)> = Vec::new();
    for entry in fs::read_dir(&settings.data)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let length = entry.metadata()?.len();
        if (name.ends_with(".bin") || name.ends_with(".part")) && length >= RECORD_SIZE as u64 {
            dataFiles.push((name, length));
        }
    }
    dataFiles.sort();
    fs::create_dir_all(&settings.out)?;

    // The check set: whole finished files, picked once and then read back from holdout.txt.
    let holdoutPath = settings.out.join("holdout.txt");
    let holdout: BTreeSet<String> = if holdoutPath.exists() {
        let names: BTreeSet<String> =
            fs::read_to_string(&holdoutPath)?.lines().map(str::trim).filter(|line| !line.is_empty()).map(String::from).collect();
        for name in &names {
            if !dataFiles.iter().any(|(file, _)| file == name) {
                return Err(format!("check-set file {name} from holdout.txt is missing in {}", settings.data.display()).into());
            }
        }
        names
    } else {
        let mut finished: Vec<&String> = dataFiles.iter().map(|(name, _)| name).filter(|name| name.ends_with(".bin")).collect();
        let mut picked = BTreeSet::new();
        while picked.len() < settings.checkFiles.min(finished.len()) {
            let index = random.below(finished.len() as u64) as usize;
            picked.insert(finished.swap_remove(index).clone());
        }
        fs::write(&holdoutPath, picked.iter().map(|name| format!("{name}\n")).collect::<String>())?;
        picked
    };

    // Check set.
    let mut checkStats = Stats::default();
    let mut checkRecords = Vec::new();
    for name in &holdout {
        convertFile(&settings.data.join(name), &mut checkStats, |record| {
            checkRecords.push(record);
            Ok(())
        })?;
    }
    random.shuffle(&mut checkRecords);
    let mut checkWriter = BufWriter::with_capacity(1 << 24, File::create(settings.out.join("check.data"))?);
    writeRecords(&mut checkWriter, &checkRecords)?;
    checkWriter.flush()?;
    drop(checkRecords);
    println!("check set: {} positions from {} files", checkStats.records, holdout.len());

    // Training set, pass 1: convert and scatter into random buckets.
    let trainFiles: Vec<&(String, u64)> = dataFiles.iter().filter(|(name, _)| !holdout.contains(name)).collect();
    let trainBytes: u64 = trainFiles.iter().map(|(_, length)| length).sum();
    let bucketCount = trainBytes.div_ceil(settings.bucketBytes).max(1);
    let tempDir = settings.out.join("tmp");
    fs::create_dir_all(&tempDir)?;
    let bucketPaths: Vec<PathBuf> = (0..bucketCount).map(|index| tempDir.join(format!("bucket{index:03}.data"))).collect();
    let mut buckets = bucketPaths
        .iter()
        .map(|path| Ok(BufWriter::with_capacity(1 << 24, File::create(path)?)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut trainStats = Stats::default();
    for (fileIndex, (name, _)) in trainFiles.iter().enumerate() {
        convertFile(&settings.data.join(name), &mut trainStats, |record| {
            buckets[random.below(bucketCount) as usize].write_all(&record)
        })?;
        if (fileIndex + 1) % 50 == 0 || fileIndex + 1 == trainFiles.len() {
            println!("converted {}/{} files, {} positions, {:.0} s", fileIndex + 1, trainFiles.len(), trainStats.records, started.elapsed().as_secs_f64());
        }
    }
    for bucket in &mut buckets {
        bucket.flush()?;
    }
    drop(buckets);

    // Pass 2: shuffle each bucket in memory and append it to the output.
    let partialPath = settings.out.join("train.data.partial");
    let mut trainWriter = BufWriter::with_capacity(1 << 24, File::create(&partialPath)?);
    for (index, path) in bucketPaths.iter().enumerate() {
        let mut records = readRecords(path)?;
        random.shuffle(&mut records);
        writeRecords(&mut trainWriter, &records)?;
        drop(records);
        fs::remove_file(path)?;
        println!("shuffled bucket {}/{}, {:.0} s", index + 1, bucketCount, started.elapsed().as_secs_f64());
    }
    trainWriter.flush()?;
    drop(trainWriter);
    fs::rename(&partialPath, settings.out.join("train.data"))?;
    fs::remove_dir(&tempDir)?;

    let mut report = format!(
        "petir-convert: data {}, {} files ({} in the check set), seed {}, {} buckets, {:.0} s\n",
        settings.data.display(),
        dataFiles.len(),
        holdout.len(),
        settings.seed,
        bucketCount,
        started.elapsed().as_secs_f64()
    );
    report += &format!("check-set files: {}\n", holdout.iter().cloned().collect::<Vec<_>>().join(" "));
    report += &trainStats.summary("train.data");
    report += &checkStats.summary("check.data");
    fs::write(settings.out.join("report.txt"), &report)?;
    if trainStats.crossMismatches + checkStats.crossMismatches > 0 {
        return Err(format!("{report}\nconversion disagrees with bullet's FEN parser").into());
    }
    Ok(report)
}

fn main() {
    let result = parseSettings().map_err(Into::into).and_then(|settings| run(&settings));
    match result {
        Ok(report) => print!("{report}"),
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}
