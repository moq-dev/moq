---
title: C
description: Generated moq-c and legacy libmoq plain-C bindings over the Rust core
---

# C

[![GitHub release](https://img.shields.io/github/v/release/moq-dev/moq?filter=c-v*\&label=moq-c)](https://github.com/moq-dev/moq/releases?q=c-v)
[![GitHub release](https://img.shields.io/github/v/release/moq-dev/moq?filter=libmoq-v*\&label=libmoq)](https://github.com/moq-dev/moq/releases?q=libmoq)

Two plain-C packages wrap the Rust core (C++ projects should use [`moq-cpp`](/lib/cpp/) instead):

- **`moq-c` ([`c/moq`](https://github.com/moq-dev/moq/tree/main/c/moq))**: the active C API generated from `moq-ffi` via `uniffi-bindgen-cpp` (`find_package(moq-c)`, target `moq::c`, `moq-c.pc`, `<moq/moq.h>`). Tracks the full `moq-ffi` surface; see [`c/moq/README.md`](https://github.com/moq-dev/moq/blob/main/c/moq/README.md) and [`c/moq/MIGRATE.md`](https://github.com/moq-dev/moq/blob/main/c/moq/MIGRATE.md). Do not link both `moq-c` and `moq-cpp` into the same binary.
- **`libmoq` ([`rs/libmoq`](https://github.com/moq-dev/moq/tree/main/rs/libmoq))**: the older hand-written plain-C ABI (`moq.h` + static `libmoq.a` + `moq.pc`), maintenance-only on 0.22. The guide below documents `libmoq`.

## TLS and WebSocket fallback (`moq-c`)

The generated client trusts system roots and enables WebSocket fallback by default.
Set `config.tls.trust.tag` to choose custom roots or certificate fingerprints.
Only the enabled WebSocket variant takes a delay. A server requires either
paired PEM files or hostnames for a self-signed certificate. See the
[generated C migration guide](https://github.com/moq-dev/moq/blob/main/c/moq/MIGRATE.md)
for the tag names and the [C probe](https://github.com/moq-dev/moq/blob/main/c/moq/test/probe.c)
for a complete client and server.

## Install (`libmoq`)

Download `moq-<version>-<target>.tar.gz` from [`libmoq-v*` releases](https://github.com/moq-dev/moq/releases?q=libmoq) (Linux x86_64/aarch64, macOS arm64, Windows x64). Always pair `moq.h` with the matching `libmoq.a`.

```bash
export PKG_CONFIG_PATH="moq-$ver-$target/lib/pkgconfig"
cc app.c $(pkg-config --cflags --libs --static moq) -o app
```

With CMake, point `CMAKE_PREFIX_PATH` at the archive, then `find_package(moq)` and link `moq::moq`. Do not link both `libmoq` and `moq-cpp`.

## Connect

```c
moq_client_config config;
memset(&config, 0, sizeof(config));   // zeroed means "the defaults", every field

moq_string fp = { hex_sha256, strlen(hex_sha256) };
config.tls_fingerprints = &fp;        // trust one self-signed relay
config.tls_fingerprints_len = 1;

int session = moq_session_connect(url, url_len, &config, origin, 0, on_state, user_data);
if (session < 0)
    return fail(moq_error());
```

## Publish

```c
const char *path = "my-stream.hang";
moq_route_options options;
memset(&options, 0, sizeof(options)); // zeroed means visible, cost 0, a fresh identity
options.hidden = true;                // fill the catalog before anyone finds it
int route = moq_origin_route(origin, path, strlen(path), &options);
if (route < 0)
    return fail(moq_error());
int broadcast = moq_route_broadcast((uint32_t)route);
// Fill tracks on broadcast here, then make the route visible.
if (moq_route_announce((uint32_t)route) < 0)
    return fail(moq_error());
```

## C specifics

See [What every binding can do](/lib/#what-every-binding-can-do), [Layers](/lib/layers), and the doc comments in `moq.h` for the full API.

- **Handles & callbacks**. Each `libmoq` object has an integer handle. A `moq_state_callback` receives a `moq_connection_state` snapshot on lifecycle changes. Keep `user_data` alive until the final callback with phase `MOQ_CONNECTION_PHASE_CLOSED`, even after calling `moq_session_close`. Its `data.closed.failure` is zero on clean close or a negative error code. Other callbacks have their own terminal signals, such as `MOQ_FOLLOW_EVENT_END` for `moq_origin_follow` and a NULL read for `moq_consume_meta`. Functions are thread-safe and callbacks run on the runtime thread.
- **Zeroed structs = defaults**: always `memset` config structs to zero (`moq_client_config`, `moq_route_options`, `moq_subscription`). Fields with non-zero defaults use `has_*` flags.
- **Catalog hints**: set `moq_video_init.hint` and `moq_audio_init.hint` to what your encoder knows. The catalog advertises a `bitrate` only when hinted, and an unhinted `join_us` (the GOP) is measured before HLS export can start.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `max_age_unlimited` in `moq_track_info` on the publisher and one `moq_range` with `start_present` set and a zeroed `start` in `moq_subscription.ranges` on the subscriber, a range starting at time 0 on any track. Reads always come in publish order. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Errors**: check negative `MOQ_ERROR_*` codes, `moq_error_protocol()`, and `moq_error_retry()` (`MOQ_RETRY_SAME`, `MOQ_RETRY_REROUTE`, `MOQ_RETRY_NEVER`); use `moq_error()` only for logging. Announcing more than a relay's [session limits](/bin/relay/config#session-and-peer) allow closes the session with `MOQ_PROTOCOL_KIND_TOO_MANY_REQUESTS`.
- **Stats**: `moq_session_stats()` fills `moq_connection_stats` with `rtt_us`, `estimated_send_rate_bps`, `bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`, and `datagrams_unrouted` (each paired with a `<field>_valid` boolean flag), and `moq_session_snapshot()` includes `version`. Use `moq_session_recv_bandwidth()` or `moq_session_viewers()` for receive-rate estimates.
- **Free read handles promptly**: call `moq_consume_read_free`, `moq_consume_track_read_free`, `moq_decode_audio_read_free`, and `moq_decode_video_read_free` promptly so decoder buffers do not stall.

## Reference

- Generated `moq-c` package & migration guide: [`c/moq`](https://github.com/moq-dev/moq/tree/main/c/moq)
- Legacy `libmoq` header & source: [`rs/libmoq`](https://github.com/moq-dev/moq/tree/main/rs/libmoq)
