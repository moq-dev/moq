The `/rs` Cargo workspace (`just rs <recipe>`).

- `moq-cli` builds the `moq` binary and owns the CLI surface for gateway crates.
- `moq-tokio` and `moq-uring` hold runtime plumbing only (dialing, reconnect loops); shared logic belongs in `moq-net`.
- A change spanning another repository (such as moq-dev/kodecs) lands there first, then this workspace bumps to the published version; `just check` rejects tracked `[patch]` or `.cargo/config.toml` `paths` overrides (use an untracked `cargo --config 'patch.crates-io.<crate>.path="..."'`).
- A `Producer` writes and any number of `Consumer`s read via `kio` (last drop closes: cleanly once finished, as dropped otherwise; a group's `abort()` gives it up with `Cancel`). A consumer never keeps its producer or parent alive; a parked clone keeping something alive is a bug.
- A track dropped unfinished ends its readers with `Dropped` (or `Unroutable` once its broadcast closed) by design, and a group left open by that teardown reads `Dropped` too; otherwise group/frame consumers seeing `Dropped` is a bug (find the unfinished producer drop). Lifecycle watchers like `track::Demand` return `Dropped` after `close()` by design.
- New async logic is `poll_*(&kio::Waiter) -> Poll<...>` with `#[cfg_attr(feature = "async", kio::wrapper)]`. Use `#[kio::machine]` for fixed-order multi-wait polls; hand-write waits in loops/branches. Libraries use `kio`, not `tokio::spawn`, `select!`, or `tokio::sync`.
- Flushing, cutting, and expiry advance on `max(wall clock, pts)` through a timer (peer timestamps are untrusted and sparse tracks may stall).
- Apply `#[non_exhaustive]` to returned event/item types (including struct variants) and extensible enums/configs. Renamed CLI flags/env vars stay as hidden args via `deprecated()` into `moq_tokio::cli::Deprecated`.
- A SLOW nextest test is a bug to fix, not a threshold to raise.
- `kio`'s `src/log.rs` and `moq-net`'s `src/model/time.rs` and `src/lite/group.rs` carry Verus proofs that only nightly checks: read `rs/kio/verify/README.md` before editing them.
