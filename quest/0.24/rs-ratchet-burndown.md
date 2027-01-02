# [S] Burn down surviving Rust scan.py ratchets after 0.24 Rattle cutovers

## Goal

Close [#15032](https://github.com/moq-dev/moq/issues/15032) without churning crates already scheduled for `0.24` native Rattle rewrites or extraction to `moq-dev/kuic`: replace the 3 `is_lite()` library branches in `sh/rs/version-branch.allow` with exhaustive `moq_net::Version` capability predicates (0 data rows), delete the 2 hardcoded `kio` waiter byte budgets in `rs/kio/src/waiter/test.rs:41-52` (or port to `moq-dev/kuic` if `extract-kuic-repo` landed first) so `sh/rs/size-of.allow` holds only permanent foreign ABI layouts, and prune/classify any surviving `sh/rs/{error-branch,tokio-sync}.allow` rows remaining after `0.24`'s native Rattle cutovers and `extract-kuic-repo` land.

Non-goals: refactoring hand-written Rust internals in crates scheduled for `0.24` native Rattle rewrites (`rattle-mux`, `rattle-media`, `rattle-gateways`, `rattle-relay-and-client-cores`, `rattle-kixel-push`, `moq-auth-rattle`) or extraction to `moq-dev/kuic` (`kio`, `kuic`, `kongest`, `qmux`) before those cutovers land; removing `pub fn moq_net::Version::is_lite(&self)`.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ collapse the former 6-file `quest/0.24/rs-ratchet-burndown/` epic into this single `[S]` post-cutover cleanup quest once the repository committed to the full zero-Rust Rattle/snek exit (`#15203`, `VISION.md`), avoiding throwaway Rust refactors across `moq-mux`, `moq-hls`, `moq-webrtc`, `moq-srt`, `moq-rtsp`, `moq-transcode`, `moq-video`, `moq-audio`, `moq-watch`, `moq-relay`, and `moq-tokio` (rejected: keeping all 5 Rust-burndown children churning crates being rewritten in the same `0.24` milestone).

### Steps

1. **Burn `sh/rs/version-branch.allow` to 0 data rows:**
   - Add exhaustive `moq_net::Version` capability predicates (`needs_records()`, relay-handoff capability) keeping `pub fn Version::is_lite(&self)` public, and replace any surviving `is_lite()` calls in `rs/moq-relay/src/{cluster/beside.rs,websocket.rs}` and `rs/moq-tokio/src/websocket.rs` (if still present).
2. **Burn `sh/rs/size-of.allow` debt to 0:**
   - If `rs/kio/src/waiter/test.rs` is still in-tree, delete `the_list_stays_small` (`WaiterList <= 56` and `Channel<()> <= 200 + ...`); if `extract-kuic-repo` already moved `rs/kio`, verify `sh/rs/size-of.allow` holds only permanent foreign C/kernel ABI rows and file/port the cleanup in `moq-dev/kuic` if still needed.
3. **Sweep surviving `sh/rs/{error-branch,tokio-sync}.allow` rows:**
   - Re-run `python3 sh/rs/scan.py --write` after `0.24`'s Rattle cutovers and `extract-kuic-repo` land.
   - Replace any remaining `debt:` error-variant branches in surviving thin Rust adapters (`rs/moq-auth/src/{client,key}.rs`, surviving `rs/moq-net/src/auth*`, thin `rs/moq-tokio`/`rs/moq-ffi` edges) with typed outcomes.
   - Update `RATCHETS["tokio-sync"].header` in `sh/rs/scan.py` with all five boundary prefixes (`edge:`, `os-thread:`, `retiring:`, `primitive:`, `debt:`), leaving zero `predates this list:` rows. Never relabel genuine stateful library coordination as a permanent boundary: migrate any surviving core `debt:` coordination (such as `rs/moq-auth/src/client.rs:651` and `rs/moq-auth/src/guard.rs:404, 456` that remain hand-written after `moq-auth-rattle/rs-cutover.md`) onto `kio` with deterministic `#[kio::test]` wakeup, cancellation, and ordering checks (running under `KIO_LOCK_ORDER=1`).
4. **Verify:** Run `python3 sh/rs/scan.py`, `python3 sh/rs/scan.test.py`, `just rs check`, and `just ci`.

Public API: additive `moq_net::Version` capability predicate(s) (`Version::is_lite()` remains public). Wire: none.

## Required

- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - removes `kio`/`kuic`/`qmux` from this workspace before burning down surviving ratchets
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - replaces `rs/moq-auth/src/error.rs` while leaving `client.rs`/`guard.rs`/`key.rs` for this sweep
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - replaces `rs/kixel-net/src/link/*`
- [Rewrite moq-mux, hang, moq-msf, moq-json (JS), and moq-stats cores in native Rattle](/quest/0.24/rattle-mux/README.md) - replaces hand-written Rust mux/hang/json/stats cores
- [Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle](/quest/0.24/rattle-media/README.md) - replaces hand-written Rust media/watch/transcode cores
- [Rewrite relay orchestration, client reconnect/dialer, shaper, bench, and CLI cores in native Rattle](/quest/0.24/rattle-relay-and-client-cores/README.md) - replaces hand-written Rust relay/tokio/cli cores
- [Rewrite archive, HLS, WebRTC, RTMP, RTSP, and SRT gateway cores in native Rattle](/quest/0.24/rattle-gateways/README.md) - replaces hand-written Rust gateway cores

## Closes

- [#15032](https://github.com/moq-dev/moq/issues/15032)
