# Optional large Codex rollout regression

This is a synthetic, opt-in stress test, not part of normal CI. It generates a
single Zstandard frame with more than 1 GiB of logical JSONL, two token events
(160 + 40), non-usage image-like records and a UTF-8 character crossing a
64 KiB boundary. The repeated filler compresses unusually well; results are
not representative of production throughput. No user logs are read.

Requirements: Rust, Python 3, and the `zstd` CLI. Choose a **new** output path:

```sh
python3 tests/stress/generate_codex_large_frame.py /tmp/token-monitor-large.zst
TOKEN_MONITOR_STRESS_FIXTURE=/tmp/token-monitor-large.zst cargo test --release --locked stress_large_frame_cancel -- --ignored --nocapture
```

The ignored test checks a full scan, truncation rollback and recovery, and
cancellation rollback and recovery within a single frame. The fixture is
producer-compatible (level 3, pledged size, no checksum); truncation is not a
cryptographic integrity test. The test creates isolated temporary indexes.

On Windows PowerShell, with Python and `zstd` on PATH:

```powershell
$fixture = Join-Path $env:TEMP ('token-monitor-large-' + [guid]::NewGuid() + '.zst')
python tests/stress/generate_codex_large_frame.py $fixture
$previous = $env:TOKEN_MONITOR_STRESS_FIXTURE
try {
    $env:TOKEN_MONITOR_STRESS_FIXTURE = $fixture
    cargo test --release --locked stress_large_frame_cancel -- --ignored --nocapture
} finally {
    $env:TOKEN_MONITOR_STRESS_FIXTURE = $previous
}
```

The generated compressed file is yours to remove after testing. The test also
checks the exact logical cursor offset; a smaller substitute cannot pass.
