// First Petir net: (768 -> 256)x2 -> 1, squared clipped ReLU, trained with bullet
// on the converted datagen positions (see ../convert).
//
// Target = WDL * result + (1 - WDL) * sigmoid(score / SCALE), all from the side to move.
// Saved as quantised.bin in each checkpoint: l0w [768][256] i16 (x QA), l0b [256] i16 (x QA),
// l1w [512] i16 (x QB, side-to-move half first), l1b i16 (x QA*QB), padded to 64 bytes.

#![allow(non_snake_case)] // camelCase names, as in the engine

use bullet_lib::{
    game::inputs::Chess768,
    nn::optimiser::AdamW,
    trainer::{
        save::SavedFormat,
        schedule::{TrainingSchedule, TrainingSteps, lr::LrScheduler, wdl},
        settings::LocalSettings,
    },
    value::{ValueTrainerBuilder, loader::DirectSequentialDataLoader},
};

const HIDDEN_SIZE: usize = 256;
const SCALE: i32 = 400;
const QA: i16 = 255;
const QB: i16 = 64;

const NET_ID: &str = "petir256a";
const TRAIN_DATA: &str = "C:/nnue/train/train.data";
const OUTPUT_DIRECTORY: &str = "C:/nnue/nets";
const SUPERBATCHES: usize = 40; // 100M positions each
const WDL: f32 = 0.2;

// Learning rate START, cut by GAMMA after each superbatch listed in DROPS_AFTER.
#[derive(Clone, Debug)]
struct DropsLR;
const START_LR: f32 = 0.001;
const GAMMA: f32 = 0.1;
const DROPS_AFTER: [usize; 2] = [30, 36];

impl LrScheduler for DropsLR {
    fn lr(&self, _batch: usize, superbatch: usize) -> f32 {
        let drops = DROPS_AFTER.iter().filter(|&&after| superbatch > after).count();
        START_LR * GAMMA.powi(drops as i32)
    }

    fn colourful(&self) -> String {
        format!("start {START_LR}, x{GAMMA} after superbatches {DROPS_AFTER:?}")
    }
}

fn main() {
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
            let l0 = builder.new_affine("l0", 768, HIDDEN_SIZE);
            let l1 = builder.new_affine("l1", 2 * HIDDEN_SIZE, 1);

            let stmHidden = l0.forward(stmInputs).screlu();
            let ntmHidden = l0.forward(ntmInputs).screlu();
            l1.forward(stmHidden.concat(ntmHidden))
        });

    let schedule = TrainingSchedule {
        net_id: NET_ID.to_string(),
        eval_scale: SCALE as f32,
        steps: TrainingSteps {
            batch_size: 16_384,
            batches_per_superbatch: 6104,
            start_superbatch: 1,
            end_superbatch: SUPERBATCHES,
        },
        wdl_scheduler: wdl::ConstantWDL { value: WDL },
        lr_scheduler: DropsLR,
        save_rate: 5,
    };

    // bullet's own validation loss is not implemented; petir-netcheck scores checkpoints on check.data.
    let settings = LocalSettings { threads: 4, test_set: None, output_directory: OUTPUT_DIRECTORY, batch_queue_size: 64 };

    let dataLoader = DirectSequentialDataLoader::new(&[TRAIN_DATA]);

    trainer.run(&schedule, &settings, &dataLoader);
}
