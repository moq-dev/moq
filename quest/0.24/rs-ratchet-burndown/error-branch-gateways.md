# [M] Replace error-variant control flow with typed outcomes in gateway and transcode crates

## Goal

Eliminate all 10 surviving `debt:` files (36 baseline hits on `origin/main` `19fc2e9e`) in `sh/rs/error-branch.allow` across `rs/moq-srt`, `rs/moq-rtsp`, `rs/moq-webrtc`, `rs/moq-transcode`, and `rs/moq-gst` (updating cross-crate caller `rs/moq-cli/src/rtsp.rs` alongside `rs/moq-rtsp`), replacing error-variant control flow with typed outcomes and proving handshake, reconnect/retry, absent-broadcast, skipped-group, and GStreamer pad/session behavior with explicit regression tests.

Non-goals:
- Modifying gateway wire protocols or CLI flags, or breaking published gateway error APIs while `version.json` is in `additive` phase (deleting `moq_rtsp::Error::is_final` happens in `0.24` `phase = "breaking"`, or deprecating it if executed in `additive`).
- Touching legitimate `edge:` or `api:` boundary mappings exempted in `sh/rs/scan.py` (such as WHIP/WHEP HTTP status mappings in `rs/moq-webrtc/src/server/{whep,whip}.rs` or channel `api:` checks in `rs/moq-transcode/src/feed.rs` and `rs/moq-webrtc/src/ice/wire.rs`).

## Plan

Re-verify exact file paths and hit counts against `sh/rs/error-branch.allow` on `main` after `0.23` (`cutover-rs.md` updates `moq-net` callers across gateways and transcode). Follow the typed-outcome pattern in `rs/moq-hls/src/import.rs:127-180`.

### 1. `rs/moq-srt` (3 files, 10 hits)

- `rs/moq-srt/src/srt.rs` (1: `AcceptError::Refused(reason)` at line `629`), `rs/moq-srt/src/ts.rs` (1: `moq_net::Error::Closed` at line `354`), `rs/moq-srt/src/ts/join.rs` (8: `Closed`, `moq_mux::Error::Moq` / `hang::Error::Moq`, `StreamError::NotFound | Unroutable`, `Error::Remote(_)` at lines `72`, `103`, `113`, `115`).
- Return a typed handshake decision (`AcceptOutcome::{Accepted, Refused(reason), Failed(err)}`) in `srt.rs` so handshake rejection sends the refusal answer without matching `AcceptError`.
- Consume additive public typed outcomes from post-`cutover-rs` `moq-net` / `moq-mux` handles (adding any missing additive follow/probe outcome method on `moq-net` or `moq-mux` where `cutover-rs.md` does not already provide it) so `ts.rs` and `ts/join.rs` produce `Verdict::{Live, Absent, Failed}` and `Ok(None)` on closed origins without matching `moq_net::Error` or unwrapping `moq_mux::Error` / `hang::Error`.
- **Regression tests:** refused SRT handshake returns the expected refusal code; uncataloged absent/unroutable broadcast resolves as `Verdict::Absent` while post-catalog or remote errors resolve as `Verdict::Failed`; closed broadcast ends cleanly with `Ok(None)`.

### 2. `rs/moq-rtsp` (1 file, 7 hits) + `rs/moq-cli/src/rtsp.rs`

- `rs/moq-rtsp/src/error.rs` (7: `pub fn Error::is_final(&self)` at lines `44-45` matching `InvalidUrl | Unauthorized | NoSupportedStream` vs `Moq | Mux | Rtsp | Stalled`). Its caller is the RTSP reconnect loop `connect_import` in `rs/moq-cli/src/rtsp.rs:48` (`Err(Failure::Session(err)) if !err.is_final()`).
- Expose an **additive public typed outcome** on `moq-rtsp` (e.g. `pub enum PullOutcome { Ended(End, Finished), Retry(Error), Final(Error) }` returned by `Client::pull_outcome`, decided at the failure origin: URL validation, `401`/`403` auth rejection, unsupported SDP tracks, vs transient RTSP/stall/mux/MoQ errors), and update `rs/moq-cli/src/rtsp.rs` (`connect_import` and `run`) to branch on `PullOutcome` instead of calling `err.is_final()`.
- For `pub fn moq_rtsp::Error::is_final(&self)`: in `0.24`'s `phase = "breaking"` (per [cycle-cut.md](/quest/0.24/cycle-cut.md)), delete `Error::is_final(&self)` outright (marking the PR title `!` and documenting the replacement in `## Impact`, burning `rs/moq-rtsp/src/error.rs` to 0); if executed during `phase = "additive"`, keep `#[deprecated]` `Error::is_final(&self)` for `remove-deprecated-apis.md` with zero in-repo callers.
- **Regression tests:** `moq-cli` retry loop and `moq-rtsp` unit tests prove `InvalidUrl`, `401`/`403` `Unauthorized`, and `NoSupportedStream` produce `PullOutcome::Final` and abort immediately, while `Stalled`, transient `Rtsp`, `Mux`, and `Moq` failures produce `PullOutcome::Retry` and reconnect with backoff.

### 3. `rs/moq-webrtc` (2 files, 9 hits)

- `rs/moq-webrtc/src/ice/agent.rs` (1: `Phase::Establishing` + `str0m::RtcError::Dtls(_)` treated as timeout at line `80`), `rs/moq-webrtc/src/session.rs` (8: matching `ice::Error::{Closed, Timeout, Full, Rtc, Socket}` at lines `266-274` and `Error::{IceTimeout, SessionLimit}` at lines `913-915`).
- In `ice/agent.rs`, return a typed ICE step/termination outcome (`IceEnd::{Closed, Timeout, Full, Failed(Error)}`) directly from the `str0m` boundary (marking the single third-party `str0m::RtcError::Dtls` inspection with `sh/rs/scan.py`'s inline `api` boundary marker if `str0m` exposes no non-error predicate for pre-connect DTLS failure).
- In `session.rs`, drive egress-close handling, return value mapping, and end-of-session logging from the typed `SessionEnd` outcome rather than converting `ice::Error` variants to `Error` and re-matching `Error` variants at the session wrapper.
- **Regression tests:** DTLS failure during `Phase::Establishing` surfaces as `IceTimeout`; egress-only clean close returns `Ok(())` while ingress/peer loss returns an error; `IceTimeout` and `SessionLimit` preserve exact return errors and log behavior.

### 4. `rs/moq-transcode` (2 files, 5 hits)

- `rs/moq-transcode/src/pipeline.rs` (1: `Err(Error::NoSource) => Ok(None)` at line `54`), `rs/moq-transcode/src/rung.rs` (4: `StreamError::NotFound | Skip` and `Error::Skipped => Ok(None)` at lines `856-857`).
- Return `Result<Option<_>>` directly from internal source lookup in `pipeline.rs`, and use post-`cutover-rs` `moq-net` group-fetch outcomes (or add an additive `try_fetch_group` returning `Result<Option<_>>` on `moq_net::track::Consumer` if `cutover-rs.md` does not already provide one) in `rung.rs` instead of matching `NotFound`/`Skip`/`Skipped`.
- **Regression tests:** missing source returns `Ok(None)` without failing the pipeline; skipped/not-found groups return `Ok(None)` so the ladder continues cleanly while real transport or codec errors propagate.

### 5. `rs/moq-gst` (2 files, 5 hits)

- `rs/moq-gst/src/sink/pad.rs` (2: `MissingKeyframe`, `TimestampRewind` at lines `134-135`), `rs/moq-gst/src/source/imp.rs` (3: `moq_net::Error::Closed` at line `922`, `moq_mux::Error::Moq` at line `1084`, `gst::FlowError::NotNegotiated` at line `1932`).
- **`moq-mux` -> `moq-gst` (`sink/pad.rs`):** expose an additive public typed decode outcome on `moq-mux`'s track importer (e.g. `DecodeOutcome::{Written, AwaitingKeyframe, TimestampRewind}`) so `sink/pad.rs` drops pre-keyframe deltas and cuts on timestamp rewind without matching `moq_mux::Error` variants.
- In `source/imp.rs`, consume additive typed session-close / source-loss outcomes from `moq-net`/`moq-mux` instead of matching `moq_net::Error::Closed` or `moq_mux::Error::Moq`; for GStreamer's foreign `gst::FlowError::NotNegotiated` return code from `pad.push()`, mark that single foreign-API check with `sh/rs/scan.py`'s inline `api` boundary marker if GStreamer exposes no alternative return type.
- **Regression tests:** sink pad skips pre-keyframe buffers and backward timestamps without erroring; source element exits cleanly on closed session, handles source loss, and tears down cleanly when a downstream pad is unnegotiated.

### Verification

- `python3 sh/rs/scan.py --write` and `python3 sh/rs/scan.py` (confirming 0 remaining `debt:` rows across these 5 crates in `0.24` `phase = "breaking"`, or 0 non-deprecated `debt:` rows if executed in `additive`)
- `just rs fast moq-srt`, `just rs fast moq-rtsp`, `just rs fast moq-cli`, `just rs fast moq-webrtc`, `just rs fast moq-transcode`, `just rs fast moq-gst`
- `just test interop --all` (required by `AGENTS.md` for gateway changes)
- `just ci`

Public API: additive public typed outcomes on `moq-rtsp` (`PullOutcome` / `Client::pull_outcome`, consumed by `rs/moq-cli/src/rtsp.rs`), `moq-mux` (importer decode outcome for `moq-gst`), and any post-`cutover-rs` `moq-net`/`moq-mux` lookup/follow outcome needed by `moq-srt`/`moq-transcode`/`moq-gst`; deleting `moq_rtsp::Error::is_final` when executed in `0.24` `phase = "breaking"` (mark PR title `!` and document in `## Impact`), or deprecating it for `remove-deprecated-apis.md` if run in `additive`. Wire: none.

## Related

- [#15032](https://github.com/moq-dev/moq/issues/15032) - parent tracking issue (closed by the epic `README.md`)
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - updates `moq-net` callers and `FetchHandler` before `0.24`
