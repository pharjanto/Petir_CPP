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
  WORKERS 11, SOFT 20000 and NODES 80000 per move, TARGET 3,000,000,000
  positions. A search finishes the iteration it is in when it reaches SOFT
  nodes and is cut off only at NODES. Label error against 400,000-node
  searches (2026-12-24, 8,900 positions): SOFT 20000 / NODES 80000 matches a
  plain 45,000-node limit on about 10% fewer nodes.

Games
  8 or 9 random plies from the start position; openings scored beyond 400 cp
  are rejected. Both sides use the same node limits, hash 16 MB, cleared at
  each new game. Games end by mate, stalemate, repetition, the 50-move rule,
  insufficient material, or adjudication:
    win   a score of 900 cp or more in 4 saved positions (or mate scores)
          in a row; or a bare king against a queen, a rook, bishop and
          knight, or two bishops on both colours, scored 200 cp or more.
          Not by score with rook and rook pawn against a bishop that does not
          control the promotion corner: often a draw, so it is played out
    draw  a score within 10 cp for 16 plies after ply 80, or 400 plies
    king and pawn against king: the engine's built-in table
  Saved: every searched position not in check, without a mate score, with a
  halfmove clock below 80 (the engine fades its score from there on), and
  only when the best move is not a capture or promotion.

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
  petir_datagen.exe --datagen-rescore --file <chunk> --out <new chunk>
      --nodes 80000 --soft-nodes 20000
      searches every record again with this exe's net and writes the new
      scores; records that would not be saved today are dropped
  petir_datagen.exe --datagen-selfcheck --games 20 --seed 1 --nodes 80000
      --soft-nodes 20000 --hash 16
      plays fixed games and prints a checksum: builds that print the same
      checksum make the same data
