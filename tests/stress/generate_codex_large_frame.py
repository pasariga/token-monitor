#!/usr/bin/env python3
"""Generate a synthetic >1 GiB logical, single-frame Codex fixture without a giant plaintext file."""
import argparse
import hashlib
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new .zst file (must not exist)")
    args = parser.parse_args()
    fixture = Path(__file__).resolve().parents[2] / "tests/fixtures/codex_compressed/extended.jsonl"
    data = fixture.read_bytes()
    if hashlib.sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest() != "5e01a1dc1c7d7f2a8dc731c6bc197cf47a261add":
        raise ValueError("The small seed fixture changed; review the generator.")
    head, tail, _ = data.rsplit(b"\n", 2)
    head += b"\n"
    tail += b"\n"
    prefix = b'{"timestamp":"2026-10-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,'
    suffix = b'"}]}}\n'
    row = prefix + b"A" * (1048576 - len(prefix) - len(suffix)) + suffix
    before = b'{"timestamp":"2026-10-01T00:00:01Z","type":"response_item","payload":{"type":"message","content":[{"type":"input_text","text":"'
    after = b'"}]}}\n'
    padding = (65535 - (len(head) + 1025 * len(row) + len(before)) % 65536) % 65536
    unicode_row = before + b"x" * padding + "😀".encode() + after
    size = len(head) + 1025 * len(row) + len(unicode_row) + len(tail)
    digest = hashlib.sha256()
    # Exclusive creation avoids overwriting an existing file.
    with args.output.open("xb") as output:
        proc = subprocess.Popen(["zstd", "-3", "--no-check", f"--stream-size={size}", "-c", "-q"], stdin=subprocess.PIPE, stdout=output)
        try:
            for part in (head,):
                proc.stdin.write(part)
                digest.update(part)
            for _ in range(1025):
                proc.stdin.write(row)
                digest.update(row)
            for part in (unicode_row, tail):
                proc.stdin.write(part)
                digest.update(part)
            proc.stdin.close()
            if proc.wait() != 0:
                raise RuntimeError("zstd failed")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    if digest.hexdigest() != "c0cd87946fe78b91146927da8612c47f9f6bf00ca10357fde2481126de5592c4":
        raise ValueError("Unexpected logical fixture digest")
    print(f"logical_bytes={size} sha256={digest.hexdigest()}")


if __name__ == "__main__":
    main()
