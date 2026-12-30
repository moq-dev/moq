# [M] Spike: evaluate rattle/moq_json graduation for rs/moq-json

## Goal

Deliver a measured Rust-only keep/drop verdict on graduating `kixel-ai/snek`'s existing proven 4-crate `rattle/moq_json{,_doc,_patch,_window}` (plus `json/` wrapper and `parity/json` vectors) into `rs/moq-json`, specifically benchmarking flat-block delta copy cost against post-`#14186` `rs/moq-json`'s incremental `O(|delta|)` sizing and auditing post-pin semantic and error-path gaps before committing to a cutover or closing `#14982` No-Go. On a clear **keep** verdict, cut `rs/moq-json` internals over directly without breaking public APIs.

Non-goals: cutting shipped `js/json` over; evaluating `js/json` via `mir2llvm -> wasm32` (decoupled as a deferred follow-up; `snek js` replaced the earlier WasmGC path); tackling `hang` catalog or container wire framing here; changing published Rust or JS public APIs or JSON-track wire formats (`version.json` `phase = "additive"`).

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit):

- ✅ Plan as a time-boxed keep/drop evaluation spike in `0.23.x` narrowed to `moq-json` ahead of `hang` (rejected: full cutover epic immediately; holding in `0.24`; combining `moq-json` and `hang`).

Updated 2026-12-29 (maintainer, `/quest-import` of [#14982](https://github.com/moq-dev/moq/issues/14982)):

- ✅ Fold `#14982` into this `[M]` spike evaluating `kixel-ai/snek`'s existing 4 proven crates (`rattle/moq_json{,_doc,_patch,_window}`, `json/`, `parity/json`) instead of writing a clean-room prototype from scratch, scoped to a Rust-only keep/drop verdict decoupled from `js/json` (rejected: closing `#14982` No-Go immediately without side-by-side post-`#14186` measurements; skipping the spike for a direct `[L]` cutover epic).

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):

- ✅ When the evaluation meets its proof, parity, and throughput bar with zero public API break, land the internal cutover and delete the superseded hand-written code directly in this PR rather than discarding working code and filing a duplicate cutover issue (rejected: forbidding prototype merges and forcing a throwaway verdict-only PR).

### Verified baseline and two catches driving the evaluation

`rs/moq-json` (~9.9k total LOC across `diff`, `merge`, `strict`, `snapshot`, `window`, `stream`, `track`) and `kixel-ai/snek`'s frozen shadow crates (`rattle/moq_json{,_doc,_patch,_window}`, `generated/moq_json`, `json/`, and `parity/json`, pinned at `b4a2b70402`) diverged significantly after the pin. Two verified catches determine whether graduating `snek`'s crates is a net win:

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
3. **Keep/drop verdict and closeout ownership rule:**
   - Record a clear Rust-only **keep** or **drop (No-Go)** verdict with measured benchmark tables in the PR body.
   - On a **drop (No-Go)** verdict: land no prototype code, delete this quest, and close `#14982` No-Go so `kixel-ai/snek` can retire `rattle/moq_json*`, `generated/moq_json`, `json/`, and `parity/json` (`quest/m14/retire-wave1/retire-moq-json.md`).
   - On a **keep** verdict: land the `rs/moq-json` cutover directly in this PR, keeping public APIs and wire formats unchanged and deleting the superseded hand-written modules, then delete this quest and close `#14982`. If the snapshot and window cutovers do not both fit in one reviewable PR, land what fits, create `[M]` quests for the rest, and move `## Closes` for `#14982` onto the last one instead of closing it here.
   - On a **keep** verdict, also file a separate follow-up issue for `js/json` (`mir2llvm -> wasm32`).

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
