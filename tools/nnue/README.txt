Petir NNUE training pipeline
============================

1. Data: petir64 --datagen (kit in tools/datagen) writes 32-byte records
   (board, White score, game result) to a data folder, e.g. C:\nnue\data.

2. Convert (Rust, tools/nnue/convert):
     cargo run --release --bin petir-convert -- --data C:\nnue\data --out C:\nnue\train --check-files 5 --bucket-gb 4
   Validates every record, writes train.data (bullet ChessBoard format,
   shuffled) and check.data. The check set is whole data files listed in
   holdout.txt; that list is reused on every rerun, so check losses of
   different nets stay comparable.

3. Train (Rust + CUDA, tools/nnue/train): needs the bullet trainer cloned to
   C:\nnue\bullet (path dependency in Cargo.toml) and the CUDA toolkit.
     cargo run --release
     cargo run --release -- petir1024a 1024     (net id, hidden size)
   (768 -> hidden) x 2 -> 1, squared clipped ReLU, OUTPUT_BUCKETS output layers
   picked by the number of pieces (petir256a 1, petir256b 8), writes
   C:\nnue\nets\<id>-<superbatch>\quantised.bin. CUDA 13 keeps its DLLs in
   CUDA\v13.5\bin\x64, which must be on PATH.

4. Check (tools/nnue/convert):
     cargo run --release --bin netcheck -- --net quantised.bin --hidden 1024 --data C:\nnue\train\check.data
   Loss on the check set (bullet does not compute it), and evals for
   reference_fens.txt with --fens.

5. Engine: copy quantised.bin to nets/ and point PETIR_NNUE_FILE at it (the
   default is nets/petir1024T553b8w.nnue) and set PETIR_NNUE_HIDDEN to its width
   (default 1024; for nets/petir256a.nnue use 256). The net is built into
   the executable.
   -DPETIR_NNUE=OFF builds the hand-written evaluation.
