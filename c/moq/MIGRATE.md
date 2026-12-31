# Migrating moq-c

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

### Finishing and cutting media takes an end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`moq_media_track_producer_cut`, `moq_media_track_producer_finish` and `moq_video_producer_finish` take a `const moq_timestamp *end` after the producer: the exclusive end of the media, or `NULL` as before. A finish's end has to be later than every frame's timestamp, or at least that frame's end when it has a duration, as Opus does. A cut's end only has to reach every frame's timestamp in the group: one right at the greatest closes the group without saying where the track ends. When a finish omits it, the end is known only from the last frame's duration, as with Opus, or a last `moq_media_track_producer_cut` with an end past that frame. Otherwise the track stays until broadcast close, as video does: no end is guessed from its framerate. Byte-stream producers take none, as their input carries no timestamps.

### Track consumers split by read order

Regenerate the headers and libraries. `moq_track_consumer` now exposes arrival-order `recv_group` only. Use `moq_broadcast_consumer_subscribe_track_ordered` or `moq_track_producer_consume_ordered` to obtain `moq_ordered_track_consumer` for `next_group` and `read_frame`.

The generated C records now use tagged TLS and WebSocket variants. Set `moq_client_config.tls.trust.tag` to a `MOQ_CLIENT_TRUST_*` value, pair identities in `moq_tls_key_pair`, choose `MOQ_SERVER_TLS_FILES` or `MOQ_SERVER_TLS_GENERATE`, and choose `MOQ_WEB_SOCKET_CONFIG_ENABLED` or `MOQ_WEB_SOCKET_CONFIG_DISABLED`. Empty selections fail during configuration.

### Server binds in its async constructor

`moq_server_new` followed by `moq_server_listen` is now one asynchronous
`moq_server_listen(&config, callback, user_data)` constructor. Its callback receives the bound
`moq_server *`. Read `moq_server_local_addr` synchronously and call
`moq_server_cert_fingerprints` without handling an error.

### Video encoder settings

Rebuild against matching headers and libraries. Start with
`moq_video_encoder_input_default()` and `moq_video_encoder_output_default()`
or zero-initialize both records. This leaves `input.color` null for automatic
color selection and `output.preset.has_value` false for low latency.
Free the results of the encoder and producer `_name` and `_applied` calls
with `moq_string_free` and `moq_video_applied_free`, respectively. Both
producer calls can succeed with a null result while no encoder is open.

## 0.22

### First release

There is no published moq-c package to migrate from. Start with the current header and examples, and build the package and its native library together. The generated API follows the [moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md); a libmoq 0.6 user first applies the section below.

## libmoq 0.6 -> 0.22

The hand-written API ships as libmoq 0.22: a libmoq 0.6 user applies [libmoq's `0.6 -> 0.22` guide](../../rs/libmoq/MIGRATE.md#06---022) before moving to the generated API.

## libmoq 0.5 -> 0.6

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
