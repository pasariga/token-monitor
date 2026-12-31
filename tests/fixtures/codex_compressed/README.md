# Synthetic compressed rollout fixtures

These fixtures contain fabricated session metadata and token counters, not real
user logs. `plain.jsonl` and `extended.jsonl` illustrate 160 and 200 total
tokens respectively. The accompanying ordinary Zstandard frames were generated
using the Python zstandard implementation with frame checksums. `concat.zst`
is two consecutive frames. `truncated.zst` is an accidentally incomplete frame
control; `no_newline.zst` omits the final JSONL newline. `large.zst` repeats
ordinary non-usage padding records between the two usage entries (over 10 MiB
decoded); its checksum-mismatch copy changes only the terminal checksum.

The regression tests require no compressor, external network, or local Codex
logs.
