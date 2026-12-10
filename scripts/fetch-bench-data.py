#!/usr/bin/env python3
"""Fetch a diverse local speech benchmark suite into ~/.cache/dictum/bench-data.

Datasets:
  - librispeech-test-clean : 20 multi-speaker clean English utterances
  - librispeech-test-other : 20 noisy/accented/hard English utterances
  - earnings22             : 20 spontaneous real-world English utterances (punctuated)
  - bulgarian              : 15 Bulgarian utterances

Uses only Python's standard library against the Hugging Face datasets-server API.
"""

import json
import os
import sys
import urllib.request
from pathlib import Path

OUT_ROOT = Path(os.environ.get("DICTUM_BENCH_DIR", Path.home() / ".cache/dictum/bench-data"))


def fetch_json(url: str) -> dict:
    req = urllib.request.Request(url, headers={"User-Agent": "dictum-bench/1.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read())


def download(url: str, dest: Path) -> None:
    if dest.exists() and dest.stat().st_size > 0:
        return
    dest.parent.mkdir(parents=True, exist_ok=True)
    req = urllib.request.Request(url, headers={"User-Agent": "dictum-bench/1.0"})
    tmp = dest.with_suffix(dest.suffix + ".part")
    with urllib.request.urlopen(req, timeout=60) as resp, open(tmp, "wb") as out:
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            out.write(chunk)
    tmp.replace(dest)


def collect_split(
    suite: str,
    dataset: str,
    config: str,
    split: str,
    text_key: str,
    count: int,
    stride: int = 1,
    min_words: int = 4,
) -> None:
    suite_dir = OUT_ROOT / suite
    tsv_path = suite_dir / "transcripts.tsv"
    if tsv_path.exists():
        lines = [l for l in tsv_path.read_text(encoding="utf-8").splitlines() if l.strip()]
        if len(lines) >= count:
            print(f"[skip] {suite}: already has {len(lines)} utterances")
            return

    suite_dir.mkdir(parents=True, exist_ok=True)
    entries = []
    offset = 0
    batch = 100
    while len(entries) < count and offset < 2000:
        url = (
            f"https://datasets-server.huggingface.co/rows"
            f"?dataset={dataset}&config={config}&split={split}&offset={offset}&length={batch}"
        )
        data = fetch_json(url)
        rows = data.get("rows", [])
        if not rows:
            break
        for i, item in enumerate(rows):
            if (offset + i) % stride != 0:
                continue
            row = item["row"]
            text = " ".join(str(row.get(text_key, "")).split())
            if len(text.split()) < min_words:
                continue
            audio_list = row.get("audio")
            if not audio_list:
                continue
            audio = audio_list[0]
            src = audio.get("src", "")
            mime = audio.get("type", "")
            ext = ".flac" if "flac" in mime or ".flac" in src.split("?")[0] else ".wav"
            uid = f"{suite}_{len(entries):03d}"
            dest = suite_dir / f"{uid}{ext}"
            try:
                download(src, dest)
            except Exception as e:
                print(f"  [warn] failed {uid}: {e}", file=sys.stderr)
                continue
            entries.append((uid, dest.name, text))
            if len(entries) >= count:
                break
        offset += len(rows)

    with open(tsv_path, "w", encoding="utf-8") as f:
        for uid, fname, text in entries:
            f.write(f"{uid}\t{fname}\t{text}\n")
    print(f"[done] {suite}: fetched {len(entries)} utterances -> {suite_dir}")


def main() -> None:
    OUT_ROOT.mkdir(parents=True, exist_ok=True)
    collect_split(
        "librispeech-test-clean",
        "openslr/librispeech_asr",
        "clean",
        "test",
        "text",
        count=20,
        stride=25,
        min_words=6,
    )
    collect_split(
        "librispeech-test-other",
        "openslr/librispeech_asr",
        "other",
        "test",
        "text",
        count=20,
        stride=25,
        min_words=6,
    )
    collect_split(
        "earnings22",
        "distil-whisper/earnings22",
        "chunked",
        "test",
        "transcription",
        count=20,
        stride=3,
        min_words=8,
    )
    collect_split(
        "bulgarian",
        "shunyalabs/bulgarian-speech-dataset",
        "default",
        "train",
        "transcript",
        count=15,
        stride=1,
        min_words=5,
    )


if __name__ == "__main__":
    main()
