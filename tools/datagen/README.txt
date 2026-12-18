Petir NNUE training data
========================

Files here (C:\nnue\datagen):
  start.bat              start, or continue after a pause, shutdown or crash
  pause.bat              stop after the current games (a few seconds)
  status.bat             progress, speed and expected finish (updated every 5 minutes)
  install_autostart.bat  optional, run once as administrator: start after every reboot
  remove_autostart.bat   delete that autostart task
  petir_datagen.exe      the engine with the data generation mode

Data goes to C:\nnue\data:
  w01_c000000.bin ...    finished chunks, about 1 million positions (32 MB) each
  w01_c000003.part ...   the chunk each worker is filling now
  status.txt, datagen.log, *.lock, pause.flag (while paused)

Stopping
  pause.bat, closing the "Petir datagen" window, a shutdown or a power cut are
  all safe: only finished games are written, so at most the game each worker
  is playing is lost. start.bat continues from the saved positions with new
  random openings. It stops by itself at the target, or when the drive has
  less than 50 GB free.

Settings (top of start.bat)
  WORKERS 11, NODES 45000 per move, TARGET 3,000,000,000 positions.
  At 45,000 nodes the 11 workers should make roughly 3 million positions an
  hour, so the target takes about 6 weeks (speed measured 2026-10-29 at
  25,000 nodes: 4.6 to 5.7 million an hour).

Games
  8 or 9 random plies from the start position; openings scored beyond 400 cp
  are rejected. Both sides search NODES nodes per move, hash 16 MB, cleared
  at each new game. Games end by mate, stalemate, repetition, the 50-move
  rule, insufficient material, or adjudication: a score of 1500 cp or more
  for 8 plies is a win, a score within 10 cp for 16 plies after ply 80 is a
  draw, 400 plies is a draw.
  Saved: positions from ply 16 on, not in check, not a mate score, and only
  when the best move is not a capture or promotion.

Record format, 32 bytes, little endian
  u64 occupancy      bit n = square n, a1 = 0, h8 = 63
  u8  pieces[16]     one nibble per occupied square in square order, low
                     nibble first: 0..5 = P N B R Q K, plus 8 for Black
  i16 score          search score from White's side, centipawns
  u8  result         0 Black won, 1 draw, 2 White won
  u8  side to move   0 White, 1 Black
  u8  castling       1 K, 2 Q, 4 k, 8 q
  u8  en passant     file 0..7, 255 none
  u8  halfmove clock
  u8  fullmove number

Reading the data
  petir_datagen.exe --datagen-dump --file C:\nnue\data\w01_c000000.bin --count 20
      prints "FEN | score | result" for the first 20 records
  petir_datagen.exe --datagen-dump --file <chunk> --check
      checks every record and prints a summary
