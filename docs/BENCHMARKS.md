# Performance & Accuracy Analysis

Measured on an AMD Ryzen 5 5600G (6 physical cores / 12 threads, AVX2, no AVX-VNNI, CPU-only, WSL2 Linux) using the multi-domain benchmark harness in [`crates/dictum-engine/examples/bench.rs`](../crates/dictum-engine/examples/bench.rs) and [`scripts/fetch-bench-data.py`](../scripts/fetch-bench-data.py).

## Reproducing

```sh
# 1. Fetch 75 diverse utterances (LibriSpeech test-clean, test-other, Earnings22, Bulgarian)
python3 scripts/fetch-bench-data.py

# 2. Evaluate production Parakeet engine across all 5 suites (88 utterances, 710s audio)
cargo run --release -p dictum-engine --example bench -- engine ~/.cache/dictum/models/parakeet-tdt-0.6b-v3-int8

# 3. Profile ONNX Runtime encoder operators
cargo run --release -p dictum-engine --example bench -- profile ~/.cache/dictum/models/parakeet-tdt-0.6b-v3-int8

# 4. Run repo accuracy and virtual-clock latency suites
DICTUM_MODEL_DIR=~/.cache/dictum/models cargo test --release -p dictum-engine --test accuracy -- --nocapture --test-threads=1
DICTUM_MODEL_DIR=~/.cache/dictum/models cargo test --release -p dictum-engine --test latency -- --nocapture --test-threads=1
```

## Bottleneck Profile (Baseline v0.6.0)

On 11 s of speech (`jfk.wav`, 525 ms total on CPU):

| Stage | Time | Share |
| --- | --- | --- |
| Features (`nemo128.onnx`) | 15 ms | 2.9% |
| Encoder (`encoder-model.int8.onnx`, 652 MB, 0.6B FastConformer) | 486 ms | **92.6%** |
| Decoder (`decoder_joint-model.int8.onnx`, 18 MB) | 24 ms | 4.6% |

ONNX Runtime operator profile of `encoder-model.int8.onnx` across 3 runs (2,301 ms total):

| Operator | Time | Share |
| --- | --- | --- |
| `DynamicQuantizeMatMul` | 821.3 ms | 35.7% |
| `ConvInteger` | 301.3 ms | 13.1% |
| `MatMulIntegerToFloat` | 278.6 ms | 12.1% |
| `Cast` | 168.5 ms | 7.3% |
| `MatMul` | 108.1 ms | 4.7% |
| `Add` / `Transpose` / `Mul` / `DynamicQuantizeLinear` | 316.5 ms | 13.7% |

65.6% of encoder time is pure int8/fp32 matrix multiplication and integer convolution. On a 6-core AVX2 CPU (no AVX-512, no VNNI), 0.6B parameters over ~137 subsampled frames (~164 GOPS + 652 MB weight streaming) is already near the CPU hardware roofline. A 20× raw speedup on CPU (~480× real time, 11 s in ~25 ms) is physically impossible for a 0.6B model (streaming 652 MB of int8 weights once from DDR4 RAM takes ~18–20 ms at peak memory bandwidth with zero compute).

## Multi-Model Benchmark (88 Utterances, 710 s Audio, 1,686 Words)

Suites:
- **fixtures**: 13 repo utterances (LibriSpeech dev-clean + JFK, 325 words)
- **test-clean**: 20 multi-speaker LibriSpeech `test-clean` utterances (352 words)
- **test-other**: 20 noisy/accented LibriSpeech `test-other` utterances (384 words)
- **earnings22**: 20 spontaneous real-world corporate speech clips with disfluencies/acronyms (336 words)
- **bulgarian**: 15 Bulgarian utterances (289 words)

| Model / Architecture | Languages | `fixtures` | `test-clean` | `test-other` | `earnings22` | **English Total** | `bulgarian` | Raw Speed | Release Latency (p50 / max, no spec) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Baseline v0.6.0: Parakeet TDT v3 int8** | 25 (EN+BG) | 2.46% | 1.42% | 4.95% | 20.83% | **7.30%** (102) | 12.80% | **23.8× RT** | 268–354 ms / 1,256 ms |
| **New default: Parakeet TDT v3 + FP32 decoder + Rust mel** | 25 (EN+BG) | 2.46% | **1.14%** | 5.47% | **16.67%** | **6.37%** (89, **-12.7%**) | **12.11%** | **21.0× RT** | 284–399 ms / 1,396 ms |
| **Opt-in English: Parakeet TDT v2 + FP32 decoder + Rust mel** | English | **2.15%** | **0.57%** | **3.65%** | 20.54% | **6.59%** (92) | N/A | **20.7× RT** | 274–403 ms / 1,221 ms |
| **Parakeet TDT v2 + FP32 decoder (`nemo128.onnx`)** | English | **2.15%** | **0.57%** | **3.12%** | 19.05% | **6.08%** (85, **-16.7%**) | N/A | **23.4× RT** | 245–353 ms / 1,221 ms |
| **Nemotron Speech Streaming EN 0.6B INT8 (560 ms)** | English | 4.00% | 2.27% | 6.25% | **16.67%** | 7.23% (101) | N/A | 5.6× RT | **88.5 ms / 106.2 ms** (**4–12× faster**) |
| **Nemotron 3.5 Streaming 0.6B INT4 (560 ms)** | 40 (EN+BG) | 4.31% | 2.84% | 9.11% | 22.92% | 9.74% (136) | 31.14% | 4.6× RT | **106.1 ms / 122.3 ms** |
| **Nemotron 3.5 Streaming 0.6B INT8 (320 ms)** | 40 (EN+BG) | 6.46% | — | — | — | — | — | 3.9× RT | **73.5 ms / 105.0 ms** |
| **Parakeet Realtime EOU 120M INT8** | English | 32.00% | 30.97% | 41.67% | 52.68% | 39.37% (550) | N/A | **55.9× RT** | 104 ms / 639 ms |

## Key Findings

1. **FP32 `decoder_joint` is a major accuracy win**: Keeping the encoder in INT8 (652 MB) while switching only `decoder_joint` from INT8 (18 MB) to FP32 (72.5 MB for v3, 35.8 MB for v2) cuts real-world spontaneous speech errors (`earnings22`) by **20%** (20.83% → 16.67%), reduces overall English WER by **12.7–15.6%**, and improves Bulgarian WER (12.80% → 12.11%). Running the FP32 decoder with 3 intra-op threads cuts its time by 23.5% (92 ms → 70 ms/utt).
2. **Pure-Rust log-mel extractor (`mel.rs`)**: Computing 128-bin NeMo log-mel features via a 512-pt real FFT (256-pt complex FFT + precomputed twiddles + reflect padding) matches `nemo128.onnx` to `1.3e-5` mean absolute error, runs **~5× faster** (features drop from 3.0% → 0.6% of total time; 15 ms → 3 ms on 11 s audio), and eliminates a third ONNX Runtime session (cutting startup time from ~3.28 s → ~2.71 s).
3. **Why cache-aware streaming models are slower in raw RTF on CPU**: Streaming 0.6B models (`Nemotron Speech Streaming`, `Nemotron 3.5`) stream ~650 MB of weights through RAM every 320–560 ms chunk (~4–6× RT overall vs ~22× RT offline), though they cut worst-case release-to-text latency to **88–106 ms** (4–12× faster when no pause occurred). Multilingual `Nemotron 3.5` also trails Parakeet v3 significantly in accuracy (9.74% vs 6.37% EN, 31.14% vs 12.11% BG).
4. **How to actually achieve 10×–50× raw speedup without losing accuracy**: Hardware acceleration (`CoreML` / Apple Neural Engine on macOS, `CUDA` / `TensorRT` / `DirectML` on Windows & Linux) using **FP16/FP32 weights** (not INT8 `DynamicQuantizeMatMul`, which falls back to CPU on GPU EPs) plus **input shape bucketing** (e.g., 2 s / 4 s / 8 s / 16 s / 32 s buckets + CoreML model cache) to eliminate dynamic-shape recompilation. On Apple Silicon ANE/GPU and NVIDIA CUDA GPUs, Parakeet TDT 0.6B reaches **300×–1,000×+ real time** (10 s of speech in ~10–30 ms).
