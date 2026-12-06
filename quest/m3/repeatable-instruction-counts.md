# [S] Every counted bench repeats its instruction count

## Goal

Each benchmark `just rs instructions` counts gives the same count for the same code, run after run, at any host load, and in any checkout, so a Nightly batch's or release check's count ([landing-counts](/quest/m3/landing-counts/README.md)) or a local `compare` reports only real changes.
A bench whose count cannot be made repeatable leaves `sh/rs/instructions.sh`'s selection, with the reason in its comment; Nightly keeps timing it.

## Plan

Decided 2026-11-24 (maintainer, pick round on [moq-dev/moq#9555](https://github.com/moq-dev/moq/pull/9555)): ✅ keep this quest, since noisy series feed Kixel Quest's regression filing and bisects (rejected: drop it; keep it in `m9`). ✅ count every target meanwhile (rejected: leave the noisy targets out until they repeat). The org's runner rule (2026-11-26) keeps these Nightly and bisect counts on GitHub-hosted runners, so a fix must hold in any checkout, not only on `ubuntu-24.04`.
Decided 2026-11-24 (maintainer, [moq-dev/moq#9574](https://github.com/moq-dev/moq/pull/9574#issuecomment-7153370314)): ✅ the benchmark tool (now [swole](https://github.com/kixel-ai/swole)) owns determinism for every counted job, recorded in its fingerprint so Kixel Quest starts new series (rejected: a paused clock in each moq bench, which cannot reach std's `RandomState` inside library code).

What already holds (fixed by swole's randomness and clock preload, 1 MiB launch padding, `$CARGO_HOME` remapping, and building without `mbx`):

- Counted 2026-12-02 at `8d36b4c11a` (swole `6e19e3d8`, fingerprint `x86_64-9d154cd7ab99`), on desktop under host load 6 to 50: every one of 1,173 counts agreed between `--jobs 4` in one checkout and `--jobs 12` in a second clone at a much longer path. The 35 `stats.rs` and `containers.rs` benchmarks that moved on [moq-dev/moq#9574](https://github.com/moq-dev/moq/pull/9574) repeated exactly at `--jobs 1`, 4, and 8 in both. Load and the checkout's root path no longer move any count.
- Desktop, fedora, and the hosted runner build byte-identical bench executables. A desktop count (`--jobs 12`, load 15) from a checkout whose path is as long as the runner's agreed with that night's hosted count ([run 46804808275](https://github.com/moq-dev/moq/actions/runs/46804808275), `--jobs 1`) on every one of 1,173 benchmarks. CPU count, stack limit, the environment's contents, and PID digits change nothing.

What remains:

1. Make counts independent of the executable's path. Some counts follow the length of the bench executable's absolute path: `argv[0]` and CodSpeed's `/proc/self/exe` re-exec put it on the heap, and address-keyed work then moves, such as `stats.rs`'s `HashMap` keyed by `Arc::as_ptr`, or glibc's copy loops. The hosted runner's target directory (`/home/runner/work/moq/moq/target`, 32 characters) and a local `<checkout>/target` of another length disagreed on 14 of 1,173 counts (up to 0.25%): 9 in `stats.rs` and 5 `cmaf-interleaved` cases in `containers.rs`, all 14 equal once the lengths matched. Of the 35 counted in isolation, the same 10 differ whenever the lengths differ, and none when they match, whatever the checkout root. [kixel-ai/swole#121](https://github.com/kixel-ai/swole/issues/121) owns the fix: launch each counted process from a constant-length path, recorded in the fingerprint. Then bump the swole pin, and count every benchmark here and on the hosted runner from checkouts of different path lengths, finding every count equal.
2. Once [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) lands (it renames `.github/workflows/codspeed.yml` to `instructions.yml` and rewrites the same text), drop `--jobs 1` and its comment from the Instructions workflow, since counts no longer follow load, and the wall-clock and checkout-path caveats from `sh/rs/instructions.sh` and `bench/README.md`. Re-check after that PR that a swole-harness bench, which counts once in-process, repeats the same way.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: fix [kixel-ai/swole#121](https://github.com/kixel-ai/swole/issues/121) (sim counts follow the bench executable's path length); check that the issue is closed and a swole commit with the fix exists to pin.

## Related

- [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) - moves every bench to swole's harness and renames the Instructions workflow; step 2 waits for it to avoid editing the same lines.
