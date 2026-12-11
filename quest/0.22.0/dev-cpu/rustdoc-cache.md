# [M] Reuse passing cargo doc verdicts by content digest

## Goal

Stop `check rs` from re-running `cargo doc --locked --no-deps` (83-131s wall per `check rs` run under `CI_STRICT`, bypassing `mbx` on all 42-43 `rustdoc` invocations, per the 2026-12-10 audit) for crates whose sources and dependency interfaces are unchanged since their last green `rustdoc` pass, without skipping crates through line-content heuristics or missing a broken intra-doc link.

Non-goals: narrowing which crates `sh/rs/select.sh` selects (owned by [structured-lockfile-select](/quest/0.22.0/dev-cpu/structured-lockfile-select.md)); the shared-incremental download during `cargo doc` (removed by [moq-dev/moq#11310](https://github.com/moq-dev/moq/pull/11310)).

## Plan

Split from the diff-scoped lints quest ([moq-dev/moq#11305](https://github.com/moq-dev/moq/pull/11305)), which landed the lint, Markdown, and tooling-test scoping.

- Keep `sh/rs/select.sh`'s exact selected crate closure for `cargo doc`, so private-item renames referenced by `///` intra-doc links and transitive re-export links (such as `moq-tokio` linking `kixel-net` through `moq-net`'s `pub use`) are never missed.
- Cache passing per-crate verdicts by a digest of the crate's sources (including the `include_str!`/`#[path]` inputs `sh/rs/reads.sh` lists), `Cargo.toml`, `Cargo.lock`, `[workspace.lints]`, `RUSTDOCFLAGS`, `rustdoc -vV`, the feature set Cargo unifies across the invocation's `--package` arguments, and its transitive dependencies' digests, stored outside `target/` so `sh/clean.sh` and runner cleanup keep it.
- Soundness concerns raised by `quest advise` on 2026-12-10: `check:rs` runs before `test:rs`, so dependency `rmeta` files are not fresh when `cargo doc` runs; feature unification makes a per-crate key depend on its co-selected crates; and hub-crate PRs change every dependent's transitive digest, so hits come mostly from leaf PRs that already select one or two crates.
- Record before/after CPU-s and wall-s on a warm Rust leaf edit and a hub edit.

Public API: none. Wire: none.

## Waiting

- Maintainer: Build the cargo doc verdict cache now, or re-measure `cargo doc` after its main costs land elsewhere? `quest advise` found the digest cache hard to make sound (stale `rmeta` before `test:rs`, feature unification across `--package`, external `include_str!` inputs) and expects few hits, while [moq-dev/moq#11310](https://github.com/moq-dev/moq/pull/11310) removes the 7.0 GiB incremental download during `cargo doc` and structured-lockfile-select stops lockfile PRs from documenting all 43 crates.
  - Re-measure first (Recommended) - park this until those two land, then build only if `cargo doc` still costs over ~30s on typical PRs, possibly upstream in `mbx` or `quest test` caching
  - Build it now - saves `rustdoc` time sooner on leaf-crate PRs at the cost of a custom cache with the soundness risks above
  - Drop it - accept the remaining `cargo doc` cost

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - may host per-task caching instead
