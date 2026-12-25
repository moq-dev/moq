# [M] Add sh/docs-links.py, fix stale crate/site docs, split kuic FORK.md, and retire stale .github/ audits

## Goal

Fix all verified dead links, missing crates in `doc/setup/repository.md`, duplicated flag/file-tree tables, and stale version/polyfill references across `doc/` and crate READMEs; split `rs/kuic/README.md`'s ~95 KB carried-changes changelog into `rs/kuic/FORK.md`; move `.github/release-perf.md` to `bench/history/release-perf.md` and retire the three point-in-time `.github/` audit logs; and add a fast `sh/docs-links.py` check in `just check` / `just ci` so broken local links/paths and undocumented workspace packages fail before landing.

Non-goals: pruning external PyPI/crates.io API overviews in `py/moq-rs/README.md` or `rs/libmoq/README.md`; checking external HTTP URLs (avoid network flakiness in `just check`); touching `doc/lib/js/index.md:64` (owned by [agent/js](/quest/0.23/agent/js.md)) or `infra/README.md:69` (owned by [retire-dart-publishing](/quest/0.22.0/retire-dart-publishing.md)); or duplicating `cite.rs` flag-table tests for `moq-shaper`/`moq-bench` (delete the duplicated tables instead).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` text-debt audit): ✅ add `sh/docs-links.py` (relative links + backtick repo paths + `doc/setup/repository.md` crate/package coverage), delete duplicated flag/file-tree tables in `rs/moq-shaper/README.md`, `rs/moq-bench/README.md`, and `rs/moq-ffi/README.md` instead of writing `cite.rs` tests for them, split `rs/kuic/README.md` carried changes into `rs/kuic/FORK.md`, retire stale `.github/` audit snapshots while preserving external PyPI/crates.io API overviews in `py/moq-rs/README.md` and `rs/libmoq/README.md` (rejected: wiring `moq-shaper`/`moq-bench` flag tables into `cite.rs`; pruning `py/moq-rs/README.md` and `rs/libmoq/README.md` API sections; leaving `rs/kuic/README.md` and `.github/*audit*.md` untouched).

Steps:

1. **Fix concrete stale/broken docs and delete duplicated tables**:
   - `doc/setup/repository.md`: add the missing non-internal Rust crates (`rs/kuic`, `rs/kuic-sock`, `rs/moq-uring`, `rs/moq-stats`, `rs/moq-gst`, `rs/moq-msf`, `rs/moq-shaper`, `rs/qmux`, `rs/moq-bench`, `rs/moq-boy`, `rs/xtask`) and JS packages (`js/qmux`, `js/msf`, `js/libav`, `js/stats`).
   - Delete duplicated flag/directory tables and link to `--help` / source: `rs/moq-ffi/README.md:36-46` (stale 7-of-25 file tree), `rs/moq-shaper/README.md:26-44` (hand-written flag table), and `rs/moq-bench/README.md:103-127` (`### Key flags` list).
   - Fix dead/contradictory refs: `doc/lib/js/net.md:48` (`./clock` -> `/lib/js/clock`), `doc/lib/js/watch.md:60` (note `echo` deprecation / `feedback` replacement in 0.23), `js/net/README.md:41-55` (replace `@fails-components/webtransport` with `@moq/web-transport`, matching `doc/lib/js/index.md:64`), `py/moq-rs/README.md:135` + `js/qmux/README.md:52-53` + `js/watch/README.md:68` (bump example version strings to `moq-lite-07`), and `rs/hang/README.md:19` (`We most of the implement` typo).
2. **Split `rs/kuic/README.md` fork ledger to `rs/kuic/FORK.md`**:
   - Move `### Carried changes` (L59-206, ~95 KB) into `rs/kuic/FORK.md` and link it from `rs/kuic/README.md`'s `## Upstream` section so `rs/kuic/README.md` stays ~15 KB and retains `Upstream`, `Invariant checks`, `Routes`, `Multipath`, `ACK frequency`, and `Advisory triage` (preserving `#invariant-checks` and `Advisory triage` links).
   - Update pointers that refer specifically to carried changes (`rs/kuic/AGENTS.md:1`, `CONTRIBUTING.md:90-92`, `rs/kongest/README.md:11`, `rs/kuic-sock/README.md:34`, `rs/kuic-sock/src/udp/mod.rs:4`, `bench/cc-sim/README.md:51`, `test/quic-interop/cases.toml:40-47`, `quest/0.24/vendor-sync/quinn.md:8`, `quest/0.24/audit-deps.md:18`, `quest/0.23/quic-multipath/README.md:59`, `quest/0.23/embedder-slots/cid-generator.md:82`).
3. **Retire point-in-time `.github/` audits and move living `release-perf.md`**:
   - Delete `.github/btree-build-audit.md`, `.github/ci-selection-audit.md`, and `.github/relay-cpu-bisect.md` (already preserved in git/PR history), replacing every remaining reference with commit-pinned GitHub blob URLs (matching how those audits already link their `.json` evidence): `quest/0.24/audit-cost.md:55`, `quest/0.24/relay-fast-path/README.md:11`, and `.github/release-perf.md:801,832` (in the moved `bench/history/release-perf.md` below, preserving both section anchors).
   - Move the living release-perf log `.github/release-perf.md` to `bench/history/release-perf.md` and update its four quest references (`quest/0.24/audit-perf.md:26`, `quest/0.24/cycle-cut.md:19,82`, `quest/0.24/relay-fast-path/README.md:11`, `quest/0.24/relay-fast-path/spmc-fanout.md:35`).
4. **Add `sh/docs-links.py` and `sh/docs-links.test.py`**:
   - Check every relative Markdown link and non-glob repo-relative backtick path in root governance docs (`AGENTS.md`, `CONTRIBUTING.md`, `REVIEW.md`, `RELEASE.md`, `RISK.md`, `README.md`), all nested `AGENTS.md` files, and `doc/` (excluding generated VitePress routes `/draft/`, `/lib/js/api/`, `/lib/py/api/`, `/llms*`).
   - Check that every `rs/*/Cargo.toml` crate and `js/*/package.json` package outside an explicit documented internal allowlist (`workspace-hack`, `test-env`, `moq-net-tests`, `moq-interop`, `moq-android-test`, `uniffi-bindgen`, `js/common`) appears in `doc/setup/repository.md`, expanding brace lists such as `rs/moq-{rtmp,srt,webrtc,rtsp,hls}` when collecting covered paths.
   - Wire `sh/docs-links.py` into `sh/dispatch.sh` (running on doc/manifest/governance changes), `quest.toml`, and `sh/gh/test.txt`, and verify `python3 sh/docs-links.test.py`, `python3 sh/quest-tasks.test.py`, `quest check`, and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Trim root and nested AGENTS.md, REVIEW.md, RELEASE.md, and CONTRIBUTING.md](/quest/0.22.x/agent-prose/trim-instructions.md) - parallel governance prose trim
- [Repository layout, tooling, and boundary cleanup](/quest/0.24/repo-layout/README.md) - subsequent `sdk/` directory layout cleanup
