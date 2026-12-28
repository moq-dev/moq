# [M] Specify moq-lite-08 and kixel-00 MoQ split SUBSCRIBE/FETCH wire protocol

## Goal

Update `drafts/draft-lcurley-moq-lite.md` (`moq-lite-08-wip`) and `drafts/draft-lcurley-kixel.md` (`kixel-00-wip` MoQ service `0x20..0x2F`) to define the redesigned wire protocol where `moq-lite-08` is a clean edge pub/sub + bounded-pull protocol built around `(key = start_ts, prev: Prev)`, split live `SUBSCRIBE` (`0x2`) + stateless 1-RTT `FETCH` (`0x3`, with optional priority `FETCH_UPDATE`), `Start::Position(group, frame)` failover, per-track DEFLATE compression, timing-only `Mode::Timing`, 1-bit optional opaque `ext` passthrough, 1-RTT `AUTH_GRANT`, and zero relay routing, while `kixel-00-wip` carries the exact same MoQ framing shifted by `+0x20` plus loop-free `SUBSCRIBE_PATH` / `FETCH_PATH` / `DATAGRAMS_PATH`.

Non-goals: modifying frozen `moq-lite-07` or `moq-lite-01..06` wire definitions (preserve their compatibility notes intact), modifying `Service::MoqPush` (`0x30..0x3F`) semantics, or implementing Rust/Rattle/JS code here.

## Plan

This quest has zero dependencies and starts immediately in Wave 1 on any host.

### 1. `drafts/draft-lcurley-moq-lite.md` (`moq-lite-08-wip`)

- **Group keys and predecessor links (`key`, `prev`):**
  - Keep `Group Key (i)` = strictly increasing `start_ts` in `Track.timescale` (or `0, 1, 2, ...` when `timescale == 0`) so stateless on-demand encoders/transcribers work without guessing prior group counts and `0.22` (`moq-lite-07`) keys map 1:1.
  - Define `Prev`: `0x0 = First` (proven nothing exists in `[0, key)`), `0x1 = Unknown` (unproven earlier groups may exist), `0x2 = Group` followed by `Prev Key (i)` with strict invariant `Prev Key < Group Key` (proving `(Prev Key, Group Key)` empty in 1 varint).
  - Define cache provability rules for `Time(t)` / `Oldest` / `Key(k)` resolution via `Prev` chains, `GROUP_END` (implicit/snapshot vs explicit `End Delta`), and `Skipped(key, prev)` links, solving `#12885` snapshot time seeks cleanly.
- **Stream type table (disjoint uni / bidi namespaces):**
  - Uni: `0x0` Group Stream, `0x1` Setup (`Probe`, `Path`, `Role`, `Impl`, `Token`), `0x3` Announce (edge-only flat paths: `REQUEST`, `OK`, `START`, `UPDATE`, `END`, `SYNCED`; strip `Path Base`, `More`, and all relay routing `ROUTE`/`ROUTE_END`/`DEAD`/`DRAIN`/`ANNOUNCE_FLOOR`/`Marked`/`Chain`), `0x5` Goaway (`New Session URI`, `Timeout opt(i)` + FIN).
  - Bidi: `0x2` Subscribe (live forward-only), `0x3` Fetch (stateless 1-RTT bounded pull + `TRACK_INFO` / `LOCATE`), `0x4` Probe, `0x7` Auth (1-RTT unsolicited `AUTH_GRANT` / `AUTH_ERROR` + `AUTH(token)`), `0x8` Tracks (`TRACKS_ADD/REMOVE/FINISH`, `SYNCED`, `TRACKS_INCOMPLETE`; Track Resync always on), `0x9` Datagrams (`DATAGRAMS` carrying `Priority (i8)` + `Max Delay opt(i)` AND `DATAGRAMS_UPDATE` carrying `Priority (i8)` + `Max Delay opt(i)`, where absent `0` and `0 ms` wire `1` both normalize to unlimited, <-> `DATAGRAMS_INFO`, plus datagram frames `type (0x0 = plain, 0x1 = has_ext), sub_id, ts, [ext], payload` so MOQT datagram Object Properties proxy across `kixel-00` with 0 overhead when unused).
  - Delete stream `0x6 TRACK` (`TrackInfo` is embedded directly in `SUBSCRIBE_OK` and `FETCH_OK`).
- **Split `SUBSCRIBE` (`0x2` bidi, live forward-only):**
  - Request: `Subscribe ID (i)`, `Broadcast Path (s)`, `Identity (b)`, `Minted (8)`, `Track Name (s)`, `Priority (i8)`, `Order (8)` (`0 = Descending`, `1 = Ascending`), `Start Type (8)` (`0 = Latest`, `1 = Position` -> `Group Key (i)`, `Frame Start (i)`), `Max Delay opt(i)` (renamed from subscriber `Max Age`; `Min Age` deleted), `Mode (8)` (`0 = Payload`, `1 = Timing`).
  - `SUBSCRIBE_UPDATE`: scalars only (`Priority`, `Order`, `Max Delay`, `Refresh`). Remove `Range[]`, `Range ID`, `Add`/`Remove`/`Retune`, `Position End`/`Cap`, `Joined`, `Continues ID`, `SUBSCRIBE_OLD`, and `Node` routing fields.
  - Server messages: `0x0 SUBSCRIBE_OK { TrackInfo, Live Key opt(i), Track End opt(i) }`, `0x1 SUBSCRIBE_END { Last Key opt(i), End Ts opt(i) }` + immediate FIN (no post-end open stream), `0x2 SUBSCRIBE_DROP { Start Key (i), End Key (i) }` (advisory, subscription-local, never cached), `0x3 SUBSCRIBE_SKIP { Key (i), Prev }` (permanent publisher retraction, cacheable).
- **Stateless 1-RTT `FETCH` (`0x3` bidi, bounded pull with optional priority update):**
  - Request: `Broadcast Path`, `Identity`, `Minted`, `Track Name`, `Priority`, `Order`, `Mode`, `Start Kind` (`0 = Oldest`, `1 = Key(k)`, `2 = Time(ts)`, `3 = LiveBack(ms)`), `End Kind` (`0 = Latest`, `1 = BeforeLatest`, `2 = Key(k)`, `3 = BeforeKey(k)`, `4 = Time(ts)`), `Max Groups opt(i)` (`0` = `TRACK_INFO` / `LOCATE` metadata-only query).
  - Client send side MAY close immediately (`FIN`, 1-RTT fast path when priority never changes) OR stay open to send zero or more `FETCH_UPDATE { Priority (i8) }` messages (so active DVR/history reads can retune priority without cancelling and restarting), closing with `FIN` once done.
  - Server response on same bidi stream (+ FIN): `FETCH_OK { TrackInfo, Resolved Start opt(i), Resolved End opt(i), Track End opt(i), Largest Key opt(i) }` followed by 0+ `0x0 FETCH_GROUP { Group Key, Prev, Flags, frames..., End Tag (0=Incomplete, 1=CompleteImplicit, 2=CompleteAt(End Delta)) }` and `0x1 FETCH_MISSING { Start Key, End Key, Reason (0=Skipped, 1=Gone) }`.
- **Group stream (`0x0` uni), `TrackInfo`, per-track DEFLATE, timing-only mode, and opaque `ext`:**
  - `TrackInfo`: `Publisher Priority (8)`, `Publisher Max Age opt(i)`, `Timescale (i)`, `Refresh opt(i)`, `Refresh Interval opt(i)`, `Flags (8)` (`0x1 = Has Ext`, `0x2 = Deflate`), optional `Ext (b)` (`<= 4 KiB`; 0 wire bytes when `Has Ext == 0`). Per-track DEFLATE (`Flags & 0x2`) compresses each group's frame stream cleanly per group, preserving wire compression for `catalog.json`, `moq-json`, and `moq-stats` across `0.22` and `0.23` without altering JSON payload formats.
  - `GROUP` header: `Subscribe ID (i)`, `Group Key (i)`, `Prev`, `Frame Start (i)`, `Flags (8)` (`0x1 = Has Frame Ext`).
  - Payload mode frame loop (shared by live `GROUP` streams and `FETCH_GROUP` items): `Tag (i)` (`0 = GROUP_END` implicit/snapshot, `1 = GROUP_END_AT(End Delta)`, `>= 2` = `payload_len + 2`), `[Ts Delta (i)]` (omitted on frame 0 when `Frame Start == 0`, and when `Timescale == 0`), `[Inflated Size (i)]` (present ONLY when `TrackInfo.Flags & 0x2` `Deflate` is set; matches `drafts/draft-lcurley-moq-flate.md:70` so receivers bound inflation before decompressing, detect mismatches, and relays forward compressed frames verbatim to `moq-lite-07` / `Meta = 1` without inflating), `[Ext (b)]` (only if `GROUP.Flags & 0x1`), `Payload`.
  - Timing mode (`Mode = 1`) frame loop: timestamps + `GROUP_END` / `GROUP_END_AT` only, zero frame sizes; explicitly specify that a transcoded rendition's timing track may repeat its source's frame times without waking the encoder and relays must not substitute payload timing when timing-only upstream exists.
  - Complete termination: `GROUP_END` / `GROUP_END_AT` + FIN; incomplete/truncated termination: bare FIN without `GROUP_END` (committed frames remain readable as `Incomplete` / `end == None`, never proving a `GROUP_END` boundary).
  - Specify single-frame ceiling `MAX_FRAME_BYTES = 32 MiB`; groups have no hard lifetime ceiling (senders/relays MAY shed oldest frames from an open live group past their live window, signaling the retained start via `Frame Start > 0`).
  - Enforce strict RFC 3986 `path-abempty [ "?" query ]` on `SETUP` `Path` (no legacy pre-`0.22.4` relative Unix path exception).
- **Auth (`0x7` bidi) and `GOAWAY` (`0x5` uni):**
  - Rename `AUTH_OK` to `AUTH_GRANT` on `moq-lite-08-wip` and allow unsolicited 1-RTT connection-credential `AUTH_GRANT` / `AUTH_ERROR` + FIN at session start while preserving `AUTH(token)` presentation/withdrawal.
  - Specify unidirectional `0x5` `GOAWAY` with optional timeout + FIN.

### 2. `drafts/draft-lcurley-kixel.md` (`kixel-00-wip` Service::Moq `0x20..0x2F`)

- Align `Service::Moq` (`0x20..0x2F`) to the exact `moq-lite-08` `GROUP`, `SUBSCRIBE`, `FETCH`, `TRACKS`, and `DATAGRAMS` framing shifted by `+0x20` (`0x20` Group, `0x22` Subscribe, `0x23` Fetch, `0x28` Tracks, `0x29` Datagrams).
- Add explicit loop-free path headers (`SUBSCRIBE_PATH`, `FETCH_PATH`, `DATAGRAMS_PATH`) carrying visited `NodeId` hop chains (`<= 32` hops) so 3-relay cycles (`#13406`) are rejected deterministically on the data path.
- Keep `kixel-00-wip` link control (`SETUP`, `AUTH`, `ROUTE`, `GOAWAY`) and `Service::MoqPush` (`0x30..0x3F`) intact; update `Version::Kixel` timing-only metadata and `ext` passthrough notes so `moq-transport` Track/Object Properties proxy transparently across `kixel-00` relay hops with zero overhead when `has_ext == 0`.
- Update `AUTH_OK` -> `AUTH_GRANT` references in `quest/0.24/regrant-route-recheck.md` and `quest/parked/peer-grant-bound.md` if applicable, and check `doc/concept/moq-lite.md` / `drafts/` build cleanly.

### 3. Verification

- Run `just drafts check` and `just check` (including markdown/draft lint) and verify clean rendering with zero broken section anchors or cross-references.

Public API: none. Wire: specifies unpublished `moq-lite-08-wip` and updates unpublished `kixel-00-wip` `Service::Moq` (`0x20..0x2F`).

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Implement moq-lite-08 and kixel-00 MoQ wire adapter in Rattle](/quest/0.23/moq-net-redesign/wire-lite08.md) - implements this specification in native Rattle
- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on after cutover
- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - consumer-side `Delivery` migration aligned with `Max Delay`
