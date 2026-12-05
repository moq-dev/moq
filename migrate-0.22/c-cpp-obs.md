# 0.22 migration ledger: libmoq, moq-c, C++, and OBS

## rs/libmoq (libmoq 0.6.27 -> 0.22)

Baseline: the `origin/release` source of `rs/libmoq` (0.6.27) against HEAD, plus the `moq.h` section of `api-diff-report.md`. Many entries in `## 0.6 -> 0.22` describe a step between two `main` states (names such as `moq_publication_*`, `moq_broadcast_prepared_*`, `moq_origin_requests`, `moq_origin_route_prefix`, `moq_anchor`, `MOQ_ANNOUNCE_KIND_START`, `moq_session_failure`, `moq_publish_json_window_*` as a changed call) that 0.6.27 never shipped. The corrections below restate each against 0.6.27. Entries not listed stay as they are.

### Corrections to `## Unreleased`

(The section is headed `## 0.6 -> 0.22`; these apply to it.)

- "Pre-encoded simulcast": add the PR link to the heading: `### Pre-encoded simulcast ([#7947](https://github.com/moq-dev/moq/pull/7947))`.
- "Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678))": written against `main`'s `_START`/`_RESTART`/`_TAKEOVER` kinds and `predecessor` field, none of which 0.6 had; captures and the filter are gone since [#9800](https://github.com/moq-dev/moq/pull/9800); the follow callback moves to the follow entry. Replace the heading and body with:
  > ### Announcements are a listing of present and absent paths ([#7678](https://github.com/moq-dev/moq/pull/7678), [#9800](https://github.com/moq-dev/moq/pull/9800), [#4111](https://github.com/moq-dev/moq/pull/4111))
  >
  > `moq_origin_announced(origin, prefix, prefix_len, filter, filter_len, on_announce, user_data)` is `moq_origin_announced(origin, &config, on_announce, user_data)`, where `moq_announce_config` holds `prefix`, `prefix_len`, and `hidden` (also list paths with a segment starting with `.` below the prefix). NULL lists every visible path. Filter patterns are gone: list the covering prefix and match the paths you want yourself.
  >
  > ```c
  > moq_announce_config config = { .prefix = prefix, .prefix_len = prefix_len };
  > moq_origin_announced(origin, &config, on_announce, user_data);
  > ```
  >
  > `moq_origin_announced_info` fills a `moq_announce_event` instead of a `moq_announce_update`: `prefix`, `prefix_len`, `kind`, and `route`. `captures`, `captures_len`, and `has_captures` are gone, and `active` is `kind`: `MOQ_ANNOUNCE_KIND_PRESENT` where `active` was true, `MOQ_ANNOUNCE_KIND_ABSENT` where it was false. Another publisher identity taking a path over keeps it present and is not reported here; follow the path with `moq_origin_follow` to see the broadcast change. `route` is a `moq_route_info`: `cost`, `identity` (a handle the announcement owns, valid until `moq_origin_announced_free`; never pass it to `moq_identity_free`), and `available` (whether a usable path reaches the route's origin). Recompile against the new `moq.h`.
- "Publishing goes through one route handle": rewritten from the `main`-only `moq_publication_*`, `moq_origin_requests`, `moq_origin_route_prefix`, `moq_broadcast_prepared_*`, and `moq_route_instance` names (none in 0.6.27; the last two are `moq_origin_claim` and `moq_route_identity` since [#8292](https://github.com/moq-dev/moq/pull/8292) and [#9720](https://github.com/moq-dev/moq/pull/9720)). Replace the heading and body with:
  > ### Publishing goes through a route or a claim ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292), [#8293](https://github.com/moq-dev/moq/pull/8293), [#4661](https://github.com/moq-dev/moq/pull/4661))
  >
  > A route handle owns an exact path's broadcast and its advertisement:
  >
  > - `moq_origin_create_broadcast(origin, path, path_len)` is `moq_origin_route(origin, path, path_len, &options)`, which returns a route handle; `moq_route_broadcast(route)` returns the broadcast handle to fill with the `moq_publish_*` functions.
  > - `moq_publish_announce(broadcast, &route)` is `moq_route_announce(route)`, and re-pricing is `moq_route_set_cost(route, cost)`. `moq_publish_unannounce(broadcast)` is `moq_route_withdraw(route)`.
  > - A route is visible at once unless `options.hidden` is set, where 0.6 kept a created broadcast unroutable until announced. Set `hidden` and call `moq_route_announce` after filling the catalog to keep the old order.
  > - Hold the route while the broadcast should stay announced: `moq_route_free` retracts it, and `moq_publish_close` ends both.
  >
  > A claim handle serves requests under a prefix:
  >
  > - `moq_origin_dynamic(origin, prefix, prefix_len, &route, on_request, user_data)` is `moq_origin_claim(origin, prefix, prefix_len, &options, on_request, user_data)`. `moq_origin_dynamic_update(dynamic, &route)` is `moq_claim_set_cost(claim, cost)`, and `moq_origin_dynamic_cancel` is `moq_claim_free`. `moq_claim_announce` and `moq_claim_withdraw` show and hide it.
  > - `moq_broadcast_request_accept(request, broadcast)` is `moq_broadcast_request_route(request, &options)`, which returns a route owning a new broadcast for that exact path: create it hidden to fill the catalog first, then `moq_route_announce`. To answer with a broadcast consumer you already hold, `moq_broadcast_request_serve(request, consumer)` serves it without announcing an exact route; the consumer stays yours to free.
  >
  > The `moq_route` struct is gone. Pass a `moq_route_options` (`cost`, `identity`, `hidden`) to `moq_origin_route`, `moq_origin_claim`, and `moq_broadcast_request_route`; zeroed or NULL is visible at once, cost 0, under a fresh identity. `hops`, `cold`, and `has_cold` have no replacement: the origin builds the hop chain, and a route has one cost. `identity` points to a `moq_stable_identity { id, epoch }` for a publisher that continues its group starts across restarts. Borrow the identity handle and record for the call and raise the epoch on each restart. Leave the pointer NULL for a fresh identity. `moq_route_identity(route)` returns the route's identity as a new handle the caller frees with `moq_identity_free`.
- "Separate datagram tracks": names `moq_publish_datagrams_append` and `moq_publish_datagrams_insert`, which [#9965](https://github.com/moq-dev/moq/pull/9965) replaced with `moq_publish_datagrams_write` before any release, and omits the `moq_datagram` changes. Replace the heading and body with:
  > ### Separate datagram tracks ([#7847](https://github.com/moq-dev/moq/pull/7847), [#9965](https://github.com/moq-dev/moq/pull/9965))
  >
  > `moq_publish_track_datagram(track, payload, size, timestamp_us, &sequence)` is gone. Create a datagram producer with `moq_publish_datagrams(broadcast, name, name_len, &info)` and a `moq_datagram_info` (`priority`, `timescale`; zeroed is untimed, like a stream track's `moq_track_info`), then write with `moq_publish_datagrams_write(producer, payload, size, &timestamp)`. A datagram is keyed by its timestamp, and the same timestamp must always carry the same payload. End it with `moq_publish_datagrams_finish`, which also releases the handle, or stop it unfinished with `moq_publish_datagrams_free`, whose readers then fail; either ends it separately from any stream track of the same name. Use `moq_publish_datagrams_demand` and `moq_datagram_demand_priority` for aggregate subscriber priority, and `moq_publish_datagrams_requests` / `moq_datagram_request_accept` to publish on demand.
  >
  > `moq_consume_datagrams` takes an `int8_t` subscriber priority before its callback and never subscribes to a stream track. `moq_datagram.timestamp_us` is `const moq_timestamp *timestamp`, never NULL. `moq_datagram.sequence` is gone, since [#9965](https://github.com/moq-dev/moq/pull/9965) dropped datagram sequences: read the datagram's key from `timestamp` (`timestamp->value`) instead. A key names a datagram but doesn't count them, so code that counted loss from gaps between sequences has no direct replacement. It returns a negative code at once when the broadcast has neither the datagram track nor a datagram request handler, and a remote name without one ends its callback with a not-found error.
- "JSON writes refuse a NULL timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))": 0.6.27's `moq_publish_json_snapshot_update` and `moq_publish_json_stream_append` took no timestamp at all, and the window calls are new. Replace the body with:
  > `moq_publish_json_snapshot_update` and `moq_publish_json_stream_append` take a trailing `const moq_timestamp *timestamp`, the value's time on the broadcast clock; the new `moq_publish_json_window_push` and `moq_publish_json_window_pop` take one too. NULL fails with `MOQ_ERROR_INVALID_POINTER` and publishes nothing.
  > Read the broadcast clock with the new `moq_publish_catalog_now(broadcast, &now)` and stamp both media frames and JSON writes from it, so every track shares its epoch; media on a timeline of its own advertises the gap to the JSON tracks as catalog `delay`.
- "JSON window edits take a timestamp": drop. 0.6.27 had no JSON window; the corrected #7691 entry above covers the timestamp ([#7614](https://github.com/moq-dev/moq/pull/7614)).
- "Subscriptions take a `moq_delay` ([#7697](https://github.com/moq-dev/moq/pull/7697))": written against `main`'s `max_delay_us`/`max_delay_present`, and names `min_unstated`, which [#9265](https://github.com/moq-dev/moq/pull/9265) inverted to `min_stated`; priority and order moved into ranges in [#9719](https://github.com/moq-dev/moq/pull/9719). Replace the heading and body with:
  > ### Subscriptions take a `moq_delay` and ranges ([#7697](https://github.com/moq-dev/moq/pull/7697), [#5732](https://github.com/moq-dev/moq/pull/5732), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719))
  >
  > `moq_subscription` is `{ moq_delay delay; const moq_range *ranges; size_t ranges_len; }`, replacing `priority`, `max_age_us`, `group_start`, `group_end`, and their `_present` flags. A zeroed struct, a NULL pointer, and `moq_subscription_defaults()` are moq-net's defaults: start at the newest group and skip a superseded one at once, as 0.6's zero `max_age_us` did.
  >
  > - `max_age_us` is `delay.max_us`; set `delay.max_unlimited` for no subscriber limit. `delay.min_us`, read only when `delay.min_stated` is set, is how far behind the live edge a range with no start joins; unstated, it joins at the latest group.
  > - `priority` is `moq_range.priority`, and the new `moq_range.order` (`moq_order`) picks which held group is delivered first. Pass one zeroed range carrying them where you set only a priority.
  > - `group_start` and `group_end` are a `moq_range`'s `start` / `start_present` and `end` / `end_present`. Groups are addressed by start, not sequence: each is a `moq_timestamp` with `has_scale` false and `value` in the track's timescale, naming the group containing that time. Several ranges deliver only the groups they cover. A non-NULL `ranges` with `ranges_len` 0 asks for no groups, unlike NULL, which is the default.
  >
  > `moq_consume_track_update` fails with a negative code when the track refuses an update, such as a range time on an untimed track, leaving the subscription as it was; an update made before the subscription is established applies once it is, so a refusal then ends the consumer through its callback.
- "Announcement captures are required ([#7484](https://github.com/moq-dev/moq/pull/7484))": drop. `captures` is removed entirely since [#9800](https://github.com/moq-dev/moq/pull/9800); the corrected announcements entry covers it.
- "Media consumers take a `moq_delay` ([#7311](https://github.com/moq-dev/moq/pull/7311))": 0.6.27's argument and fields are `max_age_us`, not `max_delay_us`; the zeroed-`min` wording predates [#9265](https://github.com/moq-dev/moq/pull/9265); the decoders' new `start` field changes a zeroed struct's behavior ([#7033](https://github.com/moq-dev/moq/pull/7033)). Replace the heading and body with:
  > ### Media consumers and decoders take a `moq_delay` and a start ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7033](https://github.com/moq-dev/moq/pull/7033), [#9265](https://github.com/moq-dev/moq/pull/9265))
  >
  > `moq_consume_video` and `moq_consume_audio` take `const moq_delay *delay` in place of `uint64_t max_age_us`; NULL is the default. `moq_video_decoder_output.max_age_us` and `moq_audio_decoder_output.max_age_us` are `moq_delay delay`, which changes both structs' layout.
  > Set `delay.max_us` to the old `max_age_us`, or `delay.max_unlimited` for no limit: it is how long a missing group is waited for before it is skipped, so a zero max still skips a hole at once. Set your playout delay as `delay.min_us` with `delay.min_stated`: a cold join starts that far behind the live edge. A zeroed `moq_delay` behaves like a zero `max_age_us`.
  > The decoder outputs gain `start` (`moq_decode_start`), and a zeroed one is `MOQ_DECODE_START_OLDEST`, which decodes every cached group, where 0.6 started at the newest. Set `start = MOQ_DECODE_START_LATEST` for live playback. `moq_audio_decoder_output` also gains `fixed` (hold exactly `delay.min_us` instead of measuring the playout delay), and `moq_video_decoder_output` gains `surface` (Apple only; fails with `MOQ_ERROR_UNSUPPORTED` elsewhere). Zero-initialize both structs.
- "Request handlers are named requests ([#6752](https://github.com/moq-dev/moq/pull/6752))": its first rename is wrong at net, since `moq_origin_dynamic` is `moq_origin_claim` (see the route entry). Replace the body with:
  > The track request-handler functions are renamed to match moq-net's `requests()`; their arguments and callbacks are unchanged:
  > `moq_publish_dynamic`, `moq_publish_track_dynamic`, and `moq_track_request_dynamic` are `moq_publish_requests`, `moq_publish_track_requests`, and `moq_track_request_requests`,
  > and `moq_publish_dynamic_cancel` is `moq_publish_requests_cancel`. `moq_origin_dynamic` is `moq_origin_claim`, under "Publishing goes through a route or a claim".
- "`moq_encode_video` takes a `moq_video_encode_options`": add the link and #8964's behavior change. Replace the heading and append a line:
  > ### `moq_encode_video` takes a `moq_video_encode_options` ([#6781](https://github.com/moq-dev/moq/pull/6781))
  >
  > (existing body, with its fourth-argument wording replaced by the sixth argument of the `(broadcast, name, name_len, input, output, options)` form from [#10688](https://github.com/moq-dev/moq/pull/10688), passing `NULL, 0` for the codec-derived track name; then:) A reservation from `moq_encode_video_reservation` or `moq_encode_audio_reservation` stops reporting a rate once its producer finishes ([#8964](https://github.com/moq-dev/moq/pull/8964)).
- "Decoders deliver reads": `end_us` is `end` since [#6946](https://github.com/moq-dev/moq/pull/6946), and the encoded media consumers changed the same way ([#6923](https://github.com/moq-dev/moq/pull/6923)) with no entry. Replace the heading and body with:
  > ### Media consumers and decoders deliver reads ([#6745](https://github.com/moq-dev/moq/pull/6745), [#6923](https://github.com/moq-dev/moq/pull/6923))
  >
  > `moq_decode_audio` and `moq_decode_video` call back with a read id per decoded frame, gap, or encoder end instead of a frame id. Replace `moq_decode_audio_frame` / `moq_decode_video_frame` with `moq_decode_audio_read` / `moq_decode_video_read`, which fill a `moq_audio_read` / `moq_video_read`: check `kind` (`MOQ_DECODE_READ_FRAME`, `MOQ_DECODE_READ_GAP`, `MOQ_DECODE_READ_END`) and take the frame from `frame`, the lost span from `gap`, or where the stopped encoder's media ends from `end`. Free every id with `moq_decode_audio_read_free` / `moq_decode_video_read_free` where you called the `_frame_free` functions.
  > `moq_consume_video` and `moq_consume_audio` do the same for encoded media: replace `moq_consume_frame` / `moq_consume_frame_free` with `moq_consume_read` / `moq_consume_read_free`, which fill a `moq_media_read` whose `frame` is the old `moq_frame`.
  > Skip gap and end reads to keep the old behavior, or restart playback there, since what follows does not continue what came before.
- "Sessions report a lifecycle snapshot": names fields `failure` and `protocol` that [#8370](https://github.com/moq-dev/moq/pull/8370) moved into a per-phase union, and `moq_session_failure`, which 0.6.27 never had. Replace the heading and body with:
  > ### Sessions report a lifecycle snapshot ([#6487](https://github.com/moq-dev/moq/pull/6487), [#8370](https://github.com/moq-dev/moq/pull/8370))
  >
  > `moq_session_connect` and `moq_session_request_accept` take a `moq_state_callback` instead of a `moq_status_callback`: `void on_state(void *user_data, const moq_connection_state *state)`.
  > Each change delivers a `moq_connection_state` with `phase`, `connects`, and `data`, a union keyed by `phase`: `data.connected.version` and `data.migrating.version` name the live protocol, and `data.connecting.failure`, `data.disconnected.failure`, `data.migrating.failure`, and `data.closed.failure` carry an error code. Copy what you keep, since it is valid only during the callback.
  > Read `state->connects` where you read a positive status code. A failed dial or a dropped connection now fires the callback with a negative failure, which `moq_error()` describes during the callback.
  > The terminal call has phase `MOQ_CONNECTION_PHASE_CLOSED`, with `data.closed.failure` zero after `moq_session_close`, or the error that ended the session, where the terminal status code used to be. Release `user_data` there, as before.
  > `moq_connection_snapshot.protocol` is `version`.
- "Exact encoder rates and publication options": add the link: `### Exact encoder rates and publication options ([#6432](https://github.com/moq-dev/moq/pull/6432))`.
- "Video rendition preference": add the link: `### Video rendition preference ([#6410](https://github.com/moq-dev/moq/pull/6410))`.
- "A broadcast reference waits for its sibling's announcement (#6254)": link the PR: `([#6254](https://github.com/moq-dev/moq/pull/6254))`. Same link form for every other bare `(#NNNN)` heading in this section.
- "JSON snapshot `delta_ratio` is `deltas`": add the link: `([#6054](https://github.com/moq-dev/moq/pull/6054))`.
- "Priorities are signed (#6142)": `moq_subscription.priority` is `moq_range.priority` since [#9719](https://github.com/moq-dev/moq/pull/9719). Replace the first line with:
  > `moq_track_info.priority` and the subscriber priority (now `moq_range.priority`, see the subscriptions entry) are `int8_t`, and `moq_group_request_priority` writes an `int8_t`, which changes the ABI.
- "`moq_origin_follow` replaces `moq_origin_announced_broadcast`, and both resolutions take an instance (...)": `instance, instance_len` is a `uint32_t identity` handle since [#8366](https://github.com/moq-dev/moq/pull/8366) and [#9720](https://github.com/moq-dev/moq/pull/9720); the follow callback change sits in the announcements entry, and "`moq_origin_follow` delivers every publisher instance (#5700)" restates part of it. Replace the heading and body with:
  > ### `moq_origin_follow` replaces `moq_origin_announced_broadcast`, and both resolutions take an identity ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7678](https://github.com/moq-dev/moq/pull/7678), [#9720](https://github.com/moq-dev/moq/pull/9720))
  >
  > `moq_origin_announced_broadcast(origin, path, path_len, on_broadcast, user_data)` is `moq_origin_follow(origin, path, path_len, identity, on_follow, user_data)`, and `moq_origin_announced_broadcast_cancel` is `moq_origin_follow_cancel`. `moq_origin_request` takes the same `uint32_t identity` after `path_len`. Pass `0` to accept whichever publisher identity serves the path, or an identity handle (one an announcement reported, or from `moq_identity_parse`) to refuse every other.
  > `on_follow` is a `moq_follow_callback`, `(void *user_data, moq_follow_event event, int32_t code)`, instead of a `moq_status_callback`. `MOQ_FOLLOW_EVENT_ONLINE` carries a broadcast handle (where a positive code did), and again a new one each time another publisher identity takes over the path or the broadcast returns; free each with `moq_consume_close` when you finish with it: once its successor arrives, and the last one on `MOQ_FOLLOW_EVENT_OFFLINE`, on `MOQ_FOLLOW_EVENT_END`, or when you cancel the follow. `MOQ_FOLLOW_EVENT_OFFLINE` reports the path going offline, with code `0`. `MOQ_FOLLOW_EVENT_END` is the terminal callback, with `0` or a negative error that `moq_error()` explains (where a code `<= 0` was); release `user_data` there.
  > `moq_origin_request` resolves one publisher identity: it retries as the routes covering the path change, and fails as unroutable only once discovery has synced with no covering route.
- "A client asks only about what it watches (#6165)": [#6530](https://github.com/moq-dev/moq/pull/6530) extended it to moq-transport, as its Impact asks. Replace the body with:
  > A client session asks its relay for announcements only under paths something watches, through `moq_origin_announced`, `moq_origin_request`, or `moq_origin_follow`, instead of under its whole scope at connect ([#6165](https://github.com/moq-dev/moq/pull/6165), [#6530](https://github.com/moq-dev/moq/pull/6530)).
  > `moq_origin_request` owns the discovery of its path, so it finds a broadcast the relay serves with nothing else watching first; no announcement stream is needed beside it.
  > moq-lite-03/04 sessions are unchanged.
- "Timestamps stop at 2^61 - 1 microseconds (#6168)": timestamps are `moq_timestamp` since [#6946](https://github.com/moq-dev/moq/pull/6946). Replace the heading and first line with:
  > ### Timestamps stop at 2^61 - 1 ([#6168](https://github.com/moq-dev/moq/pull/6168))
  >
  > Writing a frame, or any other call that takes a timestamp, fails with `MOQ_ERROR_TIMESTAMP_OVERFLOW` for a `moq_timestamp` whose `value` is past `2^61 - 1` (or whose `scale` is zero or past `2^62 - 1`), the most moq-lite-05/06 can carry.
- "A claim answers by publishing (#5678)": drop. `moq_broadcast_request_prepare` and `moq_broadcast_prepared_*` never shipped and are gone; the corrected route entry states the net change from `moq_broadcast_request_accept` and `moq_origin_dynamic_update`.
- "Anchors can name a time (#6074)": drop. `moq_anchor` never shipped and is gone since [#9265](https://github.com/moq-dev/moq/pull/9265); its `moq_consume_track_update` sentence moved into the subscriptions entry.
- "JSON values carry their timestamp (#5677)": `timestamp_us`/`timestamp_present` became a pointer in [#6946](https://github.com/moq-dev/moq/pull/6946). Replace the heading and body with:
  > ### JSON values carry their timestamp ([#5677](https://github.com/moq-dev/moq/pull/5677), [#6946](https://github.com/moq-dev/moq/pull/6946))
  >
  > `moq_json_value` gains `const moq_timestamp *timestamp`, never NULL and valid as long as `json`, which changes its ABI.
  > A snapshot consumer's callback now fires for each state in order instead of only the newest, skipping a state a newer one superseded before it was read.
- "Ranges filter reads (#5929)": drop; the subscriptions entry says several ranges deliver only the groups they cover.
- "Demand reports the wanted group (#5930)": `moq_publish_demand_wanted(watcher, &group, &present)` is `moq_publish_demand_wanted(watcher, &wanted)` since [#9054](https://github.com/moq-dev/moq/pull/9054), the watcher no longer repeats on a wanted group, and the `MOQ_DEMAND_USED` rename ([#7036](https://github.com/moq-dev/moq/pull/7036)) has no entry. Replace the heading and body with:
  > ### Demand reads as wanted, and a joiner asks for a refresh ([#7036](https://github.com/moq-dev/moq/pull/7036), [#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))
  >
  > `MOQ_DEMAND_USED` and `MOQ_DEMAND_UNUSED` are `MOQ_DEMAND_WANTED` and `MOQ_DEMAND_UNWANTED`, with the same values.
  > `moq_track_info` gains `refresh` / `refresh_present` and `refresh_interval_us` / `refresh_interval_present`, which changes its ABI; zeroed, a join never asks for a new group.
  > New: `moq_publish_demand_wanted(watcher, &wanted)` reads the current state, and `moq_publish_demand_refresh(watcher, on_refresh, user_data)` fires `MOQ_DEMAND_REFRESH` once a subscriber asks for a new group (the first group of a track with none, or a join the `refresh` fields judge stale): write a group starting with a keyframe or snapshot, then wait again. `moq_consume_track_refresh` asks from the subscriber side.
- "Subscriptions carry group ranges (#5732)": drop; covered by the subscriptions entry.
- "`moq_origin_follow` delivers every publisher instance (#5700)": drop; folded into the follow entry.
- "A timed track refuses a group that rewinds (#5803)": group sequences are gone since [#9848](https://github.com/moq-dev/moq/pull/9848), so "lower-sequence group" no longer exists. Replace the heading and body with:
  > ### Timestamps only move forward ([#5803](https://github.com/moq-dev/moq/pull/5803), [#9794](https://github.com/moq-dev/moq/pull/9794), [#9848](https://github.com/moq-dev/moq/pull/9848))
  >
  > `moq_publish_track_group` and `moq_publish_track_frame` fail for a timestamp at or before a group the track holds, and `moq_publish_group_frame` fails for a timestamp below the previous frame's in its group. A publisher whose timeline restarts publishes a new broadcast instead; a reordered (B-frame) stream publishes through a media track, whose payload carries its presentation time.
- "Announcements carry a kind (#4266, #4384, #5087)": drop. `_START`, `_UPDATE`, `_END`, and `_RESTART` never shipped and are gone; the corrected announcements entry maps `active` to `kind`.
- "`moq_origin_announced` takes a config (#4111)": drop; folded into the announcements entry, since the config's `filter` is gone ([#9800](https://github.com/moq-dev/moq/pull/9800)).
- "Frames say whether they are timed": `timestamp_present` is gone since [#6946](https://github.com/moq-dev/moq/pull/6946). Replace with the "Timestamps are exact" missing note below.
- "Subscriber staleness is `max_delay_us`": drop. `max_delay_us` never shipped; 0.6's `max_age_us` maps straight to `delay.max_us` (subscriptions and media consumer entries).
- "Routes have one cost (#4661)": drop; the `moq_route` struct is gone, and the route entry says `cold` has no replacement.
- "`moq_publish_finish` is removed (#4152)": add [#6660](https://github.com/moq-dev/moq/pull/6660) to the heading and state the close change from [#6740](https://github.com/moq-dev/moq/pull/6740). Replace the body with:
  > Close the broadcast with `moq_publish_close`.
  > To end its content first, call `moq_publish_catalog_finish`; the broadcast stays up until `moq_publish_close`.
  > `moq_publish_close` now ends every media, raw track, container, encoder, and JSON handle still open on the broadcast with `UNROUTABLE` and releases them, so later calls on them fail; finish each track first to end it cleanly ([#6740](https://github.com/moq-dev/moq/pull/6740)).
- "A decoded frame can fail on its own (#4094)": the function is `moq_decode_video_read` since [#6745](https://github.com/moq-dev/moq/pull/6745). Replace the body with:
  > `moq_decode_video_read` can return a conversion error for a single frame, leaving its id to be freed as usual; it used to end the stream at the terminal callback.

### Missing notes

#### Groups are created from their first frame and addressed by start ([#9848](https://github.com/moq-dev/moq/pull/9848), [#8915](https://github.com/moq-dev/moq/pull/8915), [#8638](https://github.com/moq-dev/moq/pull/8638), [#9228](https://github.com/moq-dev/moq/pull/9228))

A raw group is keyed by its first frame's timestamp instead of a sequence number:

| 0.6 | 0.22 |
| --- | --- |
| `moq_publish_track_group(track)` | `moq_publish_track_group(track, payload, size, &timestamp)` |
| `moq_publish_track_group_at(track, sequence)` | `moq_publish_track_create_group(track, payload, size, &timestamp)` |
| `moq_publish_track_finish_at(track, final_sequence)` | `moq_publish_track_finish_at(track, final_start)` |
| `moq_group_request_sequence(request, &sequence)` | `moq_group_request_start(request, &start)` |
| `moq_publish_media_seek`, `moq_publish_container_seek` | removed |

`payload` is the group's first frame, and the group starts at `timestamp`; write its later frames with `moq_publish_group_frame`. On a scale-less track (a zero `moq_track_info.timescale`, the default), pass the group key in `value` with `has_scale` false. `moq_publish_track_create_group` may create groups out of order; settle gaps with `moq_publish_group_finish_at` or `moq_publish_track_skip`. A start, a `final_start`, and `moq_group_request_start` are in the track's timescale. A group request may name a reader's time start where no group starts: `moq_group_request_free` on it says so, and the reader starts at the group held below it. Group numbers cannot be pinned any more, so drop `moq_publish_media_seek` / `moq_publish_container_seek` calls; groups at the same timestamps are the same groups.

#### Raw track reads deliver gaps ([#9847](https://github.com/moq-dev/moq/pull/9847))

`moq_consume_track_frame(frame, &moq_frame)` and `moq_consume_track_frame_free` are `moq_consume_track_read(read, &moq_raw_read)` and `moq_consume_track_read_free`. Branch on `kind`: `MOQ_RAW_READ_FRAME` carries the old `moq_frame` in `frame`; `MOQ_RAW_READ_GAP` reports groups `[gap.start, gap.end)` lost, with `gap.code`, `gap.reason`, and (when `gap.has_protocol`) `gap.protocol` saying why, after which the track reads on. A raw reader now reads past a group that failed for any reason, a publisher's group abort included, where it used to end the track, and reports groups it skipped as gaps instead of passing them silently. A terminal callback (`<= 0`) still ends the track.

#### Timestamps are exact ([#6946](https://github.com/moq-dev/moq/pull/6946))

Every microsecond timestamp is a `moq_timestamp { value, scale, has_scale }`, `value` units at `scale` units per second, so a 90 kHz tick survives a read and republish. A microsecond time `t` is `(moq_timestamp){ .value = t, .scale = 1000000, .has_scale = true }`; `has_scale` is false only on a scale-less track, where `value` is the group key.

- `moq_publish_media_frame` takes a `moq_timestamp` by value instead of `uint64_t timestamp_us`.
- `moq_publish_track_frame` and `moq_publish_group_frame` take `const moq_timestamp *timestamp`; NULL fails with `MOQ_ERROR_INVALID_POINTER`.
- `moq_audio_frame.timestamp_us`, `moq_video_encoder_frame.timestamp_us`, and `moq_video_frame.timestamp_us` are `moq_timestamp timestamp`.
- `moq_frame.timestamp_us` and `moq_datagram.timestamp_us` are `const moq_timestamp *timestamp`, never NULL, valid as long as the payload.

Recompile against the new `moq.h`.

#### `moq_publish_media_flush` is removed ([#6595](https://github.com/moq-dev/moq/pull/6595))

Catalog jitter and delay are measured from frame timestamps. Delete `moq_publish_media_flush` calls.

#### Catalog consumers take a playout delay ([#8996](https://github.com/moq-dev/moq/pull/8996), [#5806](https://github.com/moq-dev/moq/pull/5806))

`moq_consume_catalog(broadcast, on_catalog, user_data)` is `moq_consume_catalog(broadcast, delay_us, on_catalog, user_data)`. The symbol is unchanged, so an object built against the old header still links and passes its arguments in the wrong slots: recompile every caller. Pass `0` to keep receiving only the newest catalog on arrival; a player that holds each update until its media reaches the update's time passes its playout delay, and reads that time with the new `moq_consume_catalog_timestamp`.
A catalog subscription whose track is lost now ends with `MOQ_ERROR_MOQ` (or `MOQ_ERROR_EXPIRED` / `MOQ_ERROR_UNSUPPORTED`) instead of `MOQ_ERROR_MUX`, a malformed catalog with `MOQ_ERROR_HANG`, and one that needs a newer reader with the new `MOQ_ERROR_UNSUPPORTED_CATALOG`.

#### `moq_video_encoder_backend` replaces `moq_video_encoder_kind`, and `gop` is `join_us` ([#9923](https://github.com/moq-dev/moq/pull/9923), [#8121](https://github.com/moq-dev/moq/pull/8121))

`moq_video_encoder_kind` / `MOQ_VIDEO_ENCODER_KIND_*` are `moq_video_encoder_backend` / `MOQ_VIDEO_ENCODER_BACKEND_*` (same values), and `moq_video_encoder_output.kind` is `backend`. The old names stay as deprecated aliases of the new ones, so code using them compiles with a deprecation warning: move to the new names. The `kind` field shares `backend`'s storage in C11 and later and in C++; pre-C11 C sees only `backend`. `moq_video_encoder_output.gop` (a frame count) is `uint64_t join_us`, the time between keyframes in microseconds; `gop = 60` at 30 fps is `.join_us = 2000000`, and 0 still uses 2 seconds. The field widens, so recompile.

#### The Annex B video formats are `H264` and `H265` ([#9129](https://github.com/moq-dev/moq/pull/9129))

`MOQ_VIDEO_FORMAT_AVC3` is `MOQ_VIDEO_FORMAT_H264` and `MOQ_VIDEO_FORMAT_HEV1` is `MOQ_VIDEO_FORMAT_H265`, with the same values. Rename them.

#### The QUIC keep-alive is the PING interval ([#9876](https://github.com/moq-dev/moq/pull/9876), [#7347](https://github.com/moq-dev/moq/pull/7347), [#7449](https://github.com/moq-dev/moq/pull/7449))

`moq_client_config.quic_keep_alive_us` / `has_quic_keep_alive` are `quic_ping_interval_us` / `has_quic_ping_interval`; `moq_server_config` gains the same pair. Zero or absent now derives the interval from the idle timeout both ends negotiate, so `moq_client_defaults()` leaves it absent instead of reporting 3 s, and a connection with idle expiry off still pings.

#### Client defaults leave the idle timeout unset ([#10367](https://github.com/moq-dev/moq/pull/10367))

`moq_client_defaults()` now clears `has_quic_idle_timeout` and returns `quic_idle_timeout_us = 0`. Display `quic_us` and `qmux_us` from `moq_idle_timeout_defaults()` and set `has_quic_idle_timeout` only for a user override. C++ callers using `moq::client_defaults()` get an empty `quic.idle_timeout` and can display the `quic` and `qmux` fields from `moq::idle_timeout_defaults()`. QMux covers WebSocket, TCP, TLS, and Unix sockets.

#### Congestion control is chosen by algorithm name ([#8944](https://github.com/moq-dev/moq/pull/8944))

`quic_congestion_control` takes `bbr`, `cubic`, or `unlimited` instead of `delay` and `loss`, which now fail the dial. Use `bbr` for `delay` and `cubic` for `loss`. NULL is BBR v3.

#### A failed first dial ends the session, and reconnecting never gives up by default ([#8478](https://github.com/moq-dev/moq/pull/8478), [#9038](https://github.com/moq-dev/moq/pull/9038), [#8265](https://github.com/moq-dev/moq/pull/8265), [#8954](https://github.com/moq-dev/moq/pull/8954))

Until the peer has accepted the session's credential (or, on moq-lite 03/04, which never answer it, the session stayed up 1 s), a failed dial or a closed session ends `moq_session_connect`'s session with that error as the terminal state's failure, instead of retrying. Only a session that got that far reconnects.
With `has_backoff_timeout` false, reconnecting now never gives up, where 0.6 gave up after 10 s; set `backoff_timeout_us = 10000000` with `has_backoff_timeout` to keep that. A zero `backoff_initial_us` or `backoff_max_us` now retries at once instead of failing the dial, a zero `backoff_timeout_us` gives up at the first failure, and the new `backoff_max_unlimited` lifts the 5 s cap.

#### moq-transport drafts 14 to 17, 19, and 21 are gone ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

A `moq_client_config.versions` entry naming `moq-transport-14` through `-17`, `-19`, or `-21` no longer connects. Pin one `moq_versions()` lists, or leave `versions` empty to offer all.

#### `moq_qlog_supported` is removed ([#8853](https://github.com/moq-dev/moq/pull/8853))

Every build captures qlog. Drop the check and always offer `quic_qlog`.

#### `MOQ_PROTOCOL_KIND_KEY_VALUE_FORMATTING` is removed ([#8955](https://github.com/moq-dev/moq/pull/8955))

That code arrives as `MOQ_PROTOCOL_KIND_UNKNOWN`; compare `moq_protocol_error.code` instead. New kinds (values 25 to 32) and error codes (`MOQ_ERROR_EXPIRED` through `MOQ_ERROR_UNSUPPORTED`, -42 to -46) are added, so handle unknown values where you switch on either.

#### Config and input structs grow ([#6177](https://github.com/moq-dev/moq/pull/6177), [#7068](https://github.com/moq-dev/moq/pull/7068), [#8060](https://github.com/moq-dev/moq/pull/8060), [#9553](https://github.com/moq-dev/moq/pull/9553))

Fields are appended to structs you fill, so recompile against the new `moq.h` and zero-initialize them; a zeroed new field keeps the 0.6 behavior:

- `moq_client_config`: `quic_keylog`, `implementation` (your product tokens, advertised ahead of libmoq's), `tokens` (credentials every dial presents), `once` (dial once, never redial), and `backoff_max_unlimited`.
- `moq_server_config`: `quic_keylog`, `implementation`, `versions`, and the `quic_*` transport knobs `moq_client_config` has.
- `moq_audio_init`: `hint` (`moq_audio_hint`: `bitrate`, `join_us`). `moq_video_hint`: `join_us` / `has_join`.
- `moq_container_init`: `timebase`, a handle from the new `moq_publish_timebase`, or 0 for an independent timestamp offset.
- `moq_audio_config` and `moq_video_config`: `broadcast` and `track` (a rendition in a sibling broadcast), plus `jitter_us` and `warmup_us` (audio) and `preference` (video).

`moq_container_kind` gains `MOQ_CONTAINER_KIND_RAW` and `MOQ_CONTAINER_KIND_CTS`, which a received catalog may carry; handle unknown kinds where you switch on it.

### Disposition

- Covered by `## Unreleased` (the `## 0.6 -> 0.22` entries, as corrected above): #7951, #7942, #7947, #7678, #9800, #4111, #7806, #8292, #8293, #4661, #7044, #5678, #7847, #9965, #7729, #7691, #7614, #7697, #5732, #9265, #9719, #7077, #7311, #7033, #8984, #7046, #8266, #7110, #6648, #6752, #6751, #6781, #8964, #6745, #6923, #6487, #8370, #6432, #6410, #6054, #6142, #7193, #8366, #9720, #6530, #6168, #5677, #7036, #5930, #9054, #5907, #5771, #5562, #9794, #4915, #4152, #6660, #6740, #4094, #6250
- Covered by the Missing notes above: #9848, #8915, #9002, #8638, #9228, #9847, #6946, #6595, #8996, #5806, #9923, #8121, #9129, #9876, #7347, #7449, #8944, #8478, #9038, #8265, #8954, #6754, #8853, #8955, #6177, #7068, #8060, #9553
- No note needed:
  - Intermediate states that never shipped, net change covered by the entries above: #7484 (`has_captures`), #8375 and #9151 (`OFFLINE`/`UNAVAILABLE`/`AVAILABLE` kinds), #6994 (`TAKEOVER`, `predecessor`), #5087, #4384, #4266, #4916 (announce kinds), #7489 and #7151 (string instances, epochs, `moq_announce_route`, `moq_mint_epoch`), #8063 (`moq_route_instance` borrow), #9807 (catalog `identity` fields, added earlier on `main`), #8960 (video `warmup_us`, added earlier on `main`), #8204, #9190, #6465 (`moq_anchor` kinds and `frame`), #6519, #4917 (`max_delay_us`/`max_delay_present`), #4822 (`timestamp_present`), #6449 (`MOQ_CONTAINER_FORMAT_CMAF` removed, then restored; see the FMP4 entry), #6966 (kinds 27 and 29 to 33 added, then removed; see the protocol kind note), #7156 (held disabled renditions, reverted before release), #6473 (`moq_bandwidth_set_target`), #9550 (`*_abort_unwanted`, never released; the `*_free` and `moq_track_request_encode_*` calls are additive), #8372, #8270 (`moq_video_encoder_*`/`moq_audio_encoder_*`, new in 0.22), #9029, #8772, #8741 (sockets, never released), #8910 (superseded by the raw read gaps), #4288 and #8941 (the `moq-c` name never shipped; 0.22 keeps libmoq's package identity)
  - Additive libmoq API: #9686 (`moq_publish_group_finish_at`), #7670 (`moq_publish_track_skip`), #8516 (credentials), #6834 (grants), #7090 (viewers, `MOQ_ERROR_OUT_OF_RANGE`), #7246 (`moq_consume_audio_enabled`), #6612 (`MALFORMED_AUTH_TOKEN` kind)
  - libmoq ABI and behavior unchanged per the PR's Impact, or only internal or Rust-crate changes: #9967, #9979, #9996, #9924, #9931, #9900, #9875, #9797, #9770, #9633, #9529 (libmoq raw reads are in start order), #9490, #9409, #9362, #9316, #9281, #9251, #9196, #9130, #9150, #8951, #8938, #8946, #8977, #8961, #8920, #8852, #8851, #8850, #8618, #8444, #8395, #8220, #8276, #8371, #8298, #8247, #8264, #8269, #8088, #8007, #8017, #7607, #7736, #7864, #7873, #7752, #7652, #7753, #7625, #7597, #7554, #7360, #7027, #7349, #7172, #6445, #6783, #6843, #6750, #6760, #6464, #6496, #6653, #6517, #6529, #6171, #6470, #6398, #6436, #6475, #6091, #6020, #5924, #5926, #5725, #5681, #5687, #5715, #5664, #5560, #5311, #5288, #5350, #5146, #5083, #5252, #4904, #4982, #4437, #4032, #4242, #4156, #3939

## c/moq (moq-c, unpublished -> 0.22)

`moq-c` has no release: no `c-v*` tag exists and `c/moq` is absent from `origin/release`. Its `## Unreleased` entries describe changes between unpublished states of the generated API, so they are dropped for one "First release" note (decided 2026-12-01). Its `## libmoq 0.6 -> 0.22` section is a copy of libmoq's guide for a libmoq user moving over, which the cut replaces with a link.

### Corrections to `## Unreleased`

- Replace the whole `## Unreleased` section (entries "`moq_connection_stats` counts unrouted datagrams", "Socket sessions", "Publishing goes through one `moq_route` handle", "Separate datagram tracks", "Viewer targets are bounded", "Media setup refusals are typed") with:
  > ### First release
  >
  > There is no published moq-c package to migrate from. Start with the current header and examples, and build the package and its native library together. The generated API follows the [moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md); a libmoq 0.6 user first applies the section below.
  - "Socket sessions" in particular describes API [#7883](https://github.com/moq-dev/moq/pull/7883) added and [#9029](https://github.com/moq-dev/moq/pull/9029) removed before any release.
  - "`moq_connection_stats` counts unrouted datagrams" describes libmoq's `moq_connection_stats`, already in the libmoq section.
- `## libmoq 0.6 -> 0.22`: replace its body with one line linking [libmoq's `## 0.6 -> 0.22`](../../rs/libmoq/MIGRATE.md#06---022) (decided 2026-12-01), so one copy of libmoq's guide stays right. The copy had drifted, and its generated-API sentences describe the unpublished generated package.

### Disposition

- No note needed: #9979, #9996, #9720, #9265, #8941, #8638, #8478, #8366, #8370, #8292, #8266, #7951, #7883, #7806, #7678, #7847, #7729, #7090, #7753, #7691, #7697, #7489, #7484, #6946, #7077, #7193, #7044, #6648, #6751, #6052 (each changed only the unpublished generated API or the hand-written API that ships as libmoq; libmoq's parts are dispositioned under rs/libmoq and mirrored into the libmoq section here)

## cpp/moq (moq-cpp, unpublished -> 0.22)

No `cpp-v*` tag exists and `cpp/moq` is absent from `origin/release`; its guide already ends with "First release".

### Corrections to `## Unreleased`

- Drop every entry above "First release": "Socket sessions" (added by [#7883](https://github.com/moq-dev/moq/pull/7883), removed by [#9029](https://github.com/moq-dev/moq/pull/9029) before any release), "`Following::available()` reports the path going offline", "Publishing goes through one `moq::Route` handle", "Separate datagram tracks", "Authored tracks default to a zero max age", "Viewer targets are bounded", "`moq::VideoInit::lower` takes either producer kind", "Media setup refusals are typed", "JSON writes take a broadcast-clock timestamp", "Subscriptions take a `moq::Delay`", "Announcement captures are required", "Decoder outputs take a `moq::Delay`", and "Paths with an empty segment are refused". Each migrates between unpublished states, and several are already stale (`route_prefix`, `instance_id()`, `append`/`insert` on datagrams, optional captures). Keep "First release" as the section's only entry.

### Disposition

- No note needed: #9965, #9979, #9996, #9920, #9848, #9720, #9359, #9265, #9054, #8941, #9002, #8915, #8948, #8907, #8853, #8638, #8366, #8292, #7883, #7806, #7678, #7847, #7729, #7090, #7699, #7691, #7697, #7489, #7484, #6946, #7311, #7077, #7193, #7044, #6648, #6052, #6745, #6744, #6720, #6660, #6624, #6476, #6487, #6432, #6410, #6473, #6168, #6142, #6250, #6244, #6091, #5678, #5677, #5930, #5926, #5907, #5919, #5771, #5727, #5834, #5694, #5562, #5559, #5560, #5356, #5146, #5261, #4519 (moq-cpp was never published; its first release needs no migration)

## cpp/obs (obs-moq 0.6.27 -> 0.22)

### Corrections to `## Unreleased`

- "Broadcast names with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))": its second paragraph ("Connection state and first-dial failures now arrive through one lifecycle watcher...") came from [#6487](https://github.com/moq-dev/moq/pull/6487), an internal refactor with nothing for a user to do. Replace the entry with:
  > A broadcast name with a leading, trailing, or doubled `/` fails to publish or play instead of being collapsed. Use the canonical name, such as `room/cam`.
- "Key logging is opt-in (#5907)": the output's **TLS key log** toggle sits inside the checkable **Advanced** group (`quic_keylog`), which is ignored while **Advanced** is off, and the failure is at go-live. Replace the body with:
  > `SSLKEYLOGFILE` alone no longer writes TLS session secrets.
  > To capture them, also check **Advanced** and turn on its **TLS key log**, in the MoQ service settings or the dock's advanced dialog, or turn on **TLS key log** in the MoQ Source's properties. Without `SSLKEYLOGFILE` set, going live fails or the source does not connect.

### Missing notes

#### Congestion control choices are BBR and CUBIC ([#8850](https://github.com/moq-dev/moq/pull/8850), [#8944](https://github.com/moq-dev/moq/pull/8944))

The advanced **Congestion control** setting (`quic_congestion_control`) stores `bbr` or `cubic` instead of `delay` or `loss`. A service or scene collection saved with `delay` or `loss` refuses to go live with "congestion control 'delay' is not supported: pick BBR or CUBIC for Congestion control in the output's Advanced settings". Pick **BBR** (the old Delay-based), **CUBIC** (the old Loss-based), or **Automatic**, which is BBR.

#### The keep-alive interval is the PING interval, and 0 is automatic ([#7449](https://github.com/moq-dev/moq/pull/7449), [#9876](https://github.com/moq-dev/moq/pull/9876))

The advanced **Keep-alive interval (ms)** is **PING interval (ms)**, still stored as `quic_keep_alive_ms`, so a saved value carries over. The new default is 0, which derives the interval from the effective idle timeout. QUIC also derives the cadence when the configured interval is at least as long as the effective idle timeout. Over the WebSocket fallback, select **Custom** for **Idle timeout** and set both **Custom idle timeout (ms)** and **PING interval (ms)** to 0. The connection then sends no pings if the relay also has no idle timeout and leaves `quic.ping_interval` unset.

#### The idle timeout is per transport unless set to Custom ([#10367](https://github.com/moq-dev/moq/pull/10367))

The advanced **Idle timeout** is a menu: **Per transport**, the default, keeps 10 s over QUIC and 30 s over the WebSocket fallback, and **Custom** applies **Custom idle timeout (ms)** (stored as `quic_idle_timeout_ms`) to both. A value of 0 disables the local idle timeout. The relay can still enforce its own limit. A saved `quic_idle_timeout_ms` of 10000, the old default, becomes **Per transport**. Any other saved value, including 0, becomes **Custom** with that value.

#### Going live fails at once when the relay is unreachable ([#8478](https://github.com/moq-dev/moq/pull/8478))

When the first connection reaches no server, Start Streaming fails right away with a connect failure instead of retrying for up to **Give up after (ms)**, which now applies only to reconnecting after a drop. Start again once the relay is reachable.

#### Reconnecting after a drop never gives up by default ([#8265](https://github.com/moq-dev/moq/pull/8265))

**Give up after (ms)** defaults to 0, retrying forever, instead of 10000, and the output retries forever with **Advanced** off too. A dropped stream stays live in OBS, reconnecting, until you stop it. To fail the stream after 10 s as before, check **Advanced** and set **Give up after (ms)** to 10000.

#### The MoQ service tunes the stream encoder for low latency ([#8775](https://github.com/moq-dev/moq/pull/8775))

Start Streaming with the MoQ service now turns off B-frames and lookahead, picks the encoder's low-latency tune, and caps the keyframe interval at 2 s on x264, NVENC, Quick Sync, AMF, VA-API, and VideoToolbox, keeping a shorter interval you chose. Other encoders are left unchanged. The dock's **Low latency** mode also caps the keyframe interval at 2 s.

#### The MoQ output holds the video bitrate as a hard cap ([#9025](https://github.com/moq-dev/moq/pull/9025))

Going live rewrites each video encoder's rate control so its configured bitrate is a hard peak: x264 on ABR, CRF, or CQP runs capped VBR, NVENC on CQP runs CQVBR (CBR and VBR stay, with `max_bitrate` at the cap), and every other encoder on a non-CBR mode runs CBR. Each replacement is logged as a warning. Rate options in `x264opts`, NVENC `opts`, or VA-API `ffmpeg_opts` stay as written and log a warning, since they can override the cap. An encoder already running uncapped for a recording makes the stream refuse to start: stop the recording first, or give the recording its own encoder. An encoder whose settings name no bitrate is left alone.

#### moq-transport drafts 14 to 17, 19, and 21 are gone ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

A **Protocol version** pinned in the Advanced settings to `moq-transport-14` through `moq-transport-17`, `moq-transport-19`, or `moq-transport-21` no longer connects. Pick a listed version, or **Automatic (offer all)**.

### Disposition

- Covered by `## Unreleased`: #6648, #6762, #5907, #5845
- Covered by the Missing notes above: #8944, #8850, #7449, #9876, #8478
- No note needed: #9996 (build script only), #9970 (the plugin keeps every setting's meaning: 0 still spells no connect or idle limit), #9807 (catalog `identity` was never released; source port only), #9720 (`Instance` was never released; internal rename), #9359 (internal C++ port), #9129 (internal import format name), #8954 (the plugin's **Give up after** 0 still retries forever and **Reconnect delay cap** cannot be 0; the default change has its own note), #8907 (internal catalog consumer port), #8853 (qlog directory is now always offered; additive), #8638 (internal), #8366 (internal), #8370 (internal), #8292 (internal), #8270 (`moq_opus` is internal and libopus always readies one packet), #7806 (internal), #7942 (a MoQ Source now drops a rendition its publisher disables instead of holding it; publishers no longer disable for push-to-talk), #7678 (internal), #7699 (internal), #7029 (automatic: with several video encoders a higher rung stops while the grant cannot fund it; nothing to configure), #7489 (internal), #6946 (internal; exact timestamps), #7311 (internal), #7193 (internal), #7044 (internal), #6923 (internal), #6751 (internal), #6834 (internal; the new `bearer_token` service key is additive), #6781 (the same automatic rung adaptation), #6745 (internal), #6720 (settings keys and UI unchanged), #6669 (help text only), #6517 (internal), #6595 (catalog jitter and delay are measured from timestamps; nothing for an OBS user to change), #6436 (internal), #6487 (internal; its stray Unreleased paragraph is dropped above), #6410 (internal), #6473 (internal), #5834 (internal), #5356 (internal), #5146 (internal), #4519 (internal), #4288 (internal; the libmoq rename was never published)

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- libmoq keeps the 0.6.27 names [#9923](https://github.com/moq-dev/moq/pull/9923) removed, as deprecated aliases (`moq_video_encoder_kind`, `MOQ_VIDEO_ENCODER_KIND_*`, `moq_video_encoder_output.kind`), landing in [#10084](https://github.com/moq-dev/moq/pull/10084). Rejected: accepting the break.
- Decided 2026-12-01 (maintainer, /quest-run): drop the `moq_datagram.sequence` alias [#9965](https://github.com/moq-dev/moq/pull/9965) removed, so a 0.6 caller gets a compile error and the note above points it at `timestamp`. Rejected: keeping it deprecated, which compiles and silently miscounts loss. See [#10084](https://github.com/moq-dev/moq/pull/10084).
- c/moq and cpp/moq each get one "First release" note, and moq-c links to libmoq's guide instead of copying it. Rejected: keeping per-change entries.

## Notes for the cut

- The brief lists #9920, #9923, #9924, and #9970 as open; all four are merged on HEAD (e4e0c660ad, 86597301ed, 91599df5d7, 1d3f6b954e), so they are dispositioned here. #9970 skipped libmoq as BREAKING.md says.
- The libmoq corrections rewrite most of `## 0.6 -> 0.22`; the cut should compile-check its C snippets (`moq_announce_config` and the timestamp literal) against the candidate `moq.h`.
- The plan's libmoq drift items are resolved by the route entry rewrite: `moq_origin_requests` (never in 0.6) is `moq_origin_claim`, `moq_origin_requests_cancel` is `moq_claim_free`, and `moq_route_instance` is `moq_route_identity`; the rewritten entry states them from 0.6.27's `moq_origin_dynamic*` names instead.
- The "Separate datagram tracks" replacement keeps the earlier text's claim that `moq_consume_datagrams` returns a negative code at once for a broadcast with neither the track nor a request handler; HEAD's `datagram_track` fails synchronously on `broadcast.datagrams(&name)?`, but its docs no longer say so. Verify at the cut or drop that sentence.
- cpp/obs notes for #8265, #8775, #9025, #6753, and #6754 come from the manual `origin/release` vs HEAD pass; none of those PRs lists `cpp/obs` in the input (#8775 and #9025 are not `!`). Hand-edited scene JSON only, no note: an advanced integer outside its field's range, or a tri-state value other than `on`/`off`, now refuses to go live instead of being clamped or read as off.
- The `rs/moq-ffi`, `rs/moq-tokio`, and `rs/moq-relay` guides need the same moq-transport draft removal and congestion-control renames; their groups own them.
