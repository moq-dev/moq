# [M] Hold SRT listener plays past lingering finished broadcasts

## Goal

A new SRT listener play (`Play::accept` / `Played::serve`) treats a broadcast whose media is proven finished as absent and holds the SRT connection open until a live publisher takes the path, so auto-reconnecting SRT players no longer loop the last group during the 30 s linger window.

Boundaries:

- `Client::publish` (SRT dial-out / `moq export srt --connect`) stays unchanged and continues to push finished broadcasts.
- Only a **proven** finished broadcast is skipped: an unknown state (such as waiting for a relay's initial answer) waits rather than guessing finished; a live broadcast with ongoing media production, a future `finish_at` boundary ahead of the live edge, an open catalog with pending tracks, or a mixed broadcast where one track ended early while another is still live still plays.
- An SRT listener play that joined a broadcast while it was live still drains its tail normally when that broadcast later finishes (and follows or stitches according to `Export::follow` and `Export::stitch`).
- No public Rust API or wire format changes (recordings remain playable via `moq export ts`, HLS, and SRT dial-out).
- Scope stays within `moq-srt` (and its docs and tests); RTMP and WHEP remain out of scope.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13824](https://github.com/moq-dev/moq/issues/13824)): ✅ always wait on proven-finished broadcasts for SRT listener plays, with no public API or wire change, keeping recordings playable via `export ts`, HLS, and SRT dial-out and scoping the change to SRT rather than RTMP/WHEP (rejected: adding an `Export` opt-in for finished broadcasts, marking lingering broadcasts explicitly on the wire or public API, or closing).

### 1. Separate listener play from dial-out (`rs/moq-srt/src/server.rs`, `rs/moq-srt/src/dial.rs`, `rs/moq-srt/src/ts.rs`)

Today both `Played::serve_inner` (`rs/moq-srt/src/server.rs:675-683`) and `Client::publish` (`rs/moq-srt/src/dial.rs:73-77`) call `serve_subscribe` -> `forward` (`rs/moq-srt/src/server.rs:925-1000`) -> `ts::Subscriber::new` (`rs/moq-srt/src/ts.rs:324-354`). `Export::follow` defaults to `Duration::ZERO` (`rs/moq-srt/src/server.rs:818-830`), while `moq_mux::Linger::DEFAULT` keeps finished ingests announced for 30 s (`rs/moq-mux/src/linger.rs:34`).

- Add a crate-private join mode on `ts::Options` (for example `Join::Any` vs `Join::LiveOnly`, defaulting to `Join::Any`, with no public API change on `Export`).
- Pass `Join::LiveOnly` from `Played::serve_inner` and `Join::Any` from `Client::publish` through `serve_subscribe` and `forward` into `ts::Options`.
- Keep `Join::Any` behavior unchanged in `ts::Subscriber::new` so dial-out (and existing direct `Subscriber::new` tests such as `passthrough_keeps_both_programs_and_their_pids` at `rs/moq-srt/src/ts/test.rs:555`) continues serving finished broadcasts.

### 2. Keep waiting on the same `Following` across offline transitions (`rs/moq-srt/src/ts.rs:324-354`)

In `Join::LiveOnly` mode, loop on the same `origin::Following` created by `origin.follow(path, None)`:

- Per `rs/moq-net/src/model/origin.rs:12530-12543`, after the first broadcast `Following::available()` returns `Ok(None)` when the path goes offline (such as when linger expires) and then yields `Ok(Some(next))` for whatever serves the path next (including another route of the same identity, which if still proven finished is skipped again), or `Ok(Some(replacement))` directly if a new publisher takes over before linger expires.
- Treat `Ok(None)` from `following.available()` as "keep waiting" (replacing the early `Ok(None) => return Ok(None)` at `rs/moq-srt/src/ts.rs:332`), returning `Ok(None)` only when `origin.follow` fails or `following.available()` returns `Err(moq_net::Error::Closed)`. Caller disconnect already cancels `Subscriber::new` cleanly via the `closed` arm in `forward` (`rs/moq-srt/src/server.rs:995-998`).
- While probing a candidate broadcast, race the probe against `following.available()` with `tokio::select!`:
  - If `following.available()` yields `Ok(Some(newer))`, drop the stale probe handles immediately and probe `newer`.
  - If `following.available()` yields `Ok(None)`, drop the probe handles and resume awaiting `following.available()`.
  - If the candidate broadcast refuses its catalog subscription before serving a snapshot (such as a parent route covering a nested path like `cam.hang/transcode.hang` once `transcode.hang`'s linger expires, matching `Serving::Refused` in `rs/moq-mux/src/container/ts/follower.rs:138-140`), drop the probe handles and treat the path as unserved, continuing to await `following.available()`.
  - If probing fails with a retryable error (for example, linger expired and closed the broadcast mid-probe, or a live broadcast's track was reset with `Cancel` or `Internal`), drop the probe handles and wait for a path change on `following.available()` only for a bounded window (for example 5 s, matching `PROBE` / `Serving::Left` in `rs/moq-mux/src/container/ts/follower.rs:20-21`), unless `broadcast.is_closed()` is already true: if `following.available()` reports `Ok(None)` or `Ok(Some(newer))` within that window, continue waiting or probing; if the same identity keeps serving past the window, return the error so the SRT connection closes and an auto-reconnecting player recovers instead of hanging indefinitely. Propagate non-retryable fatal errors (such as a served but malformed catalog or an unauthorized path) immediately.
- When a candidate broadcast is proven finished, drop every probe subscription handle immediately so the waiting listener does not hold lingering tracks subscribed, then continue awaiting `following.available()`.
- When a candidate broadcast is proven live, hand off to `ts::Export` or `ts::Release` wrapped in `options.follow(...)`, reusing `moq_mux::Source` so cold-claim resolution is preserved and keeping probe handles alive until `source.catalog` attaches so the catalog hits cache without an extra upstream round-trip.

### 3. Proven-finished broadcast probe (`rs/moq-srt/src/ts.rs`)

Implement the probe strictly on existing public `moq-net` and `moq-mux` APIs (no public API or wire changes):

- **Broadcast-level verdict**: a broadcast is proven finished **only** when:
  1. Its Hang catalog track (`catalog.json` via `source.catalog::<ts::Ext>(CatalogFormat::Hang)`) ends cleanly (`Ok(None)`), **and**
  2. Every selectable media track listed in the final catalog snapshot for this mode is proven finished (or the catalog ended cleanly with no matching media tracks, including ending before its first snapshot).
  - In **passthrough** mode (`options.passthrough`), the media track is `catalog.ext.mpegts.passthrough` (if present). When the catalog is still open with `mpegts.passthrough == None` and lists any demultiplexed media (`video`, `audio`, `text`, or `ext.mpegts.tracks`), hand off immediately to `ts::Release` so `refuse_demultiplexed` (`rs/moq-mux/src/container/ts/release.rs:1023-1031`) reports the misconfiguration instead of hanging. If an open catalog is completely empty, keep waiting on catalog updates or EOF (raced with `following.available()`).
  - In **semantic** mode (`!options.passthrough`), apply the exporter's selection rules matching `Source::retain_selectable` (`rs/moq-mux/src/source.rs:388-395`): include `catalog.video.renditions` and `catalog.audio.renditions` entries with `config.enabled == true` whose `config.broadcast` reference resolves within the origin (`Source::subscribe_track` + `hang::catalog::Reference`), plus every `catalog.ext.mpegts.tracks` entry with `verbatim.is_some() || pes_packet.is_some()`. Skipping `enabled: false` renditions ensures a disabled track neither triggers a fatal refusal nor blocks proving a finished broadcast finished.
  - **Catalog updates and short-circuit on live**: after receiving the first catalog snapshot, drain immediately ready snapshots, then probe the selectable media tracks concurrently while continuing to poll `catalog.poll_next` (refreshing the probed track set if a newer snapshot arrives, and recording `catalog_ended = true` on `Ok(None)`). As soon as **any** selectable media track is proven live, hand off immediately without waiting on finished or empty sparse sibling tracks (so a live broadcast where one track ended early while another stays live, a static finished catalog with live video, or an empty open SCTE-35 track beside live video/audio all play immediately).
- **Per-track proven-finished vs proven-live invariant**:
  - **Never treat `Subscriber::poll_finished` (`rs/moq-net/src/model/track/subscriber.rs:2332`) alone as proof that media is over**: `poll_finished` reports a *declared* exclusive end (`Position`), which `Producer::finish_at` can declare ahead of the live edge while groups below it are still being produced.
  - **Never treat `poll_largest == Some(p0)` with `poll_finished == Pending`, a pending final group read, or frame advancement within `p0.group` as proof that a relayed track is live**: on the wire, `SUBSCRIBE_START` and `SUBSCRIBE_END` are separate messages (`lite/subscriber.rs:8248` applies `SUBSCRIBE_START` before `SUBSCRIBE_END`), a finished final group (such as a video GOP) can still be in transit over its uni stream after `SUBSCRIBE_END` arrives, and only `lite-07` carries the publisher's largest `(group, frame)` in `SUBSCRIBE_START` (`Version::has_largest`, `rs/moq-net/src/lite/version.rs:71`). On `lite-05` and `lite-06`, the subscriber establishes `p0` from the first group header (`rs/moq-net/src/lite/subscriber.rs:759-771`), and `moq-transport` records only the group, so subsequent frames of a finished final GOP advance `p1.frame` within `p0.group` before `SUBSCRIBE_END` or `END_OF_TRACK` arrives.
  - Subscribe to each candidate track at its live edge (`source.subscribe_track(rel, name).await?`, default `Start::LATEST`) and wait for the initial edge `p0` via `poll_largest` (`rs/moq-net/src/model/track/subscriber.rs:2521` and `rs/moq-net/src/model/track/flight.rs:410`; it stays `Pending` while a relayed copy's live edge is still unknown, so an unknown state always waits for the relay's answer):
    - **Empty track**: if the first `poll_largest` returns `None`, check `poll_finished`: `Poll::Ready(Ok(_))` proves an empty track finished cleanly; `Poll::Ready(Err(err))` records a failed track (see below).
    - **Non-empty track (`Some(p0)`)**: poll `poll_largest` and `poll_finished` together until one of three proven outcomes fires:
      1. **Proven live (future `finish_at` ahead of live edge)**: `poll_finished` resolves `Poll::Ready(Ok(end))` with `final_key = end.group + u64::from(end.frame != 0)` where `p0.group + 1 < final_key` and `!sub.is_skipped((p0.group + 1)..final_key)`.
      2. **Proven live (ongoing production)**: `poll_largest` advances to a newer group `Some(p1)` with `p1.group > p0.group` while no declared end already sits at `p0.group` (i.e., `poll_finished` is not `Ready(Ok(end))` at or below `p0.group + 1` with any remaining gap skipped). Requiring a new group rather than a new frame within `p0.group` is version-agnostic (no wire-version branching outside `moq-net`) and cannot fire on a finished track on `lite-05`, `lite-06`, `lite-07`, `moq-transport`, or local origins regardless of message ordering or multi-frame final GOP delivery.
      3. **Proven finished**: `poll_largest` resolves `Poll::Ready(None)` (proving `TrackState::largest_settled()` at `rs/moq-net/src/model/track/state.rs:4709`, i.e., `is_complete() && filled && !largest_open()`, and on routed fronts `Phase::Finished` at `rs/moq-net/src/model/resume.rs:687-693`) **and** `poll_finished` resolves `Poll::Ready(Ok(_))`. Once a declared end sits at `p0.group`, wait for that final group and track to settle to `Poll::Ready(None)` instead of deciding live on `Pending`, so a finished GOP in transit over a relay never replays.
      - **Failed/aborted track**: if `poll_finished` resolves `Poll::Ready(Err(err))`, record the track as failed (neither proven live nor proven finished) while any other selectable track is still undecided. If a sibling track proves live, hand off immediately so `ts::Export` plays the live track (`survive` in `rs/moq-mux/src/container/ts/export.rs` drops only the failed rendition). Surface the track error to Section 2's retryable/fatal error path only once no selectable track can still prove live (all selectable tracks are finished or failed, with at least one failure).

### 4. Docs (`rs/moq-srt/src/server.rs`, `rs/moq-srt/src/dial.rs`, `doc/bin/srt.md`)

- Update `Played::serve` (`rs/moq-srt/src/server.rs:664-672`), `Client::publish` (`rs/moq-srt/src/dial.rs:72-76`), and `doc/bin/srt.md` (`## Timing and reconnects`) to document that SRT listener plays treat already-finished lingering broadcasts as absent and wait for a live publisher, whereas `Client::publish` (`export srt --connect`) still pushes finished broadcasts.

### 5. Verification (`rs/moq-srt/src/ts/test.rs`, `rs/moq-srt/src/server/test.rs`)

- Build regression tests on the existing linger test at `rs/moq-srt/src/ts/test.rs:310` (`a_finished_ingest_serves_its_catalog_for_the_linger`) and end-to-end listener/dial-out tests in `rs/moq-srt/src/server/test.rs`:
  - **Auto-reconnecting listener play during linger holds open without replaying the tail**: a listener play joining during linger stays pending with zero TS packets emitted throughout the linger window and past linger expiry (`Following::available()` yielding `Ok(None)`).
  - **Resumes cleanly when a new live publisher takes the path**: covers a fresh live identity taking the path during linger, a fresh live identity arriving after linger expires (`Ok(None)` -> `Ok(Some(fresh))`), and a re-announcement of the same finished identity after `Ok(None)` still being skipped until a fresh live identity arrives (respecting the identity-reuse invariant), streaming the new publisher cleanly without replaying the finished tail.
  - **Both semantic and passthrough modes** skip proven-finished lingering broadcasts on listener play; in passthrough mode, joining an open demuxed broadcast still surfaces the demultiplexed refusal immediately instead of hanging.
  - **Declared future end (`finish_at`) still plays**: a live broadcast whose track called `finish_at` ahead of its live edge (so `poll_finished` is already `Ready(Ok(_))`) plays immediately rather than being skipped.
  - **Mixed finished, aborted, and live tracks plus disabled renditions**: a broadcast where one track ended cleanly or aborted while a sibling track stays live (including with a static finished catalog) plays immediately; a broadcast with an `enabled: false` rendition does not fail or block the probe.
  - **Relayed linger test** (using the simulated relay harness in `rs/moq-srt/src/server/test.rs`): verifies an unknown state waits for the relay's answer, a lingering finished broadcast behind a relay (including multi-frame/multi-RTT final group delivery and delayed `SUBSCRIBE_END` / `END_OF_TRACK`, covered across `lite-05`, `lite-06`, `lite-07`, and `moq-transport`) is skipped with zero replayed packets, a nested path whose linger expires under a live parent (refused catalog) keeps waiting rather than disconnecting, and a subsequent live publisher through the relay plays cleanly. Also check `passthrough_over_srt_and_a_relay_is_verbatim` (`rs/moq-srt/src/server/test.rs:1563`), where the short 48-packet encoder drops immediately with a 5 s linger, keeping the encoder live while the player joins so it tests live passthrough rather than lingering end.
  - **Retryable probe error on a live broadcast**: a track reset (`Cancel` / `Internal`) while the same identity keeps serving returns an error after the bounded wait instead of hanging the SRT connection forever.
  - **Dial-out (`Client::publish`) still plays finished broadcasts**: `Client::publish` against a lingering finished broadcast still pushes its media to the remote SRT listener, and `passthrough_keeps_both_programs_and_their_pids` (`rs/moq-srt/src/ts/test.rs:555`) stays green.
  - **Caller disconnect during linger wait**: disconnecting a waiting SRT player cancels cleanly with `Ok(())`.
- Run `just ci` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#13824](https://github.com/moq-dev/moq/issues/13824)

## Related

- [Pace finished recordings from the start in MPEG-TS export](/quest/0.22.x/ts-export-finished-recording.md) - archive/finished-recording playback in `moq export ts` (independent; this quest ranks ahead in `0.22.0`)
- [A finished track stays in the hang catalog with its start and end](/quest/0.23/catalog-finished-tracks.md) - future hang catalog end-window metadata for cleanly finished tracks
