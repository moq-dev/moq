/// JSON tracks, mirroring the `moq-json` crate.
///
/// Each type wraps a track: a producer takes over a `TrackProducer` (the
/// snapshot and stream producers also advertise it in the broadcast's catalog,
/// which has no window mode), and a consumer takes over a `TrackConsumer` that
/// has not read a group yet. Values cross as JSON strings. Compression is the
/// track's: publish JSON with `TrackInfo(compression: Compression.deflate())`, and a consumer
/// reads it with no option of its own. Every write (a snapshot update, a stream
/// append, a window push or pop) takes a timestamp on the broadcast clock, the
/// epoch every track in the broadcast shares, so the track needs a timescale;
/// one without is refused.
/// Import it with a prefix, since `dart:convert` has a `json` too:
///
/// ```dart
/// import 'package:moq/json.dart' as moq_json;
///
/// final status = moq_json.SnapshotProducer(
///   broadcast: broadcast,
///   track: broadcast.publishTrack(
///     name: 'status',
///     info: TrackInfo(timescale: 1000, compression: Compression.deflate()),
///   ),
///   config: moq_json.SnapshotConfig(),
/// );
/// status.update(
///   value: '{"state":"live"}',
///   timestamp: MoqMediaCatalogProducer(broadcast: broadcast).now(),
/// );
/// ```
library;

import 'package:moq_ffi/moq_ffi.dart';

/// Publishes lossy latest-value JSON snapshots on a track it takes over.
typedef SnapshotProducer = MoqJsonSnapshotProducer;

/// Consumes each JSON snapshot state from a track it subscribes to itself, or
/// skips to the newest with `latest()`.
typedef SnapshotConsumer = MoqJsonSnapshotConsumer;

/// Configures a lossy latest-value JSON producer.
typedef SnapshotConfig = MoqJsonSnapshotConfig;

/// A snapshot consumer's subscription priority and playout delay.
typedef SnapshotConsumerConfig = MoqJsonSnapshotConsumerConfig;

/// Publishes a lossless stream of JSON records on a track it takes over.
/// Disposed unfinished, it ends its track cleanly while nobody reads it. A log
/// has a single incarnation, so don't dispose and recreate one a reader may
/// still want under the same name: keep it while idle, or use a fresh name or
/// broadcast.
typedef StreamProducer = MoqJsonStreamProducer;

/// Consumes a lossless stream of JSON records from a track it takes over.
typedef StreamConsumer = MoqJsonStreamConsumer;

/// A JSON string read from a track, with the timestamp of the frame that
/// carried it, or its unscaled group key on a scale-less track.
typedef Value = MoqJsonValue;

/// Publishes a sliding window of JSON records on a track it takes over, pushed
/// at the back and popped from the front. Disposed unfinished, it ends its
/// track cleanly while nobody reads it. A window has a single incarnation, so
/// don't dispose and recreate one a reader may still want under the same name:
/// keep it while idle, or use a fresh name or broadcast.
typedef WindowProducer = MoqJsonWindowProducer;

/// Consumes each push, pop, and skip of a JSON window from a track it takes
/// over. Group rolls never surface.
typedef WindowConsumer = MoqJsonWindowConsumer;

/// Configures a JSON window producer.
typedef WindowConfig = MoqJsonWindowConfig;

/// One change to a window: [WindowEventPush], [WindowEventPop],
/// [WindowEventSkip], or [WindowEventUnknown].
typedef WindowEvent = MoqJsonWindowEvent;

/// A record joined the window at its absolute index.
typedef WindowEventPush = PushMoqJsonWindowEvent;

/// The records in `[start, end)` left the window.
typedef WindowEventPop = PopMoqJsonWindowEvent;

/// The records in `[start, end)` will never be delivered to this reader.
typedef WindowEventSkip = SkipMoqJsonWindowEvent;

/// An event kind this version cannot name yet: read past it.
typedef WindowEventUnknown = UnknownMoqJsonWindowEvent;

/// A [WindowEvent] and the timestamp of the frame that carried it, or its
/// unscaled group key on a scale-less track.
typedef WindowTimed = MoqJsonWindowTimed;
