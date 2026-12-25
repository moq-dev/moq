# [S] Parallelize send-depth nightly checks and cache toolchain out-link

## Goal

`just rs send-depth` runs its feature-isolated nightly `Send` proofs in parallel
across separate target directories instead of serially, preserving every
crate's exact default and minimal feature configuration (including
`#[cfg(not(feature = "_kixel"))]` and `#[cfg(not(feature = "test-support"))]`
code paths), and reuses the pinned `.#rust-nightly` out-link when `flake.nix`
and `flake.lock` are unchanged.

## Plan

In consecutive `main` merge-queue runs
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897),
[51710685234](https://github.com/moq-dev/moq/actions/runs/51710685234),
[51709045442](https://github.com/moq-dev/moq/actions/runs/51709045442)),
`rs_send_depth` was the single longest wall-time module (**161-177 s wall**,
60-81% of total `Check` time). `sh/rs/send-depth.sh:60-82` loops over 9 serial
`cargo check` invocations (each taking 9-26 s, max 25.8 s for `moq-ffi`) that
hit `0 hits, 2-12 misses` in `mbx`, preceded by an unconditional `nix build
.#rust-nightly` at `sh/rs/send-depth.sh:39` (~8 s).

Feature-isolation constraint: do **not** merge `moq-tokio --lib` or `moq-net
--features async` into one `cargo check` with `moq-relay` or `--tests` crates.
`moq-relay` enables `_kixel` and `_relay` on `moq-tokio`/`moq-net`, and
`--tests` enables dev-dependency features (`test-support`, `_fuzz`, `kio/sim`),
which would compile away `#[cfg(not(feature = "_kixel"))]` and
`#[cfg(not(feature = "test-support"))]` code paths in `rs/moq-tokio/src/
{client,server,transport,quic,quic/backend}.rs` and `rs/moq-net/src/
{lib,model/track/subscriber}.rs`.

Implementation:

1. **Run feature-isolated `Send` proofs concurrently in dedicated target
   directories (`sh/rs/send-depth.sh:60-82`)**:
   - Keep each distinct feature configuration in its own `cargo check` command
     and target directory under `$target_dir/<key>` so Cargo never unifies
     `_kixel`, `_relay`, `test-support`, or `default` features across proofs:
     - `moq-net --features async --lib --test send` (shipped default+async)
     - `moq-net --no-default-features --features async --lib --test send`
     - `moq-tokio --lib` (shipped default without `_kixel`/`_relay`/
       `test-support`)
     - `moq-relay --lib`
     - `moq-hls --no-default-features --features async --lib`
     - `moq-hls --lib`
     - `moq-watch --lib --tests`, `moq-ffi --lib --tests`, `moq-audio --lib
       --tests` (keep separate unless proven to unify zero extra features onto
       each other)
   - Bound concurrent Cargo jobs and split `-j` across active workers (as
     `sh/api-diff/isolated.py` does) so total rustc concurrency stays within
     host CPU count; capture each job's output and print cleanly without
     interleaving, failing non-zero if any proof fails.
   - Optionally warm `moq-net --features async` first only if benchmarks show
     parallel cold misses outweigh the extra wave; otherwise run all selected
     proofs in one parallel wave (~26-35 s wall vs 161-177 s serial).
2. **Avoid redundant `nix build .#rust-nightly` (`sh/rs/send-depth.sh:39`)**:
   - Stamp both `flake.nix` (where `rust-bin.nightly."..."` is pinned at
     `flake.nix:93`) and `flake.lock` (e.g., via `git hash-object flake.nix
     flake.lock`) beside `target/nix-rust-nightly`, and reuse the out-link only
     when the target exists, is executable, and matches the combined stamp.
3. **Verify**:
   - Confirm a deliberate deep-future recursion regression still fails in
     shipped default `moq-tokio --lib` (`not(_kixel)` / `not(test-support)`),
     default `moq-net --features async`, `moq-net --no-default-features
     --features async`, and `moq-hls --no-default-features --features async`.
   - Measure `quest gate just rs send-depth moq-net moq-tokio moq-relay moq-hls moq-watch moq-ffi moq-audio` before and after, and run `just gh test` (including `sh/rs/select.test.py`).

Public API: none. Wire: none.

## Hosts

- nix - builds `.#rust-nightly` through Nix
