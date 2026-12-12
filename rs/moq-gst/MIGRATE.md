# Migrating moq-gst

How to update your pipelines for each breaking change, newest first.

## 0.4 -> 0.22

### `tls-disable-verify` is `connect-tls-insecure` ([#9360](https://github.com/moq-dev/moq/pull/9360))

`moqsink` and `moqsrc` rename the property; the old name is unknown, so a pipeline setting it fails to build.
Replace `tls-disable-verify=true` with `connect-tls-insecure=true`.

### `quic-idle-timeout` is `connect-idle-timeout`, a duration string ([#10412](https://github.com/moq-dev/moq/pull/10412))

Replace `quic-idle-timeout=15000` with `connect-idle-timeout=15000ms` or `connect-idle-timeout=15s`.
Replace `quic-idle-timeout=0` with `connect-idle-timeout=none` to disable the local timeout.
Omit the property to keep the transport defaults (10 s for QUIC, 30 s for WebSocket). An explicit duration applies to both transports.

GObject applications must use the new name and read and write it as a nullable string.
In C, use a `gchar *` result with `g_object_get()`, free it with `g_free()`, and pass a string or null to `g_object_set()`.
GLib rejects the old name before reading the argument.

### `quic-keep-alive` is `quic-ping-interval` ([#9876](https://github.com/moq-dev/moq/pull/9876), [#7449](https://github.com/moq-dev/moq/pull/7449), [#7347](https://github.com/moq-dev/moq/pull/7347))

`moqsink` and `moqsrc` replace `quic-keep-alive` (milliseconds, default 3000, `0` disabled keep-alives) with `quic-ping-interval` (milliseconds).
Its default, and `0`, derive the interval from the idle timeout (3 s against the 10 s default), so QUIC keep-alives can no longer be turned off.
Over the WebSocket fallback, `connect-idle-timeout=none` and `quic-ping-interval=0` send nothing to a relay that also has no idle timeout and leaves `quic.ping_interval` unset.
Rename the property, or drop a `quic-keep-alive=0`.

### An unreachable relay at startup is an error ([#8478](https://github.com/moq-dev/moq/pull/8478))

`moqsink` and `moqsrc` post an ERROR when their first connect fails, instead of retrying until the relay appears.
Reconnects after a session was established still retry.
Start the pipeline once the relay is reachable, or restart it on that error.

### `moqsink` holds EOS for `linger` ([#6636](https://github.com/moq-dev/moq/pull/6636))

At end of stream `moqsink` keeps the finished broadcast up for its new `linger` property (milliseconds, default 30000) so late subscribers get the tail, and posts EOS only after it.
A pipeline waiting on EOS to exit now waits 30 s more: set `linger=0` to close at once.

### The `encoder` pad property is removed ([#6595](https://github.com/moq-dev/moq/pull/6595))

`moqsink` request pads no longer have `encoder`; a pipeline setting `encoder=true` on a pad fails.
Drop it: catalog jitter and delay are measured from frame timestamps, so a local encoder needs no hint.

### A disabled `moqsrc` rendition ends its pad

Disabling a rendition in the catalog now ends its pad with EOS instead of holding it idle, and a re-enable adds a new pad (`video_1` after `video_0`) whose stream starts at the live edge, like any rendition the catalog adds.
A pipeline linked by pad name, such as `s.video_0 ! ...`, must link the new pad from `pad-added` to keep playing across a disable.
Push-to-talk publishers no longer disable a rendition to mute it, so a mute keeps the pad.

### `moqsrc` audio caps are the standard ones

`moqsrc` audio pads now carry `rate` and `channels` as `int`, and Opus pads the mapping fields (`channel-mapping-family`, `stream-count`, `coupled-count`, plus `channel-mapping` beyond stereo) with the OpusHead and an empty OpusTags as `streamheader`, so `decodebin` and `opusdec` accept them and `opusdec` applies the output gain.
Opus pads no longer carry the nonstandard `codec_data` and `stream-format=ogg`; a capsfilter naming either, or a `uint` rate or channel count, must drop it.

### Key logging is opt-in (#5907)

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Set `quic-keylog=true` on `moqsink` or `moqsrc` as well to capture them; without `SSLKEYLOGFILE` the element fails to start.

### The status enum is `GstMoqConnectionStatus` ([#10687](https://github.com/moq-dev/moq/pull/10687))

The GType of `moqsink`'s `status` property is registered as `GstMoqConnectionStatus` instead of `GstMoqSinkConnectionStatus`.
An application that looks the enum up by GType name, such as `g_type_from_name()`, uses the new name; reading the property and its nicks is unchanged.
In Rust, `ConnectionStatus` is `#[non_exhaustive]`: add a wildcard arm to matches on it.

### Rust embedders move to gstreamer 0.25 (#6169)

Only Rust code that links `gstmoq` as a library is affected; pipelines and the loadable plugin are not.
`plugin_init`, `plugin_register_static`, and the `glib::Enum` impls on `ConnectionStatus` and `MediaContainer` now use gstreamer 0.25 and glib 0.22 types, which need Rust 1.92.
Bump your own `gstreamer` dependency to 0.25 (and `glib` to 0.22) so the `gst::Plugin`, `glib::BoolError`, and `glib::Value` types match.

## 0.3 -> 0.4

### Rate estimates are `estimated-*-rate`

The `moqsink` properties `estimated-send-bitrate` and `estimated-recv-bitrate` are `estimated-send-rate` and `estimated-recv-rate`, with no alias: an application or `gst-launch` line naming the old ones fails at runtime.
