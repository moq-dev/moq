# Migrating moq-cli

How to update your invocation and config for each breaking change, newest first.

## 0.22 -> 0.23

### `moq auth generate --root` requires a role

Passing `--root` without one of `--publish`, `--subscribe`, `--push`, or
`--listen` now fails. Omit `--root` for an unscoped signing key, or add the
role prefix that the key should be allowed to mint.

### Auth and WebSocket settings fail closed

Certificate-rule revocations must replace the whole rule table with
`revoked = true`; a mixed table is rejected and the previous valid policy stays
active. `--auth-root` and `--cluster-api-root` require HTTPS endpoints, and
`--connect-websocket-enabled=false` cannot be combined with a delay. See the
[moq-auth](../moq-auth/MIGRATE.md), [moq-relay](../moq-relay/MIGRATE.md), and
[moq-tokio](../moq-tokio/MIGRATE.md) migration guides for details.

### `moq play --decoder openh264` is `--decoder kodecs-h264` ([#14783](https://github.com/moq-dev/moq/pull/14783))

`openh264` no longer names a decoder. `--decoder software` and `--decoder auto` need no
change, though [some streams decode differently](../moq-video/MIGRATE.md#022---023). A build
with the `openh264` feature still encodes with it.

### `--metrics` uses one versioned NDJSON envelope ([#13881](https://github.com/moq-dev/moq/issues/13881))

Readers of `moq play`, `moq import`, and `moq export` metrics must read the shared envelope on
every line. It has a nested `schema` object with `version`, `command`, and `session` fields, plus a
camelCase `type` and command-specific payload. `sample`, `start`, and `summary` are the currently
emitted record types. The final `summary` line carries the session's `finishedMs` and `status` so a
reader can distinguish a clean end (`ok`) from an error or signal shutdown (`error` or `aborted`).

The old unwrapped audio samples and the file-playback `manifest` record are replaced by this
envelope. Field names such as `output_latency`, `peer_implementation`, and `sample_rate` are now
`outputLatency`, `peerImplementation`, and `sampleRate`. `frame` records carry decoded picture
sizes, `start` records carry the first paced media timestamp, and the summary's nested `schema.media`
block carries the finished media manifest. `schema.transport` carries connection metadata when
available. All timestamps and durations are milliseconds as floating-point values.
`moq import --metrics` records the `start` payload before the first paced frame, and every
metrics-enabled stage flushes a final summary when it ends or is interrupted. Update consumers to
ignore unknown record types and to unwrap only `sample` payloads when they need audio-quality
samples.
A `--metrics` path that is also a media file the command reads or writes, or another stage's metrics
file, is refused before anything opens.

### `--listen-lb-*` and `--listen-preferred-*` are removed ([#14741](https://github.com/moq-dev/moq/pull/14741))

`--listen-lb-id`, `--listen-lb-nonce`, `--listen-lb-forward-bind`, `--listen-lb-forward-key`, `--listen-lb-forward-peers`, `--listen-preferred-v4`, and `--listen-preferred-v6` are unknown flags, and their `MOQ_LISTEN_LB_*` and `MOQ_LISTEN_PREFERRED_*` variables stop startup.
They serve a fleet sharing one address: run `moq-relay`, which keeps them, and point `moq --connect` at it.

### Every boolean flag is `--flag[=BOOL]` ([#14741](https://github.com/moq-dev/moq/pull/14741))

`--flag` and `--flag=true` turn it on, and `--flag=false` turns it off, for every boolean flag.
Switches such as `fetch --json` now read an attached value; any value but `true` or `false` is refused.
A separate word is never read as the value: write `--flag=false`, not `--flag false`.
`MOQ_CLUSTER_LAN` and `MOQ_CLUSTER_STANDBY` also take only `true` or `false` now: any other value, such as `1`, `0`, `yes`, or empty, stops startup.

### `moq auth` writes bare prefixes

Upgrade readers to at least 0.22 before deploying 0.23 writers. `generate`, `sign`,
`verify`, and `serve` now write `alice` and `""` where 0.22 wrote `alice/**` and `**`.
Both releases read either spelling as the same subtree. The flags are unchanged.
See the [moq-auth migration guide](../moq-auth/MIGRATE.md) for existing tokens and keys.

## 0.22.8 -> 0.22.9

### `moq export fmp4`, `mp4`, `h264`, and `h265` read from the start ([#13631](https://github.com/moq-dev/moq/pull/13631))

Without `--max-delay`, they now write a whole recording, or a live broadcast from the oldest group still held, instead of joining live and skipping what fell 500 ms behind.
For a live view, such as piping into a player, pass the old default:

```bash
moq export fmp4 --max-delay 500ms ...
```

### `moq export mkv` and `flv` read from the start ([#13972](https://github.com/moq-dev/moq/pull/13972))

Without `--delay`, they now write a whole recording, or a live broadcast from the oldest group still held, as fast as it arrives, instead of joining live and pacing the output.
The previous default was sized from the catalog: `500ms` past the largest `delay + jitter` the source declares. For paced live output, pass a delay:

```bash
moq export mkv --delay 500ms ...
```

`--delay` is fixed, so it must exceed the source's declared `delay + jitter`. For a source sent in bursts, such as HLS segments, pass the segment duration plus `500ms`: a shorter delay fails once every frame of a track misses it.

## 0.22.7 -> 0.22.8

### Default builds fall back to software H.264 decoding ([#12637](https://github.com/moq-dev/moq/pull/12637))

`play` and `transcode` now decode H.264 through the pure-Rust `kodecs-h264` when no hardware decoder opens, instead of failing.
Software H.264 encoding remains opt-in: add the `openh264` feature (such as `cargo install moq-cli --features transcode,openh264`) or `kodecs-h264-encode` for a GPU-less host.

## 0.14 -> 0.22

### Renamed subcommands ([#9129](https://github.com/moq-dev/moq/pull/9129), [#8122](https://github.com/moq-dev/moq/pull/8122), [#8949](https://github.com/moq-dev/moq/pull/8949))

| Before | After |
| --- | --- |
| `moq import avc3` | `moq import h264` |
| `moq import rtc`, `moq export rtc` | `moq import webrtc`, `moq export webrtc` |

`rtc` stops the run naming `webrtc`. The gateway endpoints (`rtmp`, `srt`, `webrtc`) keep their `--listen` and `--connect` flags.

### Shared transport flags renamed or removed ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6529](https://github.com/moq-dev/moq/pull/6529), [#8023](https://github.com/moq-dev/moq/pull/8023), [#8924](https://github.com/moq-dev/moq/pull/8924), [#8944](https://github.com/moq-dev/moq/pull/8944), [#9876](https://github.com/moq-dev/moq/pull/9876), [#9931](https://github.com/moq-dev/moq/pull/9931))

Each released spelling below still parses but stops startup naming its replacement, unless marked removed.

| Before | After |
| --- | --- |
| `--listen-quic-lb-id`, `--listen-quic-lb-nonce` | `--listen-lb-id`, `--listen-lb-nonce` |
| `--cluster-connect-api`, `--cluster-connect-api-tls-root` | `--cluster-api-url`, `--cluster-api-root` |
| `--backoff-*` | `--connect-backoff-*` |
| `--goaway-*` | `--connect-goaway-*` |
| `--quic-keep-alive` | `--quic-ping-interval` (zero refused; unset derives it from the idle timeout) |
| `--connect-once` | removed; dials always reconnect |
| `--cluster-id` | removed; the node ID is random on every start |
| `--quic-congestion-control loss`, `delay` | `cubic`, `bbr` (`unlimited` is new) |
| `--listen-timeout 0s`, `--connect-timeout 0s`, `--quic-idle-timeout 0s` | `none` (zero is refused) |

The matching `MOQ_*` variables follow the flags. Release's `--quic-keep-alive 0s` disabled keep-alives, which nothing replaces.

### Protocol versions: moq-lite-07 is final, and drafts 14 to 17, 19, and 21 are gone ([#10595](https://github.com/moq-dev/moq/pull/10595), [#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

`moq` offers and prefers `moq-lite-07` by default, falling back to older moq-lite versions.
A `--listen-version` or `--connect-version` naming `moq-lite-07-wip`, or moq-transport draft 14 to 17, 19, or 21, stops startup: write `moq-lite-07` for the former, and a draft both sides offer for the latter.
A `moq-lite-07-wip` peer and a `moq-lite-07` peer refuse each other, so upgrade both ends of an opted-in link together.

### Unknown `MOQ_*` environment variables stop startup ([#6633](https://github.com/moq-dev/moq/pull/6633))

A `MOQ_*` variable `moq` does not read, such as a misspelling, a removed name, or one meant for another binary, now stops startup with the variable named instead of being ignored.
Remove or rename what the error lists.

### Settings no listener reads stop startup (#5006)

`moq` without a listener refuses `--listen-*` and `--auth-*` flags.
A stream-only listener (TCP or Unix, no `--listen`) refuses the QUIC-only flags, a client CA, and a `--listen-tls-*` certificate unless `--listen-tcp-tls` serves it.
`--listen-lb-nonce` needs `--listen-lb-id`.
Each used to be ignored: drop it, or add the listener it configures.

### `moq --listen` with an invalid auth config stops at startup (#4912)

It used to start and refuse every session.

### `--listen-timeout` bounds admission (#5765)

`moq --listen` now finishes auth admission within the `--listen-timeout` handshake deadline (default `10s`, counted from the first packet) instead of a separate fixed ten seconds, so a short timeout now refuses a slow auth server sooner and `--listen-timeout none` waits on it forever.
If your auth server can take longer than the handshake timeout allows, raise `--listen-timeout`.

### A fixed `--connect-bind` refuses a WAN cluster (#5674)

`--connect` and `--cluster-connect` or `--cluster-api-url` used to share one client; now each binds its own, so a fixed `--connect-bind` port with both stops startup.
Use port 0, or drop `--connect`.

### An unreachable relay at startup exits ([#8478](https://github.com/moq-dev/moq/pull/8478))

`moq --connect` exits with the error when its first dial fails, instead of retrying until the relay appears; reconnects after a session was established still retry.
Have your supervisor restart it, or start it after the relay.

### `--cluster-lan-secret` is a file path only (#5910)

`--cluster-lan-secret`, `MOQ_CLUSTER_LAN_SECRET`, and `[cluster.lan] secret` no longer accept 64 hex characters inline.
Write the hex to a file (`openssl rand -hex 32 > cluster.key`) and pass its path.

### Key logging is opt-in (#5907)

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Add `--quic-keylog` (`MOQ_QUIC_KEYLOG`, `[quic] keylog = true`) to capture them; without `SSLKEYLOGFILE` it stops startup.

### The iroh transport is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))

The `iroh` Cargo feature and the `--iroh-*` flags are gone, and a `MOQ_IROH_*` variable stops startup like any other unknown `MOQ_*` variable.
Connect over QUIC or WebTransport instead.

### `moq auth` ([#8205](https://github.com/moq-dev/moq/pull/8205), [#8846](https://github.com/moq-dev/moq/pull/8846), [#9251](https://github.com/moq-dev/moq/pull/9251), [#9354](https://github.com/moq-dev/moq/pull/9354), [#9800](https://github.com/moq-dev/moq/pull/9800), [#9919](https://github.com/moq-dev/moq/pull/9919), [#9930](https://github.com/moq-dev/moq/pull/9930))

- `auth sign` writes `exp` one hour out by default; pass `--ttl` for another lifetime, or `--unbounded` for a token that never expires.
- `auth serve --listen-public` is removed: pass `--listen-secret FILE`, a file holding the secret relays send as the HTTP Basic password (`--auth-url https://relay:<secret>@host/`). A non-loopback `--listen` needs it.
- `auth serve --limit-token` and `--limit-remote` are `--limits-token` and `--limits-remote`.
- Rules are path prefixes: write `--publish anon` for `anon/**`, and `--publish ''` for `**`, in `auth sign`, `auth generate`, and `auth serve`. A wildcard is refused.
- `auth sessions` and `auth revalidate` take `--prefix` instead of `--path`.
- `--revalidate` below one second is refused.
- `auth verify` prints the grant as JSON instead of Rust `Debug` output; parse it as JSON.

### `--broadcast` refuses empty segments ([#6648](https://github.com/moq-dev/moq/pull/6648))

A broadcast name or prefix with a leading, trailing, or doubled `/` is an error instead of being collapsed: pass `--broadcast room/cam`, not `/room/cam/`.

### `--hop` and `--origin` are removed (#4969)

Remove `--hop`, `--origin`, and `MOQ_HOP`: each independent publisher now mints its own identity.
Redundant importers switch as a restart; use `export ts --stitch` to follow them.
Nothing pins a cluster node ID any more.

### `import --linger` sets how long a finished broadcast stays up

A cleanly ended import used to stay up for its `--max-age`; it now stays up for `--linger` (default 30 s), counted from the end, and `--max-age` only sets retention.
Replace `import --max-age 5s` used to shorten that wait with `import --linger 5s`, or `--linger 0s` to close at once.
A reconnect at the same path no longer ends the wait. `import capture` and `import webrtc --connect` refuse `--linger`.

### `import fmp4` and `import hls` unwrap to Legacy (#6250)

Both now publish one `legacy` frame per sample instead of one `cmaf` frame per fragment.
Add `--cmaf` to keep publishing CMAF.

### Capture selects media with `--video` and `--audio` ([#7261](https://github.com/moq-dev/moq/pull/7261), [#7188](https://github.com/moq-dev/moq/pull/7188), [#7238](https://github.com/moq-dev/moq/pull/7238))

`import capture --no-video` and `--no-audio` are `--video off` and `--audio off`.
Capture now encodes video while publishing (`--video on`, the default) instead of only while a viewer subscribes; pass `--video demand` for the old behavior.
Audio defaults to `demand`: it captures continuously and encodes the retained PCM when a viewer subscribes.

### Export staleness flags are `--max-delay` and `--delay` ([#4645](https://github.com/moq-dev/moq/pull/4645), [#4917](https://github.com/moq-dev/moq/pull/4917), [#6522](https://github.com/moq-dev/moq/pull/6522))

`moq export fmp4`, `h264`, and `h265` rename `--max-age` to `--max-delay`.
`moq export ts`, `flv`, `mkv`, and `rtmp` rename it to `--delay`: each frame is written that long after its decode time instead of dropping frames older than it.
The old spelling stops the run naming its replacement. `moq import --max-age` is unchanged: it is the publisher's retention.

### `moq export ts --delay` defaults to 1 s and includes the send-ahead (#5553)

The output trails a TS source by the delay instead of twice it.
With a multiplex rate, video whose HRD declares a longer buffer delay than `--delay` stops the export, naming the delay it needs.
Double an explicit `--delay` to keep the same trail, such as `500ms` to `1s`.

### `moq export ts --linger` is `--follow`, and follows only the same publisher

Rename `export ts --linger` to `--follow`; the old spelling stops the run naming it. `export srt` takes the same `--follow`.
A restarted publisher exits 1 unless `--stitch` follows it as a program switch, and a stitched replacement's first catalog is awaited until it arrives or the replacement goes, so `--follow 0s` no longer refuses a cold one.
A failure other than the publisher leaving, such as a codec TS cannot carry, exits at once rather than after a 1 s grace.

```bash
moq export ts --follow 10s --stitch ...
```

### `moq export fmp4` fixes its track set at the init segment

A rendition added, changed, or left undescribed after the init segment ends the export with an error instead of writing a track missing from the moov.
Restart the export to pick up a new rendition.
Annex-B H.264 and H.265 sources get an `avc3` or `hev1` init from the catalog when it carries enough, and a keyframe whose parameter sets never appeared ends the export instead of waiting 30 seconds.

### `export hls` takes `--hls-listen` and `--hls-tls-*` ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6777](https://github.com/moq-dev/moq/pull/6777), [#8268](https://github.com/moq-dev/moq/pull/8268))

| Before | After |
| --- | --- |
| `export hls --listen` | `export hls --hls-listen` (default `[::]:8089` unless `--output` records to a directory) |
| `export hls --listen-tls-cert`, `-key`, `-generate`, `-root` | `--hls-tls-cert`, `-key`, `-generate`, `-root` |
| `MOQ_LISTEN_TLS_*` for the HLS server | `MOQ_HLS_TLS_*` |

`MOQ_LISTEN_TLS_*` now configures only the MoQ listener, so a deployment that set it for HLS serves HLS without TLS until it is renamed.

### Exports refuse selection flags they ignore ([#4873](https://github.com/moq-dev/moq/pull/4873), [#7261](https://github.com/moq-dev/moq/pull/7261))

`moq export ts`, `hls`, `rtmp`, `srt`, and `webrtc` refuse `--video-name`, `--video-codec`, `--audio-name`, and `--audio-codec` instead of ignoring them, and `export h264`/`h265` refuse the audio ones.
`export flv` now applies them. Drop the flags those exports refused.

### `--catalog-format hangz` is removed ([#7046](https://github.com/moq-dev/moq/pull/7046))

`--catalog-format` takes `hang` or `msf`; `hangz` is refused. A track name carries one encoding, so read the `hang` catalog.

### `fetch --group` takes a group key ([#8638](https://github.com/moq-dev/moq/pull/8638))

`moq fetch --group N` fetches the group whose key is `N`, the timestamp of its first frame in the track's timescale (a moq-lite-05/06 copy keys groups by sequence), instead of the group with sequence `N`.
Omit it for the latest group.

### `moq play --delay` defaults to `auto` (#4162)

`auto` is measured from how late frames arrive instead of derived from RTT.
Pass `--delay 100ms` to keep the old fixed delay.

### Transport Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853), [#7345](https://github.com/moq-dev/moq/pull/7345), [#8122](https://github.com/moq-dev/moq/pull/8122))

`noq`, `iroh`, `cluster-lan`, `websocket`, `qlog`, and `rtc` are removed: every build serves QUIC, WebSocket, TCP, TLS, LAN discovery, qlog, and WebRTC.
Delete them from `--features` when building from source.
Default builds add `nvidia`, `v4l2`, `vaapi`, `s3`, `gcs`, and `azure`; `openh264` stays opt-in.

### The `nvenc` and `nvdec` Cargo features are removed ([#6483](https://github.com/moq-dev/moq/pull/6483))

Enable `nvidia` instead; the old names were aliases for it.

### `capture`, `transcode`, and `play` no longer include OpenH264 (#5771)

Those features pull in moq-video without its software H.264 fallback, so a host without a hardware codec cannot encode or decode H.264.
Add the `openh264` feature, such as `cargo install moq-cli --features transcode,openh264`.

## 0.13 -> 0.14

### Gossip discovery is removed (#4601)

`--cluster-mesh` and TOML `mesh` are refused: list every peer with `--cluster-connect`.

## 0.12 -> 0.13

### `moq auth serve` matches 0.14 relay auth (#4319)

`moq auth serve` never re-checks or expires a session by default; `--revalidate` needs `--expires`, and `--limit-*` needs `--revalidate`.
It refuses a session presenting both a JWT and a certificate.
`--key` takes a file, not an https or JWKS URL.
Pass `--revalidate 1m --expires 1d` to keep re-checking sessions.

## 0.11 -> 0.12

### Commands and flags are renamed

The listen and connect flags split by direction, as in [moq-relay](../moq-relay/MIGRATE.md#flags-split-by-direction).
A renamed flag or environment variable is refused with its replacement named.

| Before | After |
| --- | --- |
| `moq publish`, `moq subscribe` | `moq import`, `moq export` |
| `moq token`, the `moq-token` binary | `moq auth` |
| `--origin` | Removed; publishers mint their own instance |
| `--name` | `--broadcast` |
| `--latency-max` | `--max-age` |
| `--server-bind` | `--listen` |
| `--client-connect` | `--connect` |
| `--tls-disable-verify` | `--connect-tls-insecure` |

### `moq --listen` needs auth

A listener refuses to start without `--auth-url` or `--auth-public` instead of accepting everyone.
Pass `--auth-public '**'` to keep accepting everyone.
