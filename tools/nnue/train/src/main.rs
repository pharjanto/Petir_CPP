// Petir net: (768 -> hiddenSize)x2 -> OUTPUT_BUCKETS, squared clipped ReLU, trained with bullet
// on the converted datagen positions (see ../convert). The output layer used is picked by
// the number of pieces on the board, kings and pawns included: bucket = (pieces - 2) / 4
// with 8 buckets (bullet's MaterialCount). petir256a: 1 bucket; petir256b: 8 buckets
// (H0 against petir256a, -1 Elo); petir256c: 1 bucket, 120 superbatches, cosine LR.
// Run as petir-train [netId [hiddenSize [trainData [winScale [inputs [resultShare]]]]]] (defaults
// petir256c, 256, C:/nnue/train/train.data, 400, plain, flat).
//
// inputs: plain      768 inputs, piece type x colour x square, as every net up to petir1024R553.
//         mirrored   the same 768, but each side's view is flipped left to right when that
//                    side's own king stands on files e-h, so the net sees it on a-d.
//         mirrored4  mirrored, and one set of 768 inputs per zone of that king
//                    (KING_ZONES_4). A shared set of weights (l0f, the factoriser) learns
//                    from every position and is added to each zone's set when saving, so the
//                    file holds plain finished sets: l0w [4 * 768][hiddenSize].
// The engine needs the same setting: PETIR_NNUE_MIRRORED and PETIR_NNUE_KING_BUCKETS.
//
// Target = WDL * result + (1 - WDL) * sigmoid(score / winScale), all from the side to move,
// and the prediction is sigmoid(eval / winScale). winScale is the centipawns per unit of
// log-odds of the data: take it from netcheck --fit-scale on the training file, so the score
// and the result targets agree. At 400 (every net up to petir1024sA) results won more often
// than the scores implied, so the result part pulled each net's evals above its data's
// scores. The eval stays in the engine's units, SCALE centipawns per unit of net output: in
// training the output is multiplied by SCALE / winScale before the sigmoid, so the saved
// weights keep the range the engine's int16 products need.
// Positions flagged as capture-best by petir-convert --probe (extra[0] bit 0) use WDL 0:
// their score is the best quiet move's value, and the game result belongs to the line
// where the capture was played. Data without the flag trains exactly as before.
// resultShare: flat      WDL for every position.
//              byPieces  0.4 with 2-9 pieces, 0.25 with 10-13, WDL with 14 or more: with few
//                        pieces the search scores promise more wins than the games bring.
// Saved as quantised.bin in each checkpoint: l0w [768][256] i16 (x QA), l0b [256] i16 (x QA),
// l1w [OUTPUT_BUCKETS][512] i16 (x QB, side-to-move half first), l1b [OUTPUT_BUCKETS] i16
// (x QA*QB), padded to 64 bytes.

#![allow(non_snake_case)] // camelCase names, as in the engine

use bullet_lib::{
    game::{
        formats::bulletformat::ChessBoard,
        inputs::{Chess768, ChessBucketsMirrored, SparseInputType, get_num_buckets},
        outputs::MaterialCount,
    },
    nn::{
        InitSettings, Shape,
        optimiser::{AdamW, AdamWParams},
    },
    trainer::{
        save::SavedFormat,
        schedule::{
            TrainingSchedule, TrainingSteps,
            lr::{self, LrScheduler},
            wdl::{self, WdlScheduler},
        },
        settings::LocalSettings,
    },
    value::{ValueTrainerBuilder, loader::DirectSequentialDataLoader},
};

const DEFAULT_HIDDEN_SIZE: usize = 256;
const SCALE: i32 = 400;
const QA: i16 = 255;
const QB: i16 = 64;
const OUTPUT_BUCKETS: usize = 8;

const DEFAULT_NET_ID: &str = "petir256c";
const TRAIN_DATA: &str = "C:/nnue/train/train.data";
const OUTPUT_DIRECTORY: &str = "C:/nnue/nets";
const SUPERBATCHES: usize = 120; // 100M positions each
const WDL: f32 = 0.2;

// Learning rate: cosine decay from START_LR to FINAL_LR over all superbatches.
// petir256a/b used 40 superbatches with 0.001, x0.1 after superbatches 30 and 36.
const START_LR: f32 = 0.001;
const FINAL_LR: f32 = 0.001 * 0.00243; // 0.3^5

// Same value as CAPTURE_BEST_FLAG in ../convert/src/record.rs.
const CAPTURE_BEST_FLAG: u8 = 1;

// The zone of a side's own king after mirroring, seen from that side: files a-d, rank 1
// first. The same table is in src/nnue.cpp and ../convert/src/bin/netcheck.rs.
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

fn blendFor(board: &ChessBoard, wdl: f32) -> f32 {
    if board.extra()[0] & CAPTURE_BEST_FLAG != 0 { 0.0 } else { wdl }
}

// Result share by number of pieces, kings and pawns included; the steps match the edges of
// the 8 output buckets.
fn blendByPieces(board: &ChessBoard, wdl: f32) -> f32 {
    let share = match board.occ().count_ones() {
        0..=9 => 0.4,
        10..=13 => 0.25,
        _ => wdl,
    };
    blendFor(board, share)
}

// Trains a net with one output layer; inputSets is the number of 768-input sets.
fn trainSingleOutput<I>(
    inputs: I,
    inputSets: usize,
    hiddenSize: usize,
    outputToLogOdds: f32,
    blend: fn(&ChessBoard, f32) -> f32,
    schedule: &TrainingSchedule<impl LrScheduler, impl WdlScheduler>,
    settings: &LocalSettings,
    dataLoader: &DirectSequentialDataLoader,
) where
    I: SparseInputType<RequiredDataType = ChessBoard>,
{
    assert_eq!(inputs.num_inputs(), 768 * inputSets);
    let factorised = inputSets > 1;
    let firstLayer = if factorised {
        SavedFormat::id("l0w").transform(move |store, weights| {
            let shared = store.get("l0f").values.f32().repeat(inputSets);
            weights.into_iter().zip(shared).map(|(own, shared)| own + shared).collect()
        })
    } else {
        SavedFormat::id("l0w")
    };
    let mut trainer = ValueTrainerBuilder::default()
        .dual_perspective()
        .optimiser(AdamW) // default AdamW clips weights to [-1.98, 1.98]
        .inputs(inputs)
        .wdl_adjust_function(blend)
        .save_format(&[
            firstLayer.round().quantise::<i16>(QA),
            SavedFormat::id("l0b").round().quantise::<i16>(QA),
            SavedFormat::id("l1w").round().quantise::<i16>(QB),
            SavedFormat::id("l1b").round().quantise::<i16>(QA * QB),
        ])
        .loss_fn(|output, target| output.sigmoid().squared_error(target))
        .build(|builder, stmInputs, ntmInputs| {
            let mut l0 = builder.new_affine("l0", 768 * inputSets, hiddenSize);
            if factorised {
                let l0f = builder.new_weights("l0f", Shape::new(hiddenSize, 768), InitSettings::Zeroed);
                l0.weights = l0.weights + l0f.repeat(inputSets);
            }
            let l1 = builder.new_affine("l1", 2 * hiddenSize, 1);

            let stmHidden = l0.forward(stmInputs).screlu();
            let ntmHidden = l0.forward(ntmInputs).screlu();
            let output = l1.forward(stmHidden.concat(ntmHidden));
            if outputToLogOdds == 1.0 { output } else { output * outputToLogOdds }
        });
    if factorised {
        // The saved weight is the sum of two, so each gets half of the usual range.
        let halfRange = AdamWParams { max_weight: 0.99, min_weight: -0.99, ..Default::default() };
        trainer.optimiser.set_params_for_weight("l0w", halfRange);
        trainer.optimiser.set_params_for_weight("l0f", halfRange);
    }
    trainer.run(schedule, settings, dataLoader);
}

fn main() {
    // petir-train [netId [hiddenSize [trainData [winScale [inputs [resultShare]]]]]], e.g. petir-train petir512a 512
    let args: Vec<String> = std::env::args().collect();
    let netId = args.get(1).cloned().unwrap_or(DEFAULT_NET_ID.to_string());
    let hiddenSize: usize = args.get(2).map_or(DEFAULT_HIDDEN_SIZE, |value| value.parse().expect("hiddenSize"));
    let trainData = args.get(3).cloned().unwrap_or(TRAIN_DATA.to_string());
    let winScale: f32 = args.get(4).map_or(SCALE as f32, |value| value.parse().expect("winScale"));
    let inputsName = args.get(5).map_or("plain", |value| value.as_str());
    assert!(["plain", "mirrored", "mirrored4"].contains(&inputsName), "inputs must be plain, mirrored or mirrored4");
    let resultShare = args.get(6).map_or("flat", |value| value.as_str());
    let blend: fn(&ChessBoard, f32) -> f32 = match resultShare {
        "flat" => blendFor,
        "byPieces" => blendByPieces,
        _ => panic!("resultShare must be flat or byPieces"),
    };
    // At winScale == SCALE the graph is exactly the one used before winScale existed.
    let outputToLogOdds = SCALE as f32 / winScale;
    println!("win scale {winScale} cp, output x {outputToLogOdds:.4} before the sigmoid; {inputsName} inputs; {OUTPUT_BUCKETS} output buckets; result share {resultShare}");

    let schedule = TrainingSchedule {
        net_id: netId,
        eval_scale: winScale,
        steps: TrainingSteps {
            batch_size: 16_384,
            batches_per_superbatch: 6104,
            start_superbatch: 1,
            end_superbatch: SUPERBATCHES,
        },
        wdl_scheduler: wdl::ConstantWDL { value: WDL },
        lr_scheduler: lr::CosineDecayLR { initial_lr: START_LR, final_lr: FINAL_LR, final_superbatch: SUPERBATCHES },
        save_rate: 10,
    };

    // bullet's own validation loss is not implemented; petir-netcheck scores checkpoints on check.data.
    let settings = LocalSettings { threads: 4, test_set: None, output_directory: OUTPUT_DIRECTORY, batch_queue_size: 64 };

    let dataLoader = DirectSequentialDataLoader::new(&[trainData.as_str()]);

    // bullet refuses MaterialCount with a single bucket, so that case is the plain model.
    if OUTPUT_BUCKETS == 1 {
        match inputsName {
            "mirrored" => trainSingleOutput(ChessBucketsMirrored::default(), 1, hiddenSize, outputToLogOdds, blend, &schedule, &settings, &dataLoader),
            "mirrored4" => trainSingleOutput(
                ChessBucketsMirrored::new(KING_ZONES_4),
                get_num_buckets(&KING_ZONES_4),
                hiddenSize,
                outputToLogOdds,
                blend,
                &schedule,
                &settings,
                &dataLoader,
            ),
            _ => trainSingleOutput(Chess768, 1, hiddenSize, outputToLogOdds, blend, &schedule, &settings, &dataLoader),
        }
    } else {
        assert!(inputsName == "plain", "output buckets are only set up for plain inputs");
        let mut trainer = ValueTrainerBuilder::default()
            .dual_perspective()
            .optimiser(AdamW)
            .inputs(Chess768)
            .wdl_adjust_function(blend)
            .output_buckets(MaterialCount::<OUTPUT_BUCKETS>)
            .save_format(&[
                SavedFormat::id("l0w").round().quantise::<i16>(QA),
                SavedFormat::id("l0b").round().quantise::<i16>(QA),
                // Transposed: each bucket's 512 weights together.
                SavedFormat::id("l1w").round().quantise::<i16>(QB).transpose(),
                SavedFormat::id("l1b").round().quantise::<i16>(QA * QB),
            ])
            .loss_fn(|output, target| output.sigmoid().squared_error(target))
            .build(|builder, stmInputs, ntmInputs, outputBuckets| {
                let l0 = builder.new_affine("l0", 768, hiddenSize);
                let l1 = builder.new_affine("l1", 2 * hiddenSize, OUTPUT_BUCKETS);

                let stmHidden = l0.forward(stmInputs).screlu();
                let ntmHidden = l0.forward(ntmInputs).screlu();
                let output = l1.forward(stmHidden.concat(ntmHidden)).select(outputBuckets);
                if outputToLogOdds == 1.0 { output } else { output * outputToLogOdds }
            });
        trainer.run(&schedule, &settings, &dataLoader);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bullet_lib::game::outputs::OutputBuckets;

    #[test]
    fn resultShareFollowsPieceCount() {
        for pieces in 2..=32usize {
            // Kings on e1 and e8, the other pieces are white knights from a2 on.
            let mut ranks = vec![vec!['1'; 8]; 8];
            ranks[0][4] = 'k';
            ranks[7][4] = 'K';
            for n in 0..pieces - 2 {
                ranks[6 - n / 8][n % 8] = 'N';
            }
            let placement = ranks.iter().map(|rank| rank.iter().collect::<String>()).collect::<Vec<_>>().join("/");
            let mut board: ChessBoard = format!("{placement} w - - 0 1 | 0 | 0.5").parse().unwrap();
            assert_eq!(board.occ().count_ones() as usize, pieces);
            let expected = [0.4, 0.4, 0.25, 0.2, 0.2, 0.2, 0.2, 0.2][MaterialCount::<8>.bucket(&board) as usize];
            assert_eq!(blendByPieces(&board, 0.2), expected, "{pieces} pieces");
            assert_eq!(blendFor(&board, 0.2), 0.2);
            board.extra[0] |= CAPTURE_BEST_FLAG;
            assert_eq!(blendByPieces(&board, 0.2), 0.0);
        }
    }
}
