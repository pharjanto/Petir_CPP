// Petir net: (768 -> hiddenSize)x2 -> OUTPUT_BUCKETS, squared clipped ReLU, trained with bullet
// on the converted datagen positions (see ../convert). The output layer used is picked by
// the number of pieces on the board, kings and pawns included: bucket = (pieces - 2) / 4
// with 8 buckets (bullet's MaterialCount). petir256a: 1 bucket; petir256b: 8 buckets
// (H0 against petir256a, -1 Elo); petir256c: 1 bucket, 120 superbatches, cosine LR.
// Run as petir-train [netId [hiddenSize]] (defaults petir256c, 256).
//
// Target = WDL * result + (1 - WDL) * sigmoid(score / SCALE), all from the side to move.
// Saved as quantised.bin in each checkpoint: l0w [768][256] i16 (x QA), l0b [256] i16 (x QA),
// l1w [OUTPUT_BUCKETS][512] i16 (x QB, side-to-move half first), l1b [OUTPUT_BUCKETS] i16
// (x QA*QB), padded to 64 bytes.

#![allow(non_snake_case)] // camelCase names, as in the engine

use bullet_lib::{
    game::{inputs::Chess768, outputs::MaterialCount},
    nn::optimiser::AdamW,
    trainer::{
        save::SavedFormat,
        schedule::{TrainingSchedule, TrainingSteps, lr, wdl},
        settings::LocalSettings,
    },
    value::{ValueTrainerBuilder, loader::DirectSequentialDataLoader},
};

const DEFAULT_HIDDEN_SIZE: usize = 256;
const SCALE: i32 = 400;
const QA: i16 = 255;
const QB: i16 = 64;
const OUTPUT_BUCKETS: usize = 1;

const DEFAULT_NET_ID: &str = "petir256c";
const TRAIN_DATA: &str = "C:/nnue/train/train.data";
const OUTPUT_DIRECTORY: &str = "C:/nnue/nets";
const SUPERBATCHES: usize = 120; // 100M positions each
const WDL: f32 = 0.2;

// Learning rate: cosine decay from START_LR to FINAL_LR over all superbatches.
// petir256a/b used 40 superbatches with 0.001, x0.1 after superbatches 30 and 36.
const START_LR: f32 = 0.001;
const FINAL_LR: f32 = 0.001 * 0.00243; // 0.3^5

fn main() {
    // petir-train [netId [hiddenSize]], e.g. petir-train petir512a 512
    let args: Vec<String> = std::env::args().collect();
    let netId = args.get(1).cloned().unwrap_or(DEFAULT_NET_ID.to_string());
    let hiddenSize: usize = args.get(2).map_or(DEFAULT_HIDDEN_SIZE, |value| value.parse().expect("hiddenSize"));

    let schedule = TrainingSchedule {
        net_id: netId,
        eval_scale: SCALE as f32,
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

    let dataLoader = DirectSequentialDataLoader::new(&[TRAIN_DATA]);

    // bullet refuses MaterialCount with a single bucket, so that case is the plain model.
    if OUTPUT_BUCKETS == 1 {
        let mut trainer = ValueTrainerBuilder::default()
            .dual_perspective()
            .optimiser(AdamW) // default AdamW clips weights to [-1.98, 1.98]
            .inputs(Chess768)
            .save_format(&[
                SavedFormat::id("l0w").round().quantise::<i16>(QA),
                SavedFormat::id("l0b").round().quantise::<i16>(QA),
                SavedFormat::id("l1w").round().quantise::<i16>(QB),
                SavedFormat::id("l1b").round().quantise::<i16>(QA * QB),
            ])
            .loss_fn(|output, target| output.sigmoid().squared_error(target))
            .build(|builder, stmInputs, ntmInputs| {
                let l0 = builder.new_affine("l0", 768, hiddenSize);
                let l1 = builder.new_affine("l1", 2 * hiddenSize, 1);

                let stmHidden = l0.forward(stmInputs).screlu();
                let ntmHidden = l0.forward(ntmInputs).screlu();
                l1.forward(stmHidden.concat(ntmHidden))
            });
        trainer.run(&schedule, &settings, &dataLoader);
    } else {
        let mut trainer = ValueTrainerBuilder::default()
            .dual_perspective()
            .optimiser(AdamW)
            .inputs(Chess768)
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
                l1.forward(stmHidden.concat(ntmHidden)).select(outputBuckets)
            });
        trainer.run(&schedule, &settings, &dataLoader);
    }
}
