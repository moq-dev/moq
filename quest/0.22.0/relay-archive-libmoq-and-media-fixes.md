# [M] Fix relay HTTP/listener/cluster races, archive Summary::read validation, libmoq finish ordering, and media/transcode polish

## Goal

Fix verified correctness, locking, validation, and observability bugs from [#15171](https://github.com/moq-dev/moq/pull/15171), [#15174](https://github.com/moq-dev/moq/pull/15174), [#15183](https://github.com/moq-dev/moq/pull/15183), [#15189](https://github.com/moq-dev/moq/pull/15189), [#15190](https://github.com/moq-dev/moq/pull/15190), [#15193](https://github.com/moq-dev/moq/pull/15193), and [#15231](https://github.com/moq-dev/moq/pull/15231): `moq-archive` `Summary::read` missing `run.contains(&first)` (and blanket fuzz ignore), `libmoq` `moq_audio_encoder_finish` writing `discard_padding` before fallible `audio.keep()`, `moq-relay` HTTP/1.1 chunked+pipelined shutdown race, `dialers`-lock TLS/socket I/O, and dead `listen.{version,timeout}` acceptance when `listen.enabled = false`, plus `moq-transcode` fetch error logging and `catalog` `>`/`>=` boundary, `moq-hls` dead code/`wait()` filter, `moq-mux` double `Av1c` decode, and `moq-audio` late-suppression `concealed == 0` regression coverage (verified with a negative control).

Non-goals: breaking `moq-auth` `Denial::Expired` public enum (tracked in [auth-denial-expired-option-root.md](/quest/0.23/auth-denial-expired-option-root.md)); rewriting `listener/idle.rs` or `moq-webrtc` reqwest pools beyond fixing verified races; changing wire formats or breaking public APIs.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ fix all verified non-breaking relay, archive, FFI, transcode, HLS, mux, and audio regressions/polish from the 2027-01-02 audit in one `0.22.0` quest.

### Verified bugs and polish to fix

1. **`rs/moq-archive` `Summary::read` skip-run validation & fuzz oracle ([#15174](https://github.com/moq-dev/moq/pull/15174)):**
   - **`rs/moq-archive/src/layout/summary.rs:31-32, 98-106`:** `Summary::read` checks `if run.end > last || (frame_start > 0 && run.start <= first)` and omits `run.contains(&first)`. When `entries >= 2` and `frame_start == 0` (e.g. `entries = [5, 10]`, `skips = [4..6]` or `[5..6]`), `Table::validate` rejects with `Error::Sequence` while `Summary::read` accepts it, contradicting its own doc comment. Reject `run.contains(&first)` (matching `Table::validate`), tighten `rs/moq-archive/src/fuzz.rs:85` so `(Ok(_), Err(Error::Sequence))` is accepted ONLY when a skip run overlaps a strictly interior entry (never `first` or `last`), and add a deterministic unit regression test.
   - **`rs/moq-archive/src/producer/resume.rs:284`:** Clarify the local `Finisher::finish()` interruption error so it does not misleadingly report `"object store: finish interrupted resume..."`.
2. **`rs/libmoq` write-before-fallible-step ([#15183](https://github.com/moq-dev/moq/pull/15183)):**
   - **`rs/libmoq/src/encoder.rs:313-315`:** Call `let count = audio.keep(finish.into_packets())?;` *before* `unsafe { discard_padding.write(finish.discard_padding() as u64) }` so a failed call never mutates `discard_padding`. Make `ffi::out_ptr` safe (or encapsulate `write_out<T>`) and expand `out_param.rs` poisoned-storage success coverage to the remaining 7 entrypoints.
3. **`rs/moq-relay` & `rs/moq-tokio` shutdown, lock-contention, and headless-listener fixes ([#15189](https://github.com/moq-dev/moq/pull/15189), [#15231](https://github.com/moq-dev/moq/pull/15231)):**
   - **`rs/moq-relay/src/listener/idle.rs:108, 264-267, 328-337, 617-623, 664-671`:** Fix the chunked-body + pipelined-request shutdown race (where `body_left = None` suppresses `activity.reading` while hyper reads both `0\r\n\r\n` and a pipelined request in one 8 KiB `poll_read`), handle unread rejected `Content-Length` bodies cleanly, and ensure a connection whose TLS handshake completes right as shutdown starts and sends zero HTTP bytes does not stall drain for the full idle timeout.
   - **`rs/moq-relay/src/cluster/remote.rs:761-766`:** Move `self.peer_config(false, None)?.init()?` (disk TLS PEM read + UDP socket bind) outside `self.shared.dialers.lock()` so concurrent peer dials/closes are not stalled on blocking I/O.
   - **`rs/moq-relay/src/relay.rs:221-224` & `rs/moq-tokio/src/listen.rs:274-283`:** Determine at the relay layer across *all* enabled listeners whether `listen.version` or `listen.timeout` has an active consumer: WebSocket-only relays (`rs/moq-relay/src/web.rs:257`, `websocket.rs:62`) legitimately consume `listen.version` when `listen.enabled = false` and `cluster.listen` is unset, and internal-only HTTP listeners (`relay.rs:493`) legitimately consume `listen.timeout`. Reject `listen.version` or `listen.timeout` fail-closed only when *no* enabled listener (public, cluster, WebSocket/web, or internal HTTP) consumes it, and add a helper `client::Config::validate()` in `rs/moq-tokio` so `rs/moq-relay/src/cluster/start.rs:311-334` stops hand-duplicating client validation.
4. **`rs/moq-transcode`, `rs/moq-hls`, `rs/moq-mux`, and `rs/moq-audio` fixes ([#15171](https://github.com/moq-dev/moq/pull/15171), [#15190](https://github.com/moq-dev/moq/pull/15190), [#15193](https://github.com/moq-dev/moq/pull/15193)):**
   - **`rs/moq-transcode/src/rung.rs:738-740, 834-840` & `src/tests.rs`:** Log the underlying codec error in `rung::fetch()` *before* refusing/aborting the group (closing the log-after-refuse race), capture `moq_video` + `moq_transcode` logs in hardware tests (instead of crate-only `#[tracing_test::traced_test]`), cover `live_multi_rung_jetson` and `vaapi_gpu.rs`, and avoid paused-clock timeout races in `await_timed`.
   - **`rs/moq-transcode/src/catalog.rs:175, 629, 654-658`:** Align `holds()` (`>`) and `resolve_configured()` (`>=`) on exact bitrate ties, and hoist `Cap::new` out of the per-rung inner loop.
   - **`rs/moq-hls/src/export/renditions.rs:948-968, 1139-1141, 1172-1174, 1207-1209`:** Delete the 3 unreachable `if let Some(rendition) = current.renditions.get(&key)` blocks inside `skip_windowed` branches, and apply `master::is_path_segment(name)` filtering in `wait()` to match `sync()`.
   - **`rs/moq-mux/src/container/mkv/import.rs:1805-1817`:** Avoid decoding `av1c_data` twice by extracting a helper taking `&mp4_atom::Av1c` in `rs/moq-mux/src/codec/av1.rs`.
   - **`rs/moq-audio/src/decode/consumer/tests.rs`:** Add a unit test asserting `stats.concealed == 0` on the late-suppression path at `decode/consumer.rs:1032-1035` (keep `hang::echo::Rendition` schema unchanged here; propagating concealed counts over feedback wire/schema belongs in a separate Rust/JS/draft change).

### Verification

- Add deterministic regression tests (failing without the fix) for `Summary::read` skip-run on `first`, `moq_audio_encoder_finish` error path, `idle.rs` chunked+pipelined shutdown and shutdown-admitted idle drain, `listen.enabled = false` accepting WebSocket-only `listen.version` and internal-HTTP `listen.timeout` while rejecting genuinely unused `listen.version`/`listen.timeout`, `moq-transcode` `holds()`/`resolve_configured()` tie and log-before-refuse, `moq-hls` `wait()` path-segment filtering, and `moq-audio` late-suppression `concealed == 0`.
- Run `just rs fast moq-archive`, `just rs fast libmoq`, `just rs fast moq-relay`, `just rs fast moq-tokio`, `just rs fast moq-transcode`, `just rs fast moq-hls`, `just rs fast moq-mux`, `just rs fast moq-audio`, `just test interop --changed origin/main`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Make Denial::Expired::root optional in moq-auth](/quest/0.23/auth-denial-expired-option-root.md) - breaking companion cleanup from `#15189`
- [#15171](https://github.com/moq-dev/moq/pull/15171), [#15174](https://github.com/moq-dev/moq/pull/15174), [#15183](https://github.com/moq-dev/moq/pull/15183), [#15189](https://github.com/moq-dev/moq/pull/15189), [#15190](https://github.com/moq-dev/moq/pull/15190), [#15193](https://github.com/moq-dev/moq/pull/15193), [#15231](https://github.com/moq-dev/moq/pull/15231) - source PRs audited
