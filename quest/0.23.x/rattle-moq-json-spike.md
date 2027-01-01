# [M] Graduate rattle/moq_json for rs/moq-json and close flat-block delta gap

## Goal

Graduate `kixel-ai/snek`'s proven 4-crate `rattle/moq_json{,_doc,_patch,_window}` (plus `parity/json` regression vectors) into `moq-dev/moq/rattle/`, update the Rattle patcher so small-delta updates match or beat post-`#14186` `rs/moq-json`'s `O(|delta|)` incremental sizing without flat-block copy regressions, reconcile all post-`b4a2b70402` drift, cut `rs/moq-json` internals over via `snek`/`mir2rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`) with zero public API break, and delete the superseded hand-written Rust `rs/moq-json` implementation to close `#14982`.

Non-goals: cutting shipped `js/json` (`@moq/json`) over here (handled in [hang-streaming-and-msf-json.md](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md)); tackling `hang` catalog or container wire framing here; changing published Rust or JS public APIs or JSON-track wire formats (`version.json` `phase = "additive"`).

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit) and updated 2026-12-29: originally scoped as a keep/drop evaluation spike on `kixel-ai/snek`'s 4 proven crates.

Updated 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ convert from a keep/drop spike to a **mandatory native Rattle migration** (no automatic No-Go exit back to hand-written Rust; iterate the Rattle patcher design to close the flat-block delta copy gap against `#14186` and ship the `rs/moq-json` cutover, with `js/json` cutover tracked in [hang-streaming-and-msf-json.md](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md)) (rejected: allowing a drop verdict that leaves `rs/moq-json` permanently in Rust).

### Verified baseline and two catches to close

`rs/moq-json` (~9.9k total LOC across `diff`, `merge`, `strict`, `snapshot`, `window`, `stream`, `track`) and `kixel-ai/snek`'s frozen shadow crates (`rattle/moq_json{,_doc,_patch,_window}`, `generated/moq_json`, `json/`, and `parity/json`, pinned at `b4a2b70402`) diverged significantly after the pin. Two verified catches must be closed before cutover:

1. **Flat-block delta regression vs `#14186`:**
   - `kixel-ai/snek`'s `rattle/moq_json/README.md` measured 10x more instructions on 1% delta reads over 1,000 objects (`583K` vs `~58K`), 3.3x on 80 routes, and 2.5x on 1,024 ints.
   - Its old `0.06x` `max_size` advantage vanished when `#14186` (`7cdbc4b082`, `rs/moq-json/src/snapshot/decoder.rs:31-35`, `rs/moq-json/src/merge.rs:12-21`) made delta sizing incremental (`O(|delta|)`).
   - Benchmark `snek`'s 4 crates side-by-side in `rs/moq-json/benches/` (`codec`, `allocations`, `table`, `window`) against `origin/main` `rs/moq-json` and determine whether an updated patcher closes the small-delta copy gap cleanly.
2. **Post-pin semantic, API, and error-path drift (9 of 10 files since `b4a2b70402`):**
   - `#14751` (`00384b518b`): atomic `Event::Checkpoint { index, records }` batch delivery (`rs/moq-json/src/window/decoder.rs:14-35`).
   - `#14763` (`7f9ad86675`): per-track subscription (`rs/moq-json/src/track.rs`) and lost window group rejoin.
   - `#13868` (`461e5e473a`): `deserialize_present` refusing `"start": null` (`rs/moq-json/src/window/op.rs:8-25`).
   - `#13733` (`c5aab39664`): single-pass merge walk (`rs/moq-json/src/merge.rs`).
   - `#13691` (`faa8aa8a47`): duplicate-key refusal in every encoder.
   - `#13683` (`e5b38ba1aa`): window resync after a frame that fails to decode.
   - `serde_path_to_error` field-path errors (`rs/moq-json/Cargo.toml:30`, `rs/moq-json/src/snapshot/decoder.rs:127`, `rs/moq-json/src/window/decoder.rs:236`).
   - Budget model mismatch: `max_block` (8x text bytes) vs shipped `max_size` (compact JSON bytes, `rs/moq-json/src/snapshot/decoder.rs:35,72,97`).

### What to benchmark and audit

1. **Side-by-side Rust benchmark (`rs/moq-json/benches/`):**
   - Compile `kixel-ai/snek`'s 4 crates via `snek rs emit` in a local spike harness and benchmark them side-by-side against `origin/main` `rs/moq-json` across `codec`, `allocations`, `table`, and `window`.
   - Measure instruction counts, allocations, and throughput on small-delta updates over large documents as well as full snapshots and window streams, and test whether an updated patcher eliminates the flat-block delta copy regression without blowing up proof complexity.
2. **Post-pin semantic, error-path, and parity audit:**
   - Quantify the concrete work and proof surface required to close all post-`b4a2b70402` drift (`#14751`, `#14763`, `#13868`, `#13733`, `#13691`, `#13683`, `serde_path_to_error`, and `max_size` vs `max_block`) without introducing any new distinct-keys-per-object limit that silently narrows accepted inputs.
   - Inventory unique `parity/json` regression vectors worth migrating into `rs/moq-json`, estimate net Rust LOC deleted, and state the proven-vs-tested trust boundary (64-bit MIR proven; `mir2rs`, `rustc`, and serde/host adapters tested).
3. **Performance bar, escalation exit, and cutover:**
   - **Measurable bar:** On `rs/moq-json/benches/` (`codec`, `allocations`, `table`, `window`), small-delta updates (1% delta over 1,000 objects, 80 routes, and 1,024 ints) must stay within `<= 1.25x` instructions of `origin/main` `rs/moq-json` (preserving `O(|delta|)` scaling from `#14186`) with zero semantic or budget regressions.
   - **Fail-closed escalation exit:** Do not loop indefinitely or land a 10x regression. If an updated Rattle patcher design cannot meet the `<= 1.25x` bar after bounded iteration, stop, record the before/after benchmark table and root-cause profile in the PR, file any needed `kixel-ai/rattle` or `kixel-ai/snek` optimization issue, and park behind a `Maintainer:` `## Waiting` decision (accept measured tradeoff vs redesign data structure vs wait for upstream compiler/codegen fix).
   - Once the bar passes, land the `rs/moq-json` cutover with measured before/after benchmark tables in the PR body, keeping public APIs and wire formats unchanged and deleting the superseded hand-written Rust modules, then delete this quest and close `#14982` (unblocking `kixel-ai/snek`'s `retire-moq-json.md`). If the snapshot and window cutovers do not both fit in one reviewable PR, land what fits, create an `[M]` quest for the rest, and move `## Closes` for `#14982` onto the last one instead of closing it here.
   - `js/json` (`@moq/json`) cutover via `snek js` (`mir2llvm` `wasm32`) is tracked in [hang-streaming-and-msf-json.md](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md).

Public API: none. Wire: none.

## Closes

- [#14982](https://github.com/moq-dev/moq/issues/14982)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the std-only `build.rs`, `release-rs.yml` materialization, and `snek rs verify-package` pipeline in `moq-dev/moq`
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - precedent Rust-first native Rattle graduation
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - parallel native Rattle sans-IO track

## Hosts

- linux - proving Rattle MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
