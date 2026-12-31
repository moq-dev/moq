# Migrating libmoq

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Finished media follows catalog history

A finished media track with a known end now stays available to late subscribers only while the catalog retains it.
The catalog keeps at most 64 finished tracks and checks their max age as media advances or tracks change.
Eviction ends demand, removes the catalog entry and frees the name. Existing readers can drain their data.
A lookup by name can still read cached groups or reach a live track request handler.
Use a new name for new content even after eviction.

Finished raw tracks, JSON windows and media without a known end still stay until broadcast close.
JSON snapshots and streams finished without an end still leave at finish.
This supersedes the [earlier lifetime guarantee for finished media](#finished-tracks-stay-until-the-broadcast-ends-6157).

### `openh264` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

`moq_decode_video` with `MOQ_VIDEO_DECODER_BACKEND_NAMED` and `decoder = "openh264"` now
fails: use `MOQ_VIDEO_DECODER_BACKEND_SOFTWARE`, or name `"kodecs-h264"`. The software and
automatic backends need no code change, though [some streams decode
differently](../moq-video/MIGRATE.md#022---023). `"openh264"` still names the software encoder.

## 0.22.7 -> 0.22.8

### Default builds fall back to software H.264 decoding ([#12637](https://github.com/moq-dev/moq/pull/12637))

A bare `cargo build -p libmoq` now decodes H.264 through the pure-Rust `kodecs-h264` when no hardware decoder opens, instead of failing.
Software H.264 encoding remains opt-in (`--features openh264`).
The release archives and the CMake build still carry OpenH264, so they need no change.

## 0.6 -> 0.22

Rebuild against the 0.22 `moq.h` and library together, and zero-initialize every struct you fill: many structs gain fields or change layout, and several changes below compile unchanged while behaving differently.

### Sessions report a lifecycle snapshot ([#6487](https://github.com/moq-dev/moq/pull/6487), [#8370](https://github.com/moq-dev/moq/pull/8370))

`moq_session_connect` and `moq_session_request_accept` take a `moq_state_callback` instead of a `moq_status_callback`: `void on_state(void *user_data, const moq_connection_state *state)`.
Each change delivers a `moq_connection_state` with `phase`, `connects`, and `data`, a union keyed by `phase`: `data.connected.version` and `data.migrating.version` name the live protocol, and `data.connecting.failure`, `data.disconnected.failure`, `data.migrating.failure`, and `data.closed.failure` carry an error code. Copy what you keep, since it is valid only during the callback.
Read `state->connects` where you read a positive status code. A failed dial or a dropped connection now fires the callback with a negative failure, which `moq_error()` describes during the callback.
The terminal call has phase `MOQ_CONNECTION_PHASE_CLOSED`, with `data.closed.failure` zero after `moq_session_close`, or the error that ended the session, where the terminal status code used to be. Release `user_data` there, as before.
`moq_connection_snapshot.protocol` is `version`.

### A failed first dial ends the session, and reconnecting never gives up by default ([#8478](https://github.com/moq-dev/moq/pull/8478), [#9038](https://github.com/moq-dev/moq/pull/9038), [#8265](https://github.com/moq-dev/moq/pull/8265), [#8954](https://github.com/moq-dev/moq/pull/8954))

Until the peer has accepted the session's credential (or, on moq-lite 03/04, which never answer it, the session stayed up 1 s), a failed dial or a closed session ends `moq_session_connect`'s session with that error as the terminal state's failure, instead of retrying. Only a session that got that far reconnects.
With `has_backoff_timeout` false, reconnecting now never gives up, where 0.6 gave up after 10 s; set `backoff_timeout_us = 10000000` with `has_backoff_timeout` to keep that. A zero `backoff_initial_us` or `backoff_max_us` now retries at once instead of failing the dial, a zero `backoff_timeout_us` gives up at the first failure, and the new `backoff_max_unlimited` lifts the 5 s cap.

### The idle timeout and PING interval govern every transport ([#9876](https://github.com/moq-dev/moq/pull/9876), [#7347](https://github.com/moq-dev/moq/pull/7347), [#7449](https://github.com/moq-dev/moq/pull/7449), [#10130](https://github.com/moq-dev/moq/pull/10130), [#10367](https://github.com/moq-dev/moq/pull/10367))

`moq_client_config.quic_keep_alive_us` / `has_quic_keep_alive` are `quic_ping_interval_us` / `has_quic_ping_interval`; `moq_server_config` gains the same pair. Zero or absent now derives the interval from the effective idle timeout, so `moq_client_defaults()` leaves it absent instead of reporting 3 s, and a connection with idle expiry off still pings.
The WebSocket fallback ignored every `quic_*` knob in 0.6. It now takes `quic_max_streams`, `quic_idle_timeout_us`, and `quic_ping_interval_us`, so a value you set applies to both transports. Absent, QUIC keeps a 10 s idle timeout and QMux (WebSocket, TCP, TLS, and Unix sockets) keeps 30 s.
`moq_client_defaults()` therefore clears `has_quic_idle_timeout` and returns `quic_idle_timeout_us = 0`, where 0.6 reported QUIC's 10 s as set. A settings UI that shows the defaults reads `quic_us` and `qmux_us` from the new `moq_idle_timeout_defaults()`, and sets `has_quic_idle_timeout` only for a value the user picks; passing the old defaults back would hold the WebSocket fallback to 10 s.

### Congestion control is chosen by algorithm name ([#8944](https://github.com/moq-dev/moq/pull/8944))

`quic_congestion_control` takes `bbr`, `cubic`, or `unlimited` instead of `delay` and `loss`, which now fail the dial. Use `bbr` for `delay` and `cubic` for `loss`. NULL is BBR v3.

### moq-lite-07 is final and offered by default; moq-transport drafts 14 to 17, 19, and 21 are gone ([#10595](https://github.com/moq-dev/moq/pull/10595), [#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

A `moq_client_config.versions` entry naming `moq-lite-07-wip` must name `moq-lite-07`, and one naming `moq-transport-14` through `-17`, `-19`, or `-21` no longer connects. Pin one `moq_versions()` lists, or leave `versions` empty to offer all. An empty list now prefers `moq-lite-07`, falling back to older versions.

### An origin relaying between sessions sets `proxy` ([#10595](https://github.com/moq-dev/moq/pull/10595), [#10614](https://github.com/moq-dev/moq/pull/10614))

On a moq-lite-07 session, an origin from `moq_origin_create()` shows its peer only the broadcasts published on it, not those it learned from its other sessions. Where one origin relays broadcasts between sessions, create it with `moq_origin_create_with(&(moq_origin_config){ .proxy = true })`. Older versions forward both either way.

### Key logging is opt-in ([#5907](https://github.com/moq-dev/moq/pull/5907))

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Set `moq_client_config::quic_keylog` or `moq_server_config::quic_keylog` as well to capture them, each a field appended to its struct; without `SSLKEYLOGFILE` the dial or listen fails.

### `moq_qlog_supported` is removed ([#8853](https://github.com/moq-dev/moq/pull/8853))

Every build captures qlog. Drop the check and always offer `quic_qlog`.

### Config and input structs grow ([#6177](https://github.com/moq-dev/moq/pull/6177), [#7068](https://github.com/moq-dev/moq/pull/7068), [#8060](https://github.com/moq-dev/moq/pull/8060), [#9553](https://github.com/moq-dev/moq/pull/9553), [#10434](https://github.com/moq-dev/moq/pull/10434))

Fields are appended to structs you fill, so recompile against the new `moq.h` and zero-initialize them. Each field listed here keeps the 0.6 behavior when zeroed, except `quic_keylog` (see "Key logging is opt-in"); a zeroed `moq_track_info` and a decoder output's zeroed `start` don't, as their sections below explain:

- `moq_client_config`: `quic_keylog`, `implementation` (your product tokens, advertised ahead of libmoq's), `tokens` (credentials every dial presents), `once` (dial once, never redial), and `backoff_max_unlimited`.
- `moq_server_config`: `quic_keylog`, `implementation`, `versions`, and the `quic_*` transport knobs `moq_client_config` has.
- `moq_audio_init`: `hint` (`moq_audio_hint`: `bitrate`, `join_us`). `moq_video_hint`: `join_us` / `has_join`.
- `moq_container_init`: `timebase`, a handle from the new `moq_publish_timebase`, or 0 for an independent timestamp offset.
- `moq_audio_config` and `moq_video_config`: `broadcast` and `track` (a rendition in a sibling broadcast), plus `jitter_us` and `warmup_us` (audio) and `preference` (video).
- `moq_video_decoder_output`: `backend` (`moq_video_decoder_backend`, zero picks automatically), with `decoder` / `decoder_len` naming a backend for `MOQ_VIDEO_DECODER_BACKEND_NAMED`.

`moq_container_kind` gains `MOQ_CONTAINER_KIND_RAW` and `MOQ_CONTAINER_KIND_CTS`, which a received catalog may carry; handle unknown kinds where you switch on it.

### `moq_connection_stats` counts unrouted datagrams ([#7951](https://github.com/moq-dev/moq/pull/7951))

`moq_connection_stats` gains `datagrams_unrouted` and `datagrams_unrouted_valid` at its end, which changes its ABI: recompile against the new header.
`datagrams_unrouted` counts the datagrams received for a subscription with no datagram track, and is valid on versions with datagrams (moq-lite 05 and newer).

### Receive estimates come from `moq_session_recv_bandwidth` ([#5777](https://github.com/moq-dev/moq/pull/5777))

`moq_connection_stats` drops `estimated_recv_rate_bps` and `estimated_recv_rate_valid`, which changes its ABI.
Hold the consumer `moq_session_recv_bandwidth` returns to request PROBE, read it with `moq_bandwidth_consumer_peek` or wait with `moq_bandwidth_consumer_changed(consumer, on_changed, user_data)`, and release it with `moq_bandwidth_consumer_close`.

```c
int32_t consumer = moq_session_recv_bandwidth(session); // 0 when the version has no PROBE
if (consumer > 0) {
	uint64_t bps;
	bool present;
	if (moq_bandwidth_consumer_peek(consumer, &bps, &present) == 0 && present) use(bps);
	moq_bandwidth_consumer_close(consumer);
}
```

### Session allocator ([#6751](https://github.com/moq-dev/moq/pull/6751))

`moq_session_bandwidth` is `moq_session_allocator`, `moq_bandwidth_reserve` is `moq_allocator_reserve`, and `moq_bandwidth_close` is `moq_allocator_close`, matching `moq_net::bandwidth::Allocator`. `moq_reservation_grant` is `moq_reservation_rate`, matching `moq_net::bandwidth::Reservation::rate()`. Signatures are unchanged. The receive estimate keeps its names (`moq_session_recv_bandwidth`, `moq_bandwidth_consumer_*`).

### Announcements are a listing of present and absent paths ([#7678](https://github.com/moq-dev/moq/pull/7678), [#9800](https://github.com/moq-dev/moq/pull/9800), [#4111](https://github.com/moq-dev/moq/pull/4111))

`moq_origin_announced(origin, prefix, prefix_len, filter, filter_len, on_announce, user_data)` is `moq_origin_announced(origin, &config, on_announce, user_data)`, where `moq_announce_config` holds `prefix`, `prefix_len`, and `hidden` (also list paths with a segment starting with `.` below the prefix). NULL lists every visible path. Filter patterns are gone: list the covering prefix and match the paths you want yourself.

```c
moq_announce_config config = { .prefix = prefix, .prefix_len = prefix_len };
moq_origin_announced(origin, &config, on_announce, user_data);
```

`moq_origin_announced_info` fills a `moq_announce_event` instead of a `moq_announce_update`: `prefix`, `prefix_len`, `kind`, and `route`. `captures`, `captures_len`, and `has_captures` are gone, and `active` is `kind`: `MOQ_ANNOUNCE_KIND_PRESENT` where `active` was true, `MOQ_ANNOUNCE_KIND_ABSENT` where it was false. Another publisher identity taking a path over keeps it present and is not reported here; follow the path with `moq_origin_follow` to see the broadcast change. `route` is a `moq_route_info`: `cost`, `identity` (a handle the announcement owns, valid until `moq_origin_announced_free`; never pass it to `moq_identity_free`), and `available` (whether a usable path reaches the route's origin). Recompile against the new `moq.h`.

### Publishing goes through a route or a claim ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292), [#8293](https://github.com/moq-dev/moq/pull/8293), [#4661](https://github.com/moq-dev/moq/pull/4661), [#10407](https://github.com/moq-dev/moq/pull/10407))

A route handle owns an exact path's broadcast and its advertisement:

- `moq_origin_create_broadcast(origin, path, path_len)` is `moq_origin_route(origin, path, path_len, &options)`, which returns a route handle; `moq_route_broadcast(route)` returns the broadcast handle to fill with the `moq_publish_*` functions.
- `moq_publish_announce(broadcast, &route)` is `moq_route_announce(route)`, and re-pricing is `moq_route_set_cost(route, cost)`. `moq_publish_unannounce(broadcast)` is `moq_route_withdraw(route)`.
- A route is visible at once unless `options.hidden` is set, where 0.6 kept a created broadcast unroutable until announced. Set `hidden` and call `moq_route_announce` after filling the catalog to keep the old order.
- Hold the route while the broadcast should stay announced: `moq_route_free` retracts it, and `moq_publish_close` ends both.

A claim handle serves requests under a prefix:

- `moq_origin_dynamic(origin, prefix, prefix_len, &route, on_request, user_data)` is `moq_origin_claim(origin, prefix, prefix_len, &options, on_request, user_data)`. `moq_origin_dynamic_update(dynamic, &route)` is `moq_claim_set_cost(claim, cost)`, and `moq_origin_dynamic_cancel` is `moq_claim_free`. `moq_claim_announce` and `moq_claim_withdraw` show and hide it.
- `moq_broadcast_request_accept(request, broadcast)` is `moq_broadcast_request_route(request, &options)`, which returns a route owning a new broadcast for that exact path: create it hidden to fill the catalog first, then `moq_route_announce`. To answer with a broadcast consumer you already hold, `moq_broadcast_request_serve(request, consumer)` serves it without announcing an exact route; the consumer stays yours to free.

The `moq_route` struct is gone. Pass a `moq_route_options` (`cost`, `identity`, `hidden`) to `moq_origin_route`, `moq_origin_claim`, and `moq_broadcast_request_route`; zeroed or NULL is visible at once, cost 0, under a fresh identity. `hops`, `cold`, and `has_cold` have no replacement: the origin builds the hop chain, and a route has one cost. `identity` points to a `moq_stable_identity { id, epoch }` for a publisher that continues its group starts across restarts. Borrow the identity handle and record for the call and raise the epoch on each restart. Leave the pointer NULL for a fresh identity. `moq_route_identity(route)` returns the route's identity as a new handle the caller frees with `moq_identity_free`.

```c
moq_route_options options = { .hidden = true };
int32_t route = moq_origin_route(origin, path, path_len, &options);
int32_t broadcast = moq_route_broadcast(route);
// ... fill the catalog and tracks ...
moq_route_announce(route);
```

### `moq_origin_follow` replaces `moq_origin_announced_broadcast`, and both resolutions take an identity ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7678](https://github.com/moq-dev/moq/pull/7678), [#9720](https://github.com/moq-dev/moq/pull/9720))

`moq_origin_announced_broadcast(origin, path, path_len, on_broadcast, user_data)` is `moq_origin_follow(origin, path, path_len, identity, on_follow, user_data)`, and `moq_origin_announced_broadcast_cancel` is `moq_origin_follow_cancel`. `moq_origin_request` takes the same `uint32_t identity` after `path_len`. Pass `0` to accept whichever publisher identity serves the path, or an identity handle (one an announcement reported, or from `moq_identity_parse`) to refuse every other.
`on_follow` is a `moq_follow_callback`, `(void *user_data, moq_follow_event event, int32_t code)`, instead of a `moq_status_callback`. `MOQ_FOLLOW_EVENT_ONLINE` carries a broadcast handle (where a positive code did), and again a new one each time another publisher identity takes over the path or the broadcast returns; free each with `moq_consume_close` when you finish with it: once its successor arrives, and the last one on `MOQ_FOLLOW_EVENT_OFFLINE`, on `MOQ_FOLLOW_EVENT_END`, or when you cancel the follow. `MOQ_FOLLOW_EVENT_OFFLINE` reports the path going offline, with code `0`. `MOQ_FOLLOW_EVENT_END` is the terminal callback, with `0` or a negative error that `moq_error()` explains (where a code `<= 0` was); release `user_data` there.
`moq_origin_request` resolves one publisher identity: it retries as the routes covering the path change, and fails as unroutable only once discovery has synced with no covering route.

### Request handlers are named requests ([#6752](https://github.com/moq-dev/moq/pull/6752))

The track request-handler functions are renamed to match moq-net's `requests()`; their arguments and callbacks are unchanged:
`moq_publish_dynamic`, `moq_publish_track_dynamic`, and `moq_track_request_dynamic` are `moq_publish_requests`, `moq_publish_track_requests`, and `moq_track_request_requests`,
and `moq_publish_dynamic_cancel` is `moq_publish_requests_cancel`. `moq_origin_dynamic` is `moq_origin_claim`, under "Publishing goes through a route or a claim".

### A client asks only about what it watches ([#6165](https://github.com/moq-dev/moq/pull/6165), [#6530](https://github.com/moq-dev/moq/pull/6530))

A client session asks its relay for announcements only under paths something watches, through `moq_origin_announced`, `moq_origin_request`, or `moq_origin_follow`, instead of under its whole scope at connect.
`moq_origin_request` owns the discovery of its path, so it finds a broadcast the relay serves with nothing else watching first; no announcement stream is needed beside it.
moq-lite-03/04 sessions are unchanged.

### Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))

Every function taking a path, such as `moq_origin_route` and `moq_origin_request`, returns an error for a path with a leading, trailing, or doubled `/` instead of collapsing it. Pass the canonical path, such as `room/cam`.

### A broadcast reference waits for its sibling's announcement ([#6254](https://github.com/moq-dev/moq/pull/6254))

`moq_consume_video` and `moq_consume_audio` on a rendition whose catalog `broadcast` field names a sibling now wait for a sibling nothing announces yet instead of failing as unroutable, so a late sibling plays once it is announced.
Where you skipped such a rendition on that error, give up on it yourself with `moq_consume_video_cancel` or `moq_consume_audio_cancel`.

### Raw tracks default to untimed and a zero max age ([#10688](https://github.com/moq-dev/moq/pull/10688), [#7729](https://github.com/moq-dev/moq/pull/7729))

Both changes compile unchanged, so check every `moq_track_info` you pass.

A NULL or zeroed `moq_track_info` is now untimed, like `moq_datagram_info`: its frames take unscaled keys (`has_scale` false). `timescale_present` is gone, and any nonzero `timescale` makes the track timed. Set `timescale = 1000000` where you relied on the old microsecond default, and drop `timescale_present` wherever you set it. A scaled timestamp written to an untimed track fails, so a missed caller fails loudly.

A NULL or zeroed `moq_track_info` also advertises a zero max age, serving only the live edge, instead of no publisher limit.
`max_age_present` is gone and `max_age_us` always applies: drop the assignment where you set it to true, and set the new `max_age_unlimited`, which ignores `max_age_us`, where you relied on it being false for no limit.
An old binary's bytes no longer line up with the struct, so recompile, and zero-initialize it (`moq_track_info info = {0};`) or assign every member, since an indeterminate member is undefined behavior.

```c
moq_track_info info = { .timescale = 1000000, .max_age_unlimited = true };
int32_t track = moq_publish_track(broadcast, name, name_len, &info);
```

`moq_track_info` also gains `compression` ([#5928](https://github.com/moq-dev/moq/pull/5928)); zeroed, it is `MOQ_COMPRESSION_NONE`, as before.

### Groups are created from their first frame and addressed by start ([#9848](https://github.com/moq-dev/moq/pull/9848), [#8915](https://github.com/moq-dev/moq/pull/8915), [#8638](https://github.com/moq-dev/moq/pull/8638), [#9228](https://github.com/moq-dev/moq/pull/9228), [#9961](https://github.com/moq-dev/moq/pull/9961))

A raw group is keyed by its first frame's timestamp instead of a sequence number:

| 0.6 | 0.22 |
| --- | --- |
| `moq_publish_track_group(track)` | `moq_publish_track_group(track, payload, size, &timestamp)` |
| `moq_publish_track_group_at(track, sequence)` | `moq_publish_requests_create_group(handler, payload, size, &timestamp)` |
| `moq_publish_track_finish_at(track, final_sequence)` | `moq_publish_track_finish_at(track, final_start)` |
| `moq_group_request_sequence(request, &sequence)` | `moq_group_request_start(request, &start)` |
| `moq_publish_media_seek`, `moq_publish_container_seek` | removed |

`payload` is the group's first frame, and the group starts at `timestamp`; write its later frames with `moq_publish_group_frame`. On a scale-less track (a zero `moq_track_info.timescale`, the default), pass the group key in `value` with `has_scale` false. A start, a `final_start`, and `moq_group_request_start` are in the track's timescale.

`moq_publish_track_group` only appends: a timestamp at or before a group the track holds fails. To create a group below the newest one, out of order or replaying history, open a handler on the track with `moq_publish_track_requests` (or on a request with `moq_track_request_requests`) and pass its handle to `moq_publish_requests_create_group`. Settle gaps through the same handler with `moq_publish_requests_skip` (never produced) or `moq_publish_requests_drop` (dropped as not found, and may be created later), or end a group early with `moq_publish_group_finish_at`. A group below the newest that the track never produced stays owed while a handler lives, so readers wait on it; once the last handler is cancelled or ends, those groups are skipped.

A group request may name a reader's time start where no group starts: `moq_group_request_free` on it says so, and the reader starts at the group held below it. Group numbers cannot be pinned any more, so drop `moq_publish_media_seek` / `moq_publish_container_seek` calls; groups at the same timestamps are the same groups.

### A group abort is retryable, and a skip is final ([#10112](https://github.com/moq-dev/moq/pull/10112))

`moq_publish_group_abort(group, error_code)` is `moq_publish_group_abort(group)`: drop the code. An object built against the 0.6 header still links and runs, the extra argument ignored, but recompile.
An abort now gives the group up for now: its readers end with a cancel, and a reader still owed the group asks the track's request handler (`moq_publish_track_requests`) for it again. For a group that will never exist, call the new `moq_publish_group_skip(group)` instead: its readers end with a skip, and creating it again fails. Both consume the handle.

### `moq_publish_track_abort` is removed ([#10616](https://github.com/moq-dev/moq/pull/10616))

Replace `moq_publish_track_abort(track, error_code)` with `moq_publish_track_free(track)`, which releases the handle without finishing the track: its readers end with a drop, or as unroutable once the broadcast closed. No code reaches them. To refuse with a code, reject the track request before accepting it with `moq_track_request_abort(request, error_code)`. A `moq_publish_track_requests` handler keeps no track open: it ends with code 0 once the track is freed.

### Timestamps are exact ([#6946](https://github.com/moq-dev/moq/pull/6946))

Every microsecond timestamp is a `moq_timestamp { value, scale, has_scale }`, `value` units at `scale` units per second, so a 90 kHz tick survives a read and republish. A microsecond time `t` is `(moq_timestamp){ .value = t, .scale = 1000000, .has_scale = true }`; `has_scale` is false only on a scale-less track, where `value` is the group key.

- `moq_publish_media_frame` takes a `moq_timestamp` by value instead of `uint64_t timestamp_us`.
- `moq_publish_track_frame` and `moq_publish_group_frame` take `const moq_timestamp *timestamp`; NULL fails with `MOQ_ERROR_INVALID_POINTER`.
- `moq_audio_frame.timestamp_us`, `moq_video_encoder_frame.timestamp_us`, and `moq_video_frame.timestamp_us` are `moq_timestamp timestamp`.
- `moq_frame.timestamp_us` and `moq_datagram.timestamp_us` are `const moq_timestamp *timestamp`, never NULL, valid as long as the payload.

Recompile against the new `moq.h`.

### Timestamps only move forward ([#5803](https://github.com/moq-dev/moq/pull/5803), [#9794](https://github.com/moq-dev/moq/pull/9794), [#9848](https://github.com/moq-dev/moq/pull/9848))

`moq_publish_track_group` and `moq_publish_track_frame` fail for a timestamp at or before a group the track holds, and `moq_publish_group_frame` fails for a timestamp below the previous frame's in its group. A publisher whose timeline restarts publishes a new broadcast instead; a reordered (B-frame) stream publishes through a media track, whose payload carries its presentation time.

### Timestamps stop at 2^61 - 1 ([#6168](https://github.com/moq-dev/moq/pull/6168))

Writing a frame, or any other call that takes a timestamp, fails with `MOQ_ERROR_TIMESTAMP_OVERFLOW` for a `moq_timestamp` whose `value` is past `2^61 - 1` (or whose `scale` is zero or past `2^62 - 1`), the most moq-lite-05/06 can carry.
A received timestamp past it fails the group as a malformed track.
Clamp timestamps you build from unbounded input to `2^61 - 1`.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`moq_track_info.priority` and the subscriber priority (now `moq_range.priority`, see the subscriptions entry) are `int8_t`, and `moq_group_request_priority` writes an `int8_t`, which changes the ABI.
Higher is first and 0 is the unset midpoint, so a zeroed `moq_track_info` now uses the default priority rather than the least urgent one.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.

### Demand reads as wanted, and a joiner asks for a refresh ([#7036](https://github.com/moq-dev/moq/pull/7036), [#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`MOQ_DEMAND_USED` and `MOQ_DEMAND_UNUSED` are `MOQ_DEMAND_WANTED` and `MOQ_DEMAND_UNWANTED`, with the same values.
`moq_track_info` gains `refresh` / `refresh_present` and `refresh_interval_us` / `refresh_interval_present`, which changes its ABI; zeroed, a join never asks for a new group.
New: `moq_publish_demand_wanted(watcher, &wanted)` reads the current state, and `moq_publish_demand_refresh(watcher, on_refresh, user_data)` fires `MOQ_DEMAND_REFRESH` once a subscriber asks for a new group (the first group of a track with none, or a join the `refresh` fields judge stale): write a group starting with a keyframe or snapshot, then wait again. `moq_consume_track_refresh` asks from the subscriber side.

### Subscriptions take a `moq_delay` and ranges ([#7697](https://github.com/moq-dev/moq/pull/7697), [#5732](https://github.com/moq-dev/moq/pull/5732), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719))

`moq_subscription` is `{ moq_delay delay; const moq_range *ranges; size_t ranges_len; }`, replacing `priority`, `max_age_us`, `group_start`, `group_end`, and their `_present` flags. A zeroed struct, a NULL pointer, and `moq_subscription_defaults()` are moq-net's defaults: start at the newest group and skip a superseded one at once, as 0.6's zero `max_age_us` did.

- `max_age_us` is `delay.max_us`; set `delay.max_unlimited` for no subscriber limit. `delay.min_us`, read only when `delay.min_stated` is set, is how far behind the live edge a range with no start joins; unstated, it joins at the latest group.
- `priority` is `moq_range.priority`, and the new `moq_range.order` (`moq_order`) picks which held group is delivered first. Pass one zeroed range carrying them where you set only a priority.
- `group_start` and `group_end` are a `moq_range`'s `start` / `start_present` and `end` / `end_present`. Groups are addressed by start, not sequence: each is a `moq_timestamp` with `has_scale` false and `value` in the track's timescale, naming the group containing that time. `end` is inclusive, where 0.6's `group_end` was the first group not delivered: set it to the start of the last group you want. A range with a start is a history floor whose groups never go stale, unlike `delay.max_us`: to keep a live subscription's age budget above a floor, leave `start_present` unset, keep any `end`, and skip groups below the floor in your read loop. Several ranges deliver only the groups they cover. A non-NULL `ranges` with `ranges_len` 0 asks for no groups, unlike NULL, which is the default.

`moq_consume_track_update` fails with a negative code when the track refuses an update, such as a range time on an untimed track, leaving the subscription as it was; an update made before the subscription is established applies once it is, so a refusal then ends the consumer through its callback.

### Raw track reads deliver gaps ([#9847](https://github.com/moq-dev/moq/pull/9847))

`moq_consume_track_frame(frame, &moq_frame)` and `moq_consume_track_frame_free` are `moq_consume_track_read(read, &moq_raw_read)` and `moq_consume_track_read_free`. Branch on `kind`: `MOQ_RAW_READ_FRAME` carries the old `moq_frame` in `frame`; `MOQ_RAW_READ_GAP` reports groups `[gap.start, gap.end)` lost, with `gap.code`, `gap.reason`, and (when `gap.has_protocol`) `gap.protocol` saying why, after which the track reads on. A raw reader now reads past a group that failed for any reason, a publisher's group abort included, where it used to end the track, and reports groups it skipped as gaps instead of passing them silently. A terminal callback (`<= 0`) still ends the track.

### Finished tracks stay until the broadcast ends ([#6157](https://github.com/moq-dev/moq/pull/6157))

`moq_publish_track_finish`, `moq_publish_media_finish`, `moq_publish_container_finish`, and the encoder finishes now release the handle while the broadcast keeps the finished track listed, with its catalog rendition and demand, until `moq_publish_close`.
Publish a replacement under a new name, and expect a finished track's demand terminal callback when the broadcast closes rather than at the finish.

### Separate datagram tracks ([#7847](https://github.com/moq-dev/moq/pull/7847), [#9965](https://github.com/moq-dev/moq/pull/9965))

`moq_publish_track_datagram(track, payload, size, timestamp_us, &sequence)` is gone. Create a datagram producer with `moq_publish_datagrams(broadcast, name, name_len, &info)` and a `moq_datagram_info` (`priority`, `timescale`; zeroed is untimed, as a zeroed `moq_track_info` now is too), then write with `moq_publish_datagrams_write(producer, payload, size, &timestamp)`. A datagram is keyed by its timestamp, and the same timestamp must always carry the same payload. Finish it with `moq_publish_datagrams_finish`, or release it unfinished with `moq_publish_datagrams_free`, separately from any stream track of the same name. Use `moq_publish_datagrams_demand` and `moq_datagram_demand_priority` for aggregate subscriber priority, and `moq_publish_datagrams_requests` / `moq_datagram_request_accept` to publish on demand.

`moq_consume_datagrams` takes an `int8_t` subscriber priority before its callback and never subscribes to a stream track. `moq_datagram.timestamp_us` is `const moq_timestamp *timestamp`, never NULL. `moq_datagram.sequence` is gone, since datagrams no longer carry sequences: read the datagram's key from `timestamp` (`timestamp->value`) instead. A key names a datagram but doesn't count them, so code that counted loss from gaps between sequences has no direct replacement. `moq_consume_datagrams` returns a negative code at once when the broadcast has neither the datagram track nor a datagram request handler, and a remote name without one ends its callback with a not-found error.

### `moq_publish_finish` is removed ([#4152](https://github.com/moq-dev/moq/pull/4152), [#6660](https://github.com/moq-dev/moq/pull/6660))

Close the broadcast with `moq_publish_close`.
To end its content first, call `moq_publish_catalog_finish`; the broadcast stays up until `moq_publish_close`.
`moq_publish_close` now ends every media, raw track, container, encoder, and JSON handle still open on the broadcast with `UNROUTABLE` and releases them, so later calls on them fail; finish each track first to end it cleanly ([#6740](https://github.com/moq-dev/moq/pull/6740)).

### Media consumers and decoders take a `moq_delay` and a start ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7033](https://github.com/moq-dev/moq/pull/7033), [#9265](https://github.com/moq-dev/moq/pull/9265))

`moq_consume_video` and `moq_consume_audio` take `const moq_delay *delay` in place of `uint64_t max_age_us`; NULL is the default. `moq_video_decoder_output.max_age_us` and `moq_audio_decoder_output.max_age_us` are `moq_delay delay`, which changes both structs' layout.
Set `delay.max_us` to the old `max_age_us`, or `delay.max_unlimited` for no limit: it is how long a missing group is waited for before it is skipped, so a zero max still skips a hole at once. Set your playout delay as `delay.min_us` with `delay.min_stated`: a cold join starts that far behind the live edge. A zeroed `moq_delay` behaves like a zero `max_age_us`.
The decoder outputs gain `start` (`moq_decode_start`), and a zeroed one is `MOQ_DECODE_START_OLDEST`, which reaches back as far as `delay.max_us` keeps groups, where 0.6 started at the newest: set `delay.max_unlimited` as well to decode every cached group. Set `start = MOQ_DECODE_START_LATEST` for live playback. `moq_audio_decoder_output` also gains `fixed` (hold exactly `delay.min_us` instead of measuring the playout delay), and `moq_video_decoder_output` gains `surface` (Apple only; fails with `MOQ_ERROR_UNSUPPORTED` elsewhere). Zero-initialize both structs.

```c
moq_video_decoder_output output = {
	.delay = { .min_us = 100000, .min_stated = true, .max_us = 500000 },
	.format = MOQ_VIDEO_PIXEL_FORMAT_RGBA,
	.start = MOQ_DECODE_START_LATEST,
};
```

### Media consumers and decoders deliver reads ([#6745](https://github.com/moq-dev/moq/pull/6745), [#6923](https://github.com/moq-dev/moq/pull/6923))

`moq_decode_audio` and `moq_decode_video` call back with a read id per decoded frame, gap, or encoder end instead of a frame id. Replace `moq_decode_audio_frame` / `moq_decode_video_frame` with `moq_decode_audio_read` / `moq_decode_video_read`, which fill a `moq_audio_read` / `moq_video_read`: check `kind` (`MOQ_DECODE_READ_FRAME`, `MOQ_DECODE_READ_GAP`, `MOQ_DECODE_READ_END`) and take the frame from `frame`, the lost span from `gap`, or where the stopped encoder's media ends from `end`. Free every id with `moq_decode_audio_read_free` / `moq_decode_video_read_free` where you called the `_frame_free` functions.
`moq_consume_video` and `moq_consume_audio` do the same for encoded media: replace `moq_consume_frame` / `moq_consume_frame_free` with `moq_consume_read` / `moq_consume_read_free`, which fill a `moq_media_read` whose `frame` is the old `moq_frame`.
Skip gap and end reads to keep the old behavior, or restart playback there, since what follows does not continue what came before.

### A decoded frame can fail on its own ([#4094](https://github.com/moq-dev/moq/pull/4094))

`moq_decode_video_read` can return a conversion error for a single frame, leaving its id to be freed as usual; it used to end the stream at the terminal callback.

### Catalog consumers take a playout delay ([#8996](https://github.com/moq-dev/moq/pull/8996), [#5806](https://github.com/moq-dev/moq/pull/5806))

`moq_consume_catalog(broadcast, on_catalog, user_data)` is `moq_consume_catalog(broadcast, delay_us, on_catalog, user_data)`. The symbol is unchanged, so an object built against the old header still links and passes its arguments in the wrong slots: recompile every caller. Pass `0` to keep receiving only the newest catalog on arrival; a player that holds each update until its media reaches the update's time passes its playout delay, and reads that time with the new `moq_consume_catalog_timestamp`.
A catalog subscription whose track is lost now ends with `MOQ_ERROR_MOQ` (or `MOQ_ERROR_EXPIRED` / `MOQ_ERROR_UNSUPPORTED`) instead of `MOQ_ERROR_MUX`, a malformed catalog with `MOQ_ERROR_HANG`, and one that needs a newer reader with the new `MOQ_ERROR_UNSUPPORTED_CATALOG`.

### Consumers and decoders refuse a disabled rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))

`moq_consume_audio`, `moq_consume_video`, `moq_decode_audio`, and `moq_decode_video` return `MOQ_ERROR_NOT_FOUND` when the catalog snapshot marks the rendition disabled, instead of subscribing and waiting for a re-enable. Check `moq_consume_audio_enabled` or `moq_consume_video_enabled` on the latest snapshot first, and cancel a consumer whose rendition a newer snapshot disables.

### `stalled` is `enabled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`moq_consume_video_stalled` is `moq_consume_video_enabled`, with the meaning inverted.

### Encoders share one shape ([#10688](https://github.com/moq-dev/moq/pull/10688), [#6781](https://github.com/moq-dev/moq/pull/6781))

`moq_encode_audio` and `moq_encode_video` take `(broadcast, name, name_len, input, output, options)`. A NULL or empty `name` names the track after the codec, so pass `NULL, 0` to `moq_encode_video` to keep its 0.6 naming.

- `moq_encode_video`'s trailing `uint32_t bandwidth` is `const moq_video_encode_options *options`: pass `NULL` where you passed `0`, or `&(moq_video_encode_options){.bandwidth = bandwidth}`. Its `lower` field takes the handle of the next lower rendition's encoder, to disable this one while its bandwidth grant cannot fund it; that needs a `bandwidth` and a bitrate above the lower encoder's.
- `moq_encode_audio`'s trailing `uint32_t bandwidth` is `const moq_audio_encode_options *options`: pass `NULL` where you passed `0`, or `&(moq_audio_encode_options){.bandwidth = bandwidth}`.
- `moq_audio_encoder_output.codec` is a `moq_audio_codec` discriminant (`MOQ_AUDIO_CODEC_OPUS`, `_PCM`, `_AAC`), like `moq_video_encoder_output.codec`, instead of a string plus `codec_len`.
- `moq_audio_encoder_output.bitrate` and `frame_duration_us` widen to `uint64_t`, like video's `bitrate` and `join_us`.

```c
moq_audio_encoder_output output = { .codec = MOQ_AUDIO_CODEC_OPUS, .bitrate = 128000 };
int32_t audio = moq_encode_audio(broadcast, NULL, 0, &input, &output, NULL);
```

`moq_reservation_rate` reports the slice the track would get back while nothing subscribes to it, instead of no grant. A reservation from `moq_encode_video_reservation` or `moq_encode_audio_reservation` stops reporting a rate once its producer finishes ([#8964](https://github.com/moq-dev/moq/pull/8964)).

### `moq_video_encoder_backend` replaces `moq_video_encoder_kind`, and `gop` is `join_us` ([#9923](https://github.com/moq-dev/moq/pull/9923), [#8121](https://github.com/moq-dev/moq/pull/8121))

`moq_video_encoder_kind` / `MOQ_VIDEO_ENCODER_KIND_*` are `moq_video_encoder_backend` / `MOQ_VIDEO_ENCODER_BACKEND_*` (same values), and `moq_video_encoder_output.kind` is `backend`. The old names stay as deprecated aliases of the new ones, so code using them compiles with a deprecation warning: move to the new names. The `kind` field shares `backend`'s storage in C11 and later and in C++; pre-C11 C sees only `backend`. `moq_video_encoder_output.gop` (a frame count) is `uint64_t join_us`, the time between keyframes in microseconds; `gop = 60` at 30 fps is `.join_us = 2000000`, and 0 still uses 2 seconds. The field widens, so recompile.

### The Annex B video formats are `H264` and `H265` ([#9129](https://github.com/moq-dev/moq/pull/9129))

`MOQ_VIDEO_FORMAT_AVC3` is `MOQ_VIDEO_FORMAT_H264` and `MOQ_VIDEO_FORMAT_HEV1` is `MOQ_VIDEO_FORMAT_H265`, with the same values. Rename them.

### Exact encoder rates ([#6432](https://github.com/moq-dev/moq/pull/6432))

`moq_video_encoder_input.framerate` is now `moq_video_frame_rate { numerator,
denominator }`, changing the C ABI layout. Replace `30` with `{30, 1}` or use
`{30000, 1001}` for an exact fractional rate. Both components must be nonzero;
rates above 1,000,000 fps are refused. Recompile callers with the generated header
and matching native library. Invalid rational rates return `MOQ_ERROR_INVALID_CONFIG`.

### Video rendition preference ([#6410](https://github.com/moq-dev/moq/pull/6410))

`moq_video_config` gains `int32_t preference`. Initialize it to `0` to keep the default ranking; higher values are preferred and compatibility transcodes use `-1`. Rebuild C consumers against the matching header and library because the struct layout changes.

### Pre-encoded simulcast ([#7947](https://github.com/moq-dev/moq/pull/7947))

`moq_video_init` gains `lower`, changing its C ABI layout. Rebuild against the
regenerated `moq.h` and matching library, zero-initialize the struct, and set
`lower` to the next lower pre-encoded video media handle (0 for none).
Use `moq_publish_media_set_enabled` to advertise disabled video renditions,
and `moq_allocator_reserve_media` with the new `moq_rate_control_*` handles to
adapt an external encoder to its reservation. Close controls and reservations
separately. No wire format changes.

### Authored configs keep their identity ([#7110](https://github.com/moq-dev/moq/pull/7110))

`moq_publish_video_config` and `moq_publish_audio_config` return `MOQ_ERROR_MUX` for a repeat call that changes the rendition's `codec`, `description`, or `container`, or an audio `sample_rate` or `channel_count`.
Publish media with a new identity under a new name, and remove the old rendition.
Tracks published with `moq_publish_video` or `moq_publish_audio` take a new name such as `<name>/1` when the stream's decoder identity changes, so read the name from the catalog rather than caching it.
A frame passed to `moq_encode_video_frame` that moves the rendition to a new track, such as a resume at a ceiling past the declared level, reserves bandwidth against the new track, so call `moq_encode_video_reservation` again rather than holding the first handle.

### `MOQ_CONTAINER_FORMAT_FMP4` unwraps to Legacy ([#6250](https://github.com/moq-dev/moq/pull/6250))

A container import with `MOQ_CONTAINER_FORMAT_FMP4` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. A reader that follows the catalog's container needs no change.
libmoq has no CMAF passthrough; republish CMAF through the Rust `moq_mux::container::fmp4::Import::with_cmaf(true)` or `moq import fmp4 --cmaf`.

### `moq_publish_media_flush` is removed ([#6595](https://github.com/moq-dev/moq/pull/6595))

Catalog jitter and delay are measured from frame timestamps. Delete `moq_publish_media_flush` calls.

### Compression moves to the track

`moq_json_snapshot_config.compression`, `moq_json_stream_config`, `moq_binary_config`, and the `moq_publish_binary_snapshot*` and `moq_publish_binary_stream*` functions are removed.
`moq_publish_json_stream`, `moq_consume_json_snapshot`, and `moq_consume_json_stream` drop their `config` argument.
JSON tracks are created with `compression` set to `MOQ_COMPRESSION_DEFLATE`, and a consumer reads one like a plain track. Publish opaque bytes on a raw track with `moq_publish_track`.

### JSON writes take a timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691), [#7614](https://github.com/moq-dev/moq/pull/7614))

`moq_publish_json_snapshot_update` and `moq_publish_json_stream_append` take a trailing `const moq_timestamp *timestamp`, the value's time on the broadcast clock; the new `moq_publish_json_window_push` and `moq_publish_json_window_pop` take one too. NULL fails with `MOQ_ERROR_INVALID_POINTER` and publishes nothing.
Read the broadcast clock with the new `moq_publish_catalog_now(broadcast, &now)` and stamp both media frames and JSON writes from it, so every track shares its epoch; media on a timeline of its own advertises the gap to the JSON tracks as catalog `delay`.

```c
moq_timestamp now;
if (moq_publish_catalog_now(broadcast, &now) == 0) moq_publish_json_snapshot_update(snapshot, json, json_len, &now);
```

### JSON values carry their timestamp ([#5677](https://github.com/moq-dev/moq/pull/5677), [#6946](https://github.com/moq-dev/moq/pull/6946))

`moq_json_value` gains `const moq_timestamp *timestamp`, never NULL and valid as long as `json`, which changes its ABI.
A snapshot consumer's callback now fires for each state in order instead of only the newest, skipping a state a newer one superseded before it was read.

### JSON snapshot `delta_ratio` is `deltas` ([#6054](https://github.com/moq-dev/moq/pull/6054))

`moq_json_snapshot_config.delta_ratio` is replaced by `bool deltas`.
Set `deltas = false` where you set `delta_ratio = 0`, and `deltas = true` for any positive ratio.
With deltas on, the track carries a refresh ratio of 8 and the producer restates the value in a new group when a joiner asks.

### One not-found code ([#10688](https://github.com/moq-dev/moq/pull/10688))

`MOQ_ERROR_SESSION_NOT_FOUND`, `_ORIGIN_`, `_ANNOUNCEMENT_`, `_BROADCAST_`, `_CATALOG_`, `_MEDIA_`, `_TRACK_`, `_FRAME_`, and `_GROUP_NOT_FOUND` (-21 to -28 and -32) are gone. Every missing handle or resource now returns `MOQ_ERROR_NOT_FOUND` (-8). Match that one code, and read `moq_error()` to see which handle was missing.

### `MOQ_PROTOCOL_KIND_KEY_VALUE_FORMATTING` is removed ([#8955](https://github.com/moq-dev/moq/pull/8955))

That code arrives as `MOQ_PROTOCOL_KIND_UNKNOWN`; compare `moq_protocol_error.code` instead. New kinds (values 25 to 32) and error codes (`MOQ_ERROR_EXPIRED` through `MOQ_ERROR_UNSUPPORTED`, -42 to -46) are added, so handle unknown values where you switch on either. A stream a peer resets with NOT\_SUPPORTED returns `MOQ_ERROR_UNSUPPORTED` instead of `MOQ_ERROR_MOQ`.

### Background panics are reported ([#5562](https://github.com/moq-dev/moq/pull/5562))

A panic in a background task reports `MOQ_ERROR_PANIC`, and other handles keep running.

### OpenH264 is a build feature ([#5771](https://github.com/moq-dev/moq/pull/5771))

The release archives and the CMake build still carry the software H.264 fallback.
A bare `cargo build -p libmoq` leaves it out; add `--features openh264` to keep it.

## 0.5 -> 0.6

### One client config

The 41 `moq_client_*` setters are one zero-initializable `moq_client_config`, whose durations are `_us`, passed to `moq_session_connect` instead of `moq_client_connect`.

```c
moq_client_config config = { .tls_disable_verify = true };
moq_session_connect(url, url_len, &config, origin, 0, on_status, user_data);
```

### Publish split by kind

`moq_publish_media` is `moq_publish_audio`, `moq_publish_video`, or `moq_publish_container`, and the raw encoders are `moq_encode_audio*` / `moq_encode_video*`.
Formats are enums instead of strings.

```c
moq_audio_init init = { .format = MOQ_AUDIO_FORMAT_OPUS, .init = opus_head, .init_len = opus_head_len };
int track = moq_publish_audio(broadcast, &init);
```

### Announcement renames

| Before | After |
| --- | --- |
| `moq_announced` | `moq_announce_update` |
| `moq_origin_consume_announced` | `moq_origin_announced_broadcast` |
| `moq_broadcast_request_abort` | `moq_broadcast_request_reject` |
