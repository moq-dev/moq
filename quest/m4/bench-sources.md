# [M] Benchmark sources

## Goal

Every nightly benchmark job that measures something feeds the
[benchmark regression table](https://git.moq.dev/bench/), and no series on it
is a smoke run that measures nothing.

## Plan

Split from the benchmark trend site on 2026-10-20, when that quest became
the m0 table. The swole bench targets, the JS benchmarks, the Rust benchmark
tests and the nightly shipping sizes feed it now
([moq-dev/moq#7510](https://github.com/moq-dev/moq/pull/7510) added the last
two). The binding runners stay an unmeasured smoke check:
[moq-dev/moq#6629](https://github.com/moq-dev/moq/pull/6629) retired their
series, and [kixel-ai/rust2#690](https://github.com/kixel-ai/rust2/pull/690)
retired rust2's UniFFI fork harness. The relay load benches left Nightly in
[moq-dev/moq#7603](https://github.com/moq-dev/moq/pull/7603). What remains joins
through the same input format; the sources decided with the maintainer on
2026-10-15 left it for later:

- The audio-quality job's benchmarks: `just js qmux-bench`, `serve-bench`,
  `raw-audio-bench`, and `ring-bench`. Check each prints a CSV table the `js` converter reads before
  recording it.

A source joins as a `bench-*` artifact with a recorded outcome, which the
benchmark-site job collects. The paired nightly comparison publishes beside the
table from the same Pages bucket (`site/bench/paired.json`); a new Rust source
joins it through `just gh benchmark-report rust`.

Public API: none. Wire: none.
