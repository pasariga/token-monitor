# Synthetic compressed scan transaction fixtures

These archives contain no real session data. Tests generate a standard raw-block
Zstandard prefix in Rust and append the embedded suffix frames in memory. They
do not invoke a compressor, external shell, or wall-clock delay.

- `correct.zst`: a response usage of 111 followed by 10,732,400 decoded
  bytes of valid irrelevant lines (longer than the 8 MiB logical chunk).
- `changed.zst`: the same response ID with usage 999 and valid checksum.
- `same-size-changed.zst`: valid usage 112, same encoded size as correct.
- `bad-tail.zst`: usage 999, but the frame checksum bytes from the correct
  frame; deliberately checksum-invalid after the large decoded prefix.
- `small-correct.zst` and `small-bad.zst`: equivalent short response frames.
- `append-good-tail.zst`: independent response usage 222.
- `warm-seed.zst`: independent earlier response usage 17.

The offline generator compressed synthetic JSONL with Zstandard CLI 1.5.7 level 3
and checksum enabled. The checksum-negative fixtures replace only the four
checksum bytes. The Rust regression builds a canonical session owner and
irrelevant raw-block padding larger than 64 KiB, to ensure the initial decoder
buffer cannot prefetch the changed suffix. Tests use the actual decoder, SQLite
collector and public refresh callback. Atomically replacing an existing open
destination is tested on Unix; all other controls are platform-independent.
