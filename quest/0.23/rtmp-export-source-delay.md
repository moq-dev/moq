# [S] Unify moq-rtmp export delay, Publish::forward, and Server::bind

## Goal

Clean up `moq-rtmp`'s `0.23.0` public API in one pass:

1. Align `moq_rtmp::Push::delay` and `moq_rtmp::Export::delay` with source-sized automatic delay (`Option<Duration>` or the shared `moq-mux` exporter `Delay` enum from [mux-exporter-delay-and-ts-cleanup](/quest/0.23/mux-exporter-delay-and-ts-cleanup.md)) so omitting `--delay` on RTMP export waits as long as the source catalog declares (500 ms margin plus catalog `max(delay + jitter)`), matching TS/FLV/MKV exports.
2. Merge `Publish::forward` and `Publish::forward_with` into one method, and unify `Server::bind(addr, Config)` (eliminating split bind/config entry points).

## Plan

Decided 2026-12-22 (`0.22` audit) and expanded 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ combine the `Push`/`Export` delay change with merging `Publish::{forward, forward_with}` and unifying `Server::bind(addr, Config)` into one `moq-rtmp` `0.23.0` breaking PR.

Steps:

- Change `moq_rtmp::Push::delay` and `moq_rtmp::Export::delay` to default to source-sized auto delay (using `Option<Duration>` or the shared `moq-mux` exporter `Delay` enum if already landed), and update `rtmp::ExportArgs` (`rs/moq-cli/src/rtmp.rs`) to pass optional `--delay` on `--connect` and `--listen`.
- Merge `Publish::forward` and `Publish::forward_with` into a single cohesive `Publish::forward` signature.
- Unify `Server::bind(addr, Config)` (removing duplicate constructor/bind variants).
- Add integration tests covering bursty 2 s fMP4/HLS sources exporting over RTMP with `--delay` omitted and failing clearly with an explicit short `--delay`.
- Mark the PR title with `!`, document every breaking change under `## Impact` for `MIGRATE.md`, and run `just check` and `just api-diff`.

Public API: breaking in `moq-rtmp` (`Push::delay` / `Export::delay`, merged `Publish::forward`, unified `Server::bind(addr, Config)`). Wire: none.

## Related

- [Unify moq-mux exporter delay enum and clean up duplicate TS module paths](/quest/0.23/mux-exporter-delay-and-ts-cleanup.md) - sibling `0.23` exporter delay enum unification
- [#12942](https://github.com/moq-dev/moq/issues/12942) - original tracking issue, closed for TS, FLV and MKV
