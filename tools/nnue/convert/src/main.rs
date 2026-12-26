// Converts Petir datagen records (32 bytes, White-relative) to bullet's ChessBoard
// format (32 bytes, side-to-move relative), checks every record, keeps a fixed set
// of whole files apart as the check set, and shuffles the training positions.
//
//   petir-convert --data C:\nnue\data --out C:\nnue\train [--check-files 5] [--bucket-gb 4] [--seed N]
//                 [--max-positions N] [--max-clock C] [--unique-games] [--fix-bare-king]
//                 [--syzygy C:\chess\syzygy]
//
// --data can be given several times; the folders may hold files with the same names, and
// are only read. holdout.txt then lists full paths instead of file names.
// --unique-games: keep one copy of every game, over all folders and the check set.
// --fix-bare-king: count a drawn game as won when a side with mating material against a
// bare king had a score of 200 or more (datagen's own rule since the soft node limit).
// --syzygy DIR: positions the endgame tables in DIR cover (5 pieces or fewer) get their exact
// result and a score that agrees with it (see syzygy.rs). The earlier positions of the same
// game keep their scores and get the exact result of the first covered position, as if the
// game had been decided there.
//
// --max-positions N: train on exactly N positions, from whole data files in random order
// (the last one is cut), so that a smaller set still holds complete games: as many games
// as datagen needs for N positions. --max-clock C: leave out positions whose fifty-move
// clock is above C (datagen's own rule since the soft node limit is 79).
//
// Output in --out: train.data (shuffled), check.data (shuffled), holdout.txt (the
// check-set file names; reused on every later run so check losses stay comparable),
// report.txt. The shuffle scatters records into random bucket files first and then
// shuffles each bucket in memory, so the data does not have to fit in RAM.
//
// Stand-pat test (repo MEMORY.md Todo 55): two training sets from the probe files of
// one datagen folder (wNN_probe.dat, written with --probe), read once so both see the
// same games.
//
//   petir-convert --probe C:\nnue\data2 --out C:\nnue\standpat1 [--check-every 50] [--bucket-gb 4] [--seed N]
//
// A/train.data: the normal positions (kind 0). B/train.data: the capture-best positions
// (kind 1, scored by the best quiet move, flagged for WDL 0) plus a random share of
// the normal ones, so that B has as many positions as A. Every game whose hash of
// (worker, game) falls in 1 of --check-every is kept out of both, in Petir's own
// record format and game order: check-normal.raw and check-capture.raw, with list
// files for netcheck --raw DIR --files LIST. The last game of each probe file is
// skipped, since datagen may still be writing it.

#![allow(non_snake_case)] // camelCase names, as in the engine

use bulletformat::ChessBoard;
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

mod record;
mod syzygy;

use record::{
    decode, fenBoard, matesBareKing, toBullet, Position, CAPTURE_BEST_FLAG, FULL_MOVE_NUMBER, HALFMOVE_CLOCK, PROBE_GAME, PROBE_KIND, PROBE_SIZE, RECORD_SIZE,
    REJECT_REASONS, RESULT, SIDE_TO_MOVE,
};
use syzygy::{exactScore, Tables};

const CROSS_CHECK_EVERY: u64 = 1009;

struct Settings {
    data: Vec<PathBuf>,
    probe: PathBuf,
    out: PathBuf,
    checkFiles: usize,
    checkEvery: u64,
    bucketBytes: u64,
    seed: u64,
    maxPositions: u64,
    maxClock: u8,
    uniqueGames: bool,
    fixBareKing: bool,
    tables: Option<Tables>,
}

fn parseSettings() -> Result<Settings, String> {
    let mut settings = Settings {
        data: Vec::new(),
        probe: PathBuf::new(),
        out: PathBuf::new(),
        checkFiles: 5,
        checkEvery: 50,
        bucketBytes: 4 << 30,
        seed: 0x5eed_9e71,
        maxPositions: u64::MAX,
        maxClock: u8::MAX,
        uniqueGames: false,
        fixBareKing: false,
        tables: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        let key = args[index].as_str();
        if key == "--unique-games" || key == "--fix-bare-king" {
            *(if key == "--unique-games" { &mut settings.uniqueGames } else { &mut settings.fixBareKing }) = true;
            index += 1;
            continue;
        }
        let value = args.get(index + 1).ok_or(format!("{key} needs a value"))?;
        match key {
            "--data" => settings.data.push(value.into()),
            "--probe" => settings.probe = value.into(),
            "--out" => settings.out = value.into(),
            "--check-files" => settings.checkFiles = value.parse().map_err(|_| "bad --check-files")?,
            "--check-every" => {
                settings.checkEvery = value.parse().map_err(|_| "bad --check-every")?;
                if settings.checkEvery == 0 {
                    return Err("--check-every must be at least 1".into());
                }
            }
            "--bucket-gb" => {
                let gb: f64 = value.parse().map_err(|_| "bad --bucket-gb")?;
                settings.bucketBytes = (gb * (1u64 << 30) as f64) as u64;
            }
            "--seed" => settings.seed = value.parse().map_err(|_| "bad --seed")?,
            "--max-positions" => settings.maxPositions = value.parse().map_err(|_| "bad --max-positions")?,
            "--syzygy" => settings.tables = Some(Tables::open(Path::new(value))?),
            "--max-clock" => settings.maxClock = value.parse().map_err(|_| "bad --max-clock")?,
            _ => return Err(format!("unknown option {key}")),
        }
        index += 2;
    }
    if settings.data.is_empty() == settings.probe.as_os_str().is_empty() || settings.out.as_os_str().is_empty() {
        return Err("usage: petir-convert --data DIR [--data DIR2 ...] --out DIR [--check-files N] [--bucket-gb G] [--seed N] [--max-positions N] [--max-clock C] [--unique-games] [--fix-bare-king] [--syzygy DIR]\n   or: petir-convert --probe DIR --out DIR [--check-every N] [--bucket-gb G] [--seed N]".into());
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
    let fen = fenBoard(position);
    let side = if position.sideToMove == 0 { "w" } else { "b" };
    let result = ["0.0", "0.5", "1.0"][position.result as usize];
    format!("{fen} {side} - - 0 1 | {} | {result}", position.whiteScore)
}

// What the endgame tables changed. The results before are those after --fix-bare-king.
#[derive(Default)]
struct TableStats {
    positions: [u64; 3],       // covered by the tables, by exact result
    wrongResults: [u64; 3],    // of those, how many had another result
    scoreSum: [i64; 3],        // of the old scores, from the winner's side (draws: magnitude)
    games: u64,                // games that reach a covered position
    changedGames: u64,         // of those, the first covered position has another result
    earlierPositions: u64,     // positions before it that got its result instead of theirs
}

#[derive(Default)]
struct Stats {
    records: u64,
    rejected: [u64; 7],
    trailingBytes: u64,
    highClock: u64,
    games: u64,
    copiedGames: u64,
    copiedPositions: u64,
    correctedGames: u64,
    correctedPositions: u64,
    tables: TableStats,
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
    // The counters shown per data folder.
    fn counters(&self) -> [u64; 6] {
        [self.games, self.records, self.copiedGames, self.copiedPositions, self.correctedGames, self.highClock]
    }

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
        text += &format!("; trailing partial bytes: {}; left out for their fifty-move clock: {}\n", self.trailingBytes, self.highClock);
        if self.games > 0 {
            text += &format!(
                "  games read: {}; copies left out: {} games, {} positions; drawn games corrected to wins against a bare king: {} ({} positions)\n",
                self.games, self.copiedGames, self.copiedPositions, self.correctedGames, self.correctedPositions
            );
        }
        let tables = &self.tables;
        if tables.games > 0 {
            let covered: u64 = tables.positions.iter().sum();
            text += &format!(
                "  endgame tables: {} positions covered ({:.2}%), {} with a wrong result; {} games reach them, {} with another result there, which {} earlier positions took over\n",
                covered,
                percent(covered),
                tables.wrongResults.iter().sum::<u64>(),
                tables.games,
                tables.changedGames,
                tables.earlierPositions
            );
            for (result, name) in [(2, "White wins"), (1, "draw"), (0, "Black wins")] {
                let count = tables.positions[result].max(1) as f64;
                text += &format!(
                    "    {name}: {} positions, {:.2}% had a wrong result, mean old score {:+.0}{}\n",
                    tables.positions[result],
                    100.0 * tables.wrongResults[result] as f64 / count,
                    tables.scoreSum[result] as f64 / count,
                    if result == 1 { " (size only)" } else { " for the winner" }
                );
            }
        }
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

// One data file: its folder, its size when the run started, and its name in holdout.txt.
struct DataFile {
    folder: usize,
    path: PathBuf,
    length: u64,
    label: String,
}

// holdout.txt and the command line may spell the same path with either slash.
fn pathLabel(text: &str) -> String {
    if cfg!(windows) { text.replace('/', "\\") } else { text.to_string() }
}

// Lists the data files of every folder, folder by folder and sorted by name.
fn listDataFiles(folders: &[PathBuf]) -> std::io::Result<Vec<DataFile>> {
    let mut dataFiles = Vec::new();
    for (folder, directory) in folders.iter().enumerate() {
        let mut found = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let length = entry.metadata()?.len();
            if (name.ends_with(".bin") || name.ends_with(".part")) && length >= RECORD_SIZE as u64 {
                let path = directory.join(&name);
                let label = if folders.len() == 1 { name } else { pathLabel(&path.to_string_lossy()) };
                found.push(DataFile { folder, path, length, label });
            }
        }
        found.sort_by(|a, b| a.label.cmp(&b.label));
        dataFiles.append(&mut found);
    }
    Ok(dataFiles)
}

// Reads the part of a data file that was there when the run started. Datagen may be
// appending to a .part file, and renames it to .bin when it is full.
fn readDataFile(file: &DataFile) -> std::io::Result<Vec<u8>> {
    let opened = File::open(&file.path).or_else(|error| {
        let isPart = file.path.extension().is_some_and(|extension| extension == "part");
        if isPart && error.kind() == std::io::ErrorKind::NotFound { File::open(file.path.with_extension("bin")) } else { Err(error) }
    });
    let named = |error: std::io::Error| std::io::Error::new(error.kind(), format!("{}: {error}", file.path.display()));
    let mut bytes = Vec::with_capacity(file.length as usize);
    opened.map_err(named)?.take(file.length).read_to_end(&mut bytes).map_err(named)?;
    if (bytes.len() as u64) < file.length {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("{} is shorter than its listed size", file.path.display())));
    }
    Ok(bytes)
}

// Index after the last record of the game that starts at `start`: datagen writes whole
// games; within one the ply number only goes up and the result stays the same.
fn gameEnd(records: &[[u8; RECORD_SIZE]], start: usize) -> usize {
    let ply = |record: &[u8; RECORD_SIZE]| 2 * i32::from(record[FULL_MOVE_NUMBER]) + i32::from(record[SIDE_TO_MOVE]);
    let mut end = start + 1;
    while end < records.len() && ply(&records[end]) > ply(&records[end - 1]) && records[end][RESULT] == records[start][RESULT] {
        end += 1;
    }
    end
}

// Fingerprint of a game's positions in order: board, side to move, castling rights and en
// passant file, without scores, result and move counters.
fn gameHash(game: &[[u8; RECORD_SIZE]]) -> u64 {
    let mut hash = game.len() as u64;
    for record in game {
        let (words, _) = record.as_chunks::<8>();
        for (index, word) in words.iter().enumerate() {
            let word = u64::from_le_bytes(*word) & if index == 3 { 0x0000_ffff_ff00_0000 } else { u64::MAX };
            hash = Random(hash ^ word).next();
        }
    }
    hash
}

// The result datagen's bare-king rule gives a drawn game, if it applies at any of the
// saved positions.
fn bareKingResult(game: &[[u8; RECORD_SIZE]]) -> Option<u8> {
    const WIN_SCORE: i16 = 200;
    if game[0][RESULT] != 1 {
        return None;
    }
    game.iter().find_map(|record| {
        let occupancy = u64::from_le_bytes(record[0..8].try_into().unwrap());
        if occupancy.count_ones() > 17 {
            return None; // no side can have a bare king yet
        }
        let position = decode(record).ok()?;
        match matesBareKing(&position)? {
            0 if position.whiteScore >= WIN_SCORE => Some(2),
            1 if position.whiteScore <= -WIN_SCORE => Some(0),
            _ => None,
        }
    })
}

// The exact result of each position of a game the endgame tables cover; empty when the game
// never gets that far, so most games cost one look at their last position. Pieces only
// leave the board, so the covered positions are at the end.
fn exactResults(game: &[[u8; RECORD_SIZE]], settings: &Settings) -> std::io::Result<Vec<Option<u8>>> {
    let Some(tables) = &settings.tables else {
        return Ok(Vec::new());
    };
    let few = |record: &[u8; RECORD_SIZE]| u64::from_le_bytes(record[0..8].try_into().unwrap()).count_ones() <= tables.maxPieces();
    if !few(&game[game.len() - 1]) {
        return Ok(Vec::new());
    }
    game.iter()
        .map(|record| match decode(record) {
            Ok(position) if few(record) => tables.result(record, &position).map_err(std::io::Error::other),
            _ => Ok(None),
        })
        .collect()
}

// Reads one data file and calls `sink` with every valid converted record, until `stats`
// holds maxPositions of them. seenGames holds the fingerprints of all games read so far.
fn convertFile(file: &DataFile, settings: &Settings, maxPositions: u64, seenGames: &mut HashSet<u64>, stats: &mut Stats, mut sink: impl FnMut([u8; RECORD_SIZE]) -> std::io::Result<()>) -> std::io::Result<()> {
    let bytes = readDataFile(file)?;
    let (records, trailing) = bytes.as_chunks::<RECORD_SIZE>();
    stats.trailingBytes += trailing.len() as u64;
    let mut end = 0;
    while end < records.len() && stats.records < maxPositions {
        let start = end;
        end = gameEnd(records, start);
        let game = &records[start..end];
        stats.games += 1;
        if settings.uniqueGames && !seenGames.insert(gameHash(game)) {
            stats.copiedGames += 1;
            stats.copiedPositions += game.len() as u64;
            continue;
        }
        let corrected = if settings.fixBareKing { bareKingResult(game) } else { None };
        stats.correctedGames += u64::from(corrected.is_some());
        let exact = exactResults(game, settings)?;
        let decided = exact.iter().find_map(|&result| result);
        if let Some(result) = decided {
            stats.tables.games += 1;
            stats.tables.changedGames += u64::from(result != corrected.unwrap_or(game[0][RESULT]));
        }
        for (index, record) in game.iter().enumerate() {
            if stats.records == maxPositions {
                break;
            }
            if record[HALFMOVE_CLOCK] > settings.maxClock {
                stats.highClock += 1;
                continue;
            }
            match decode(record) {
                Ok(mut position) => {
                    if let Some(result) = corrected {
                        position.result = result;
                        stats.correctedPositions += 1;
                    }
                    if let Some(result) = exact.get(index).copied().flatten() {
                        let tables = &mut stats.tables;
                        tables.positions[result as usize] += 1;
                        tables.wrongResults[result as usize] += u64::from(position.result != result);
                        let score = i64::from(position.whiteScore);
                        tables.scoreSum[result as usize] += [-score, score.abs(), score][result as usize];
                        position.whiteScore = exactScore(result, position.whiteScore);
                        position.result = result;
                    } else if let Some(result) = decided {
                        stats.tables.earlierPositions += u64::from(position.result != result);
                        position.result = result;
                    }
                    let board = toBullet(&position);
                    stats.add(&position, &board);
                    sink(encode(&board))?;
                }
                Err(reason) => stats.rejected[reason] += 1,
            }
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

// Pass 2 of the shuffle: shuffles each bucket file in memory, appends it to `output`
// (written as output.partial and renamed when complete) and deletes the bucket.
fn shuffleBuckets(bucketPaths: &[PathBuf], output: &Path, random: &mut Random, started: &Instant) -> std::io::Result<()> {
    let mut partialName = output.as_os_str().to_owned();
    partialName.push(".partial");
    let partialPath = PathBuf::from(partialName);
    let mut writer = BufWriter::with_capacity(1 << 24, File::create(&partialPath)?);
    for (index, path) in bucketPaths.iter().enumerate() {
        let mut records = readRecords(path)?;
        random.shuffle(&mut records);
        writeRecords(&mut writer, &records)?;
        drop(records);
        fs::remove_file(path)?;
        println!("{}: shuffled bucket {}/{}, {:.0} s", output.display(), index + 1, bucketPaths.len(), started.elapsed().as_secs_f64());
    }
    writer.flush()?;
    drop(writer);
    fs::rename(&partialPath, output)
}

fn createBuckets(paths: &[PathBuf]) -> std::io::Result<Vec<BufWriter<File>>> {
    paths.iter().map(|path| Ok(BufWriter::with_capacity(1 << 24, File::create(path)?))).collect()
}

struct ProbeFile {
    name: String,
    worker: u64,
    length: u64, // bytes to read: the whole records present when the run started
}

// Reads the first `length` bytes of a probe file; datagen may still be appending to it.
fn readProbeFile(path: &Path, length: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(length as usize);
    File::open(path)?.take(length).read_to_end(&mut bytes)?;
    if (bytes.len() as u64) < length {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("{} shrank", path.display())));
    }
    Ok(bytes)
}

fn probeGame(probe: &[u8; PROBE_SIZE]) -> u32 {
    u32::from_le_bytes(probe[PROBE_GAME..PROBE_GAME + 4].try_into().unwrap())
}

fn probeRecord(probe: &[u8; PROBE_SIZE]) -> &[u8; RECORD_SIZE] {
    probe[..RECORD_SIZE].try_into().unwrap()
}

// A probe file's records without its last game, which datagen may still be writing.
// Game numbers never go down within a file, so that game's records are at the end.
fn wholeGames(bytes: &[u8]) -> &[[u8; PROBE_SIZE]] {
    let (records, _) = bytes.as_chunks::<PROBE_SIZE>();
    let Some(last) = records.last() else {
        return records;
    };
    let lastGame = probeGame(last);
    let end = records.iter().rposition(|probe| probeGame(probe) != lastGame).map_or(0, |index| index + 1);
    &records[..end]
}

// Whether a game belongs to the check set: a hash of (worker, game), so every run with
// the same seed and --check-every keeps the same games apart.
fn isCheckGame(seed: u64, every: u64, worker: u64, game: u32) -> bool {
    Random(seed ^ (worker << 32 | u64::from(game))).next() % every == 0
}

fn runProbe(settings: &Settings) -> Result<String, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut random = Random(settings.seed);

    let mut files: Vec<ProbeFile> = Vec::new();
    for entry in fs::read_dir(&settings.probe)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(worker) = name.strip_prefix('w').and_then(|rest| rest.strip_suffix("_probe.dat")).and_then(|digits| digits.parse().ok()) else {
            continue;
        };
        let length = entry.metadata()?.len() / PROBE_SIZE as u64 * PROBE_SIZE as u64;
        files.push(ProbeFile { name, worker, length });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    if files.is_empty() {
        return Err(format!("no wNN_probe.dat files in {}", settings.probe.display()).into());
    }
    let readBytes: u64 = files.iter().map(|file| file.length).sum();

    // Pass 1: count the training positions, so that B can drop the right share of the
    // normal ones.
    let (mut normalCount, mut captureCount) = (0u64, 0u64);
    let mut games = [0u64; 2]; // training, check
    for file in &files {
        let bytes = readProbeFile(&settings.probe.join(&file.name), file.length)?;
        let mut previousGame = None;
        for probe in wholeGames(&bytes) {
            let game = probeGame(probe);
            let check = isCheckGame(settings.seed, settings.checkEvery, file.worker, game);
            if previousGame != Some(game) {
                games[usize::from(check)] += 1;
                previousGame = Some(game);
            }
            if check || decode(probeRecord(probe)).is_err() {
                continue;
            }
            match probe[PROBE_KIND] {
                0 => normalCount += 1,
                1 => captureCount += 1,
                _ => {}
            }
        }
    }
    if captureCount >= normalCount {
        return Err(format!("{captureCount} capture-best positions, but only {normalCount} normal ones").into());
    }
    // B keeps exactly normalCount - captureCount normal positions, picked at random
    // (selection sampling: keep the next one with chance still to keep / still to see).
    let (mut keepLeft, mut normalLeft) = (normalCount - captureCount, normalCount);
    println!(
        "{} probe files, {} training games, {} check games; training positions: normal {normalCount}, capture-best {captureCount}; {:.0} s",
        files.len(),
        games[0],
        games[1],
        started.elapsed().as_secs_f64()
    );

    // Pass 2: convert, split, and scatter into random buckets.
    fs::create_dir_all(settings.out.join("A"))?;
    fs::create_dir_all(settings.out.join("B"))?;
    let tempDir = settings.out.join("tmp");
    fs::create_dir_all(&tempDir)?;
    let bucketCount = (normalCount * RECORD_SIZE as u64).div_ceil(settings.bucketBytes).max(1);
    let bucketPaths = |set: &str| -> Vec<PathBuf> { (0..bucketCount).map(|index| tempDir.join(format!("{set}-bucket{index:03}.data"))).collect() };
    let (bucketPathsA, bucketPathsB) = (bucketPaths("A"), bucketPaths("B"));
    let (mut bucketsA, mut bucketsB) = (createBuckets(&bucketPathsA)?, createBuckets(&bucketPathsB)?);
    let mut checkNormal = BufWriter::with_capacity(1 << 24, File::create(settings.out.join("check-normal.raw"))?);
    let mut checkCapture = BufWriter::with_capacity(1 << 24, File::create(settings.out.join("check-capture.raw"))?);
    let (mut statsA, mut statsNormalB, mut statsCaptureB) = (Stats::default(), Stats::default(), Stats::default());
    let (mut statsCheckNormal, mut statsCheckCapture) = (Stats::default(), Stats::default());
    let mut badKind = 0u64;
    for (fileIndex, file) in files.iter().enumerate() {
        let bytes = readProbeFile(&settings.probe.join(&file.name), file.length)?;
        for probe in wholeGames(&bytes) {
            let kind = probe[PROBE_KIND];
            if kind > 1 {
                badKind += 1;
                continue;
            }
            let check = isCheckGame(settings.seed, settings.checkEvery, file.worker, probeGame(probe));
            let stats = match (check, kind) {
                (false, 0) => &mut statsA,
                (false, _) => &mut statsCaptureB,
                (true, 0) => &mut statsCheckNormal,
                (true, _) => &mut statsCheckCapture,
            };
            let position = match decode(probeRecord(probe)) {
                Ok(position) => position,
                Err(reason) => {
                    stats.rejected[reason] += 1;
                    continue;
                }
            };
            let mut board = toBullet(&position);
            stats.add(&position, &board);
            if check {
                (if kind == 0 { &mut checkNormal } else { &mut checkCapture }).write_all(probeRecord(probe))?;
            } else if kind == 0 {
                bucketsA[random.below(bucketCount) as usize].write_all(&encode(&board))?;
                if normalLeft == 0 {
                    return Err("more normal positions than pass 1 counted".into());
                }
                if random.below(normalLeft) < keepLeft {
                    keepLeft -= 1;
                    statsNormalB.add(&position, &board);
                    bucketsB[random.below(bucketCount) as usize].write_all(&encode(&board))?;
                }
                normalLeft -= 1;
            } else {
                board.extra[0] |= CAPTURE_BEST_FLAG;
                bucketsB[random.below(bucketCount) as usize].write_all(&encode(&board))?;
            }
        }
        println!("converted {}/{} probe files, {:.0} s", fileIndex + 1, files.len(), started.elapsed().as_secs_f64());
    }
    if normalLeft != 0 || statsA.records != normalCount || statsCaptureB.records != captureCount {
        return Err("the probe files changed between the two passes".into());
    }
    for writer in bucketsA.iter_mut().chain(bucketsB.iter_mut()).chain([&mut checkNormal, &mut checkCapture]) {
        writer.flush()?;
    }
    drop((bucketsA, bucketsB, checkNormal, checkCapture));
    fs::write(settings.out.join("check-normal.txt"), "check-normal.raw\n")?;
    fs::write(settings.out.join("check-capture.txt"), "check-capture.raw\n")?;

    // Pass 3: shuffle.
    shuffleBuckets(&bucketPathsA, &settings.out.join("A").join("train.data"), &mut random, &started)?;
    shuffleBuckets(&bucketPathsB, &settings.out.join("B").join("train.data"), &mut random, &started)?;
    fs::remove_dir(&tempDir)?;

    let mut report = format!(
        "petir-convert --probe: {} probe files in {} ({} bytes read), seed {}, check games 1 in {}, {} buckets per set, {:.0} s\n",
        files.len(),
        settings.probe.display(),
        readBytes,
        settings.seed,
        settings.checkEvery,
        bucketCount,
        started.elapsed().as_secs_f64()
    );
    report += &format!("games: {} training, {} check (the last game of each file skipped); records with a bad kind: {badKind}\n", games[0], games[1]);
    report += &format!(
        "A/train.data: {} positions; B/train.data: {} positions ({} normal + {} capture-best, flagged for WDL 0)\n",
        statsA.records,
        statsNormalB.records + statsCaptureB.records,
        statsNormalB.records,
        statsCaptureB.records
    );
    report += &statsA.summary("A/train.data (normal positions)");
    report += &statsNormalB.summary("B/train.data, normal part");
    report += &statsCaptureB.summary("B/train.data, capture-best part (score = best quiet move)");
    report += &statsCheckNormal.summary("check-normal.raw");
    report += &statsCheckCapture.summary("check-capture.raw");
    fs::write(settings.out.join("report.txt"), &report)?;
    let mismatches: u64 = [&statsA, &statsNormalB, &statsCaptureB, &statsCheckNormal, &statsCheckCapture].iter().map(|stats| stats.crossMismatches).sum();
    if mismatches > 0 {
        return Err(format!("{report}\nconversion disagrees with bullet's FEN parser").into());
    }
    Ok(report)
}

fn run(settings: &Settings) -> Result<String, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut random = Random(settings.seed);

    let dataFiles = listDataFiles(&settings.data)?;
    for (folder, directory) in settings.data.iter().enumerate() {
        if !dataFiles.iter().any(|file| file.folder == folder) {
            return Err(format!("no data files in {}", directory.display()).into());
        }
    }
    fs::create_dir_all(&settings.out)?;

    // The check set: whole finished files, picked once and then read back from holdout.txt.
    let holdoutPath = settings.out.join("holdout.txt");
    let holdout: BTreeSet<String> = if holdoutPath.exists() {
        let names: BTreeSet<String> =
            fs::read_to_string(&holdoutPath)?.lines().map(str::trim).filter(|line| !line.is_empty()).map(pathLabel).collect();
        for name in &names {
            if !dataFiles.iter().any(|file| file.label == *name) {
                return Err(format!("check-set file {name} from holdout.txt is missing in the data folders").into());
            }
        }
        names
    } else {
        let mut finished: Vec<&String> = dataFiles.iter().map(|file| &file.label).filter(|name| name.ends_with(".bin")).collect();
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
    let mut seenGames = HashSet::new();
    for file in dataFiles.iter().filter(|file| holdout.contains(&file.label)) {
        convertFile(file, settings, u64::MAX, &mut seenGames, &mut checkStats, |record| {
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
    let mut trainFiles: Vec<&DataFile> = dataFiles.iter().filter(|file| !holdout.contains(&file.label)).collect();
    if settings.maxPositions != u64::MAX {
        for index in (1..trainFiles.len()).rev() {
            trainFiles.swap(index, random.below(index as u64 + 1) as usize);
        }
    }
    let trainBytes: u64 = trainFiles.iter().map(|file| file.length).sum::<u64>().min(settings.maxPositions.saturating_mul(RECORD_SIZE as u64));
    let bucketCount = trainBytes.div_ceil(settings.bucketBytes).max(1);
    let tempDir = settings.out.join("tmp");
    fs::create_dir_all(&tempDir)?;
    let bucketPaths: Vec<PathBuf> = (0..bucketCount).map(|index| tempDir.join(format!("bucket{index:03}.data"))).collect();
    let mut buckets = bucketPaths
        .iter()
        .map(|path| Ok(BufWriter::with_capacity(1 << 24, File::create(path)?)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut trainStats = Stats::default();
    let mut usedFiles = 0;
    let mut folderCounters = vec![[0u64; 6]; settings.data.len()];
    for (fileIndex, file) in trainFiles.iter().enumerate() {
        if trainStats.records == settings.maxPositions {
            break;
        }
        let before = trainStats.counters();
        convertFile(file, settings, settings.maxPositions, &mut seenGames, &mut trainStats, |record| {
            buckets[random.below(bucketCount) as usize].write_all(&record)
        })?;
        for (index, count) in trainStats.counters().iter().enumerate() {
            folderCounters[file.folder][index] += count - before[index];
        }
        usedFiles += 1;
        if (fileIndex + 1) % 50 == 0 || fileIndex + 1 == trainFiles.len() {
            println!("converted {}/{} files, {} positions, {:.0} s", fileIndex + 1, trainFiles.len(), trainStats.records, started.elapsed().as_secs_f64());
        }
    }
    for bucket in &mut buckets {
        bucket.flush()?;
    }
    drop(buckets);
    if settings.maxPositions != u64::MAX && trainStats.records < settings.maxPositions {
        return Err(format!("only {} training positions, fewer than --max-positions {}", trainStats.records, settings.maxPositions).into());
    }

    // Pass 2: shuffle each bucket in memory and append it to the output.
    shuffleBuckets(&bucketPaths, &settings.out.join("train.data"), &mut random, &started)?;
    fs::remove_dir(&tempDir)?;

    let mut report = format!(
        "petir-convert: data {}, {} files ({} in the check set), seed {}, {} buckets, {:.0} s\n",
        settings.data.iter().map(|directory| directory.display().to_string()).collect::<Vec<_>>().join(" + "),
        dataFiles.len(),
        holdout.len(),
        settings.seed,
        bucketCount,
        started.elapsed().as_secs_f64()
    );
    if let Some(tables) = &settings.tables {
        report += &format!("endgame tables: up to {} pieces\n", tables.maxPieces());
    }
    report += &format!("training files used: {usedFiles} of {}\n", trainFiles.len());
    report += &format!("check-set files: {}\n", holdout.iter().cloned().collect::<Vec<_>>().join(" "));
    for (directory, [games, positions, copies, copiedPositions, corrected, highClock]) in settings.data.iter().zip(&folderCounters) {
        report += &format!(
            "  {}: {games} games read, {positions} positions used; left out {copies} copied games ({copiedPositions} positions) and {highClock} for their clock; {corrected} draws corrected\n",
            directory.display()
        );
    }
    report += &trainStats.summary("train.data");
    report += &checkStats.summary("check.data");
    fs::write(settings.out.join("report.txt"), &report)?;
    if trainStats.crossMismatches + checkStats.crossMismatches > 0 {
        return Err(format!("{report}\nconversion disagrees with bullet's FEN parser").into());
    }
    Ok(report)
}

fn main() {
    let result = parseSettings()
        .map_err(Into::into)
        .and_then(|settings| if settings.probe.as_os_str().is_empty() { run(&settings) } else { runProbe(&settings) });
    match result {
        Ok(report) => print!("{report}"),
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}
