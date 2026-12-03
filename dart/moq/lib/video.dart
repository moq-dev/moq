/// Native video encoding, publication, and decoding.
///
/// Import it with a prefix, since `Frame` and `Codec` mean something else in
/// the other libraries:
///
/// ```dart
/// import 'package:moq/video.dart' as video;
/// ```
library;

import 'dart:async';
import 'dart:typed_data';

import 'package:moq_ffi/moq_ffi.dart';

import 'src/surface.dart';

export 'src/surface.dart' show PixelBuffer, Surface, UnknownSurface;

/// Encodes raw pictures and publishes them as a track; create one from the broadcast's
/// `CatalogProducer` with `await Producer.open(...)`.
///
/// Await each call before the next: a call made while another is in flight fails with
/// `BusyMoqException`, so a camera that outruns the encoder drops frames instead of queueing them.
typedef Producer = MoqVideoProducer;

/// Encodes raw pictures without publishing them; create one with `await Encoder.open(...)` and
/// await each call before the next, as with [Producer].
typedef Encoder = MoqVideoEncoder;

/// The pixel layout, resolution, and framerate written to a [Producer].
typedef EncoderInput = MoqVideoEncoderInput;

/// The codec, bitrate, group mode, and backend preference.
typedef EncoderOutput = MoqVideoEncoderOutput;

/// Selects the decoder and configures what a [Consumer] delivers.
/// On Raspberry Pi 4, automatic selection may pick the higher-latency V4L2 decoder.
/// Set `backend: SoftwareDecoder()` to use OpenH264 for H.264.
typedef DecoderOutput = MoqVideoDecoderOutput;

/// The decoder backend preference.
typedef DecoderBackend = MoqVideoDecoderBackend;

/// Prefer a platform hardware decoder, falling back to software.
typedef AutoDecoder = AutoMoqVideoDecoderBackend;

/// Hardware only; fails if none is available.
typedef HardwareDecoder = HardwareMoqVideoDecoderBackend;

/// Software only, such as OpenH264 for H.264.
typedef SoftwareDecoder = SoftwareMoqVideoDecoderBackend;

/// A specific decoder by name, such as `videotoolbox`, `v4l2`, or `openh264`.
typedef NamedDecoder = NamedMoqVideoDecoderBackend;

/// One raw picture with its presentation timestamp.
typedef Frame = MoqVideoFrame;

/// One encoded access unit from an [Encoder].
typedef Packet = MoqVideoPacket;

/// Selects the video encoder codec. Build one with `Codec.h264()` or `Codec.h265()`.
typedef Codec = MoqVideoCodec;

/// A CPU pixel layout (I420 or RGBA).
typedef PixelFormat = MoqVideoPixelFormat;

/// The encoder backend preference.
typedef EncoderBackend = MoqVideoEncoderBackend;

/// Prefer a platform hardware encoder, falling back to software.
typedef AutoEncoder = AutoMoqVideoEncoderBackend;

/// Hardware only; fails if none is available. On Android this means MediaCodec,
/// whose preferred encoder is a software one on a device without hardware for
/// the codec, such as an emulator. A device with no encoder for the codec at
/// all fails.
typedef HardwareEncoder = HardwareMoqVideoEncoderBackend;

/// Software only (openh264, H.264 only).
typedef SoftwareEncoder = SoftwareMoqVideoEncoderBackend;

/// A specific backend by name, such as `videotoolbox`, `mediafoundation`, `mediacodec`, `nvenc`,
/// `vaapi`, or `openh264`.
typedef NamedEncoder = NamedMoqVideoEncoderBackend;

/// Input, codec settings, and publication ownership for a producer.
typedef ProducerOptions = MoqVideoProducerOptions;

/// An exact video frame rate in frames per second.
typedef FrameRate = MoqVideoFrameRate;

/// Subscribes to a catalog video rendition and yields each [Read]; open one with [Consumer.subscribe].
final class Consumer {
  final MoqVideoConsumer _inner;

  Consumer._(this._inner);

  /// Subscribe to the catalog video rendition [id] and decode it.
  static UniffiRustFuture<Consumer> subscribe({
    required MoqBroadcastConsumer broadcast,
    required String id,
    required MoqVideo catalogVideo,
    required DecoderOutput output,
  }) => _MappedFuture(
    MoqVideoConsumer.subscribe(
      broadcast: broadcast,
      id: id,
      catalogVideo: catalogVideo,
      output: output,
    ),
    Consumer._,
  );

  /// The next frame, gap, or end, or null once the track ends; cancelling the future aborts only this read.
  UniffiRustFuture<Read?> next() => _MappedFuture(
    _inner.next(),
    (read) => read == null ? null : Read._from(read),
  );

  /// Cancel all current and future reads.
  void cancel() => _inner.cancel();

  /// Release the native consumer.
  void dispose() => _inner.dispose();
}

/// One item a [Consumer] reads, in delivery order: [ReadFrame], [ReadGap], or [ReadEnd].
sealed class Read {
  const Read._();

  static Read _from(MoqVideoRead read) => switch (read) {
    FrameMoqVideoRead(:final frame) => ReadFrame._(DecodedFrame._(frame)),
    GapMoqVideoRead(:final timestamp, :final duration) => ReadGap._(
      timestamp,
      duration,
    ),
    EndMoqVideoRead(:final end) => ReadEnd._(end),
    _ => throw StateError('unknown video read: $read'),
  };
}

/// A decoded picture; `dispose()` its frame promptly, since held frames stall the decoder.
final class ReadFrame extends Read {
  /// The decoded picture.
  final DecodedFrame frame;

  const ReadFrame._(this.frame) : super._();
}

/// Media after what was already read was lost; what follows does not continue it.
final class ReadGap extends Read {
  /// The furthest presentation point already read.
  final MoqTimestamp timestamp;

  /// An upper bound on how long until the next picture resumes.
  final Duration duration;

  const ReadGap._(this.timestamp, this.duration) : super._();
}

/// The publisher stopped its encoder; what follows comes from a fresh encoder.
final class ReadEnd extends Read {
  /// Where the stopped encoder's media stops.
  final MoqTimestamp end;

  const ReadEnd._(this.end) : super._();
}

/// A decoded picture from a [Consumer]; `dispose()` it promptly, since held frames stall the decoder.
final class DecodedFrame {
  final MoqVideoDecodedFrame _inner;

  DecodedFrame._(this._inner);

  /// The presentation timestamp.
  MoqTimestamp timestamp() => _inner.timestamp();

  /// The decoded width in pixels; `resize` is only a hint.
  int width() => _inner.width();

  /// The decoded height in pixels.
  int height() => _inner.height();

  /// The picture converted to tightly packed CPU pixels in [format].
  Uint8List pixels({required PixelFormat format}) =>
      _inner.pixels(format: format);

  /// The decoder's platform surface, or null when the frame is in CPU memory.
  Surface? surface() => _inner.surface();

  /// Release the frame's surface back to the decoder.
  void dispose() => _inner.dispose();
}

/// A native future mapped through [_map], still cancellable at its source.
final class _MappedFuture<S, T> implements UniffiRustFuture<T> {
  final UniffiRustFuture<S> _source;
  final Future<T> _future;

  _MappedFuture(this._source, T Function(S) map) : _future = _source.then(map);

  @override
  Future<void> cancel() {
    // The mapped future fails with the source's cancellation too; handle it so
    // a caller awaiting only cancel() leaves no uncaught error.
    final done = _future.then<void>(
      (_) {},
      onError: (Object _, StackTrace _) {},
    );
    _source.cancel();
    return done;
  }

  @override
  Stream<T> asStream() => _future.asStream();

  @override
  Future<T> catchError(Function onError, {bool Function(Object error)? test}) =>
      _future.catchError(onError, test: test);

  @override
  Future<R> then<R>(
    FutureOr<R> Function(T value) onValue, {
    Function? onError,
  }) => _future.then(onValue, onError: onError);

  @override
  Future<T> timeout(Duration timeLimit, {FutureOr<T> Function()? onTimeout}) =>
      _future.timeout(timeLimit, onTimeout: onTimeout);

  @override
  Future<T> whenComplete(FutureOr<void> Function() action) =>
      _future.whenComplete(action);
}
