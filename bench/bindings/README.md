# Language bindings

Each wrapper carries a runner of the binding benchmark, which measures what the
binding adds over Rust: `just go bench`, `just py bench`, `just kt bench`,
`just cpp bench`, and `just swift bench` (macOS), beside the
Rust baselines in `rs/moq-ffi/src/bench.rs`. Every runner runs the same
in-process rounds with no network: each publisher writes one group from the
driving thread while every subscriber reads it on its own task, and a round
waits for every subscriber. It sweeps frame sizes from 100 B to 1 MiB at one
publisher and subscriber, then 1/4 publishers by 1/4 subscribers at 1 KiB, and
times two sync calls (`sequence`, `info`). C++ adds a 1080p RGBA frame (8 MB) at
one publisher and subscriber, the size its raw video consumers copy. Each case reports delivered MB/s and
process CPU (user + system, every thread) per MB into
`$MOQ_BENCH_DIR/<runner>.json`. `MOQ_BENCH_SECONDS` sets each case's time
budget (default 1); every received frame is checked byte for byte.

MoQ's Weekly workflow runs these binding runners at a token budget as unmeasured
smoke checks so they keep working here: `just gh nightly bindings` on Linux, and
`just swift bench` in a separate macOS job. Binding overhead is no longer
measured against these runners in rust2 (its UniFFI fork and `just bench-ffi`
harness were retired); [rust2](https://github.com/kixel-ai/rust2/blob/main/bench/ffi/README.md)
now measures `rust2-ffi` bindings with `just ffi bench` against its own exporter
stand-in.
