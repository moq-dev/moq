import 'package:moq_ffi/moq_ffi.dart';

import 'aliases.dart';
import 'stream.dart';
import 'version.dart' as version;

/// Everything [Server.listen] can be told.
///
/// A value the native side cannot use fails [Server.listen] with
/// `ConfigMoqException`.
final class ListenOptions {
  /// Local socket address to listen on, e.g. `127.0.0.1:4443` or `[::]:443`.
  final String bind;

  /// PEM certificate chain paths to serve.
  final List<String>? tlsCert;

  /// PEM private key paths to serve.
  final List<String>? tlsKey;

  /// Hostnames to generate a self-signed certificate for.
  final List<String>? tlsGenerate;

  /// Protocol versions to accept, e.g. `moq-lite-03`. Null accepts every
  /// supported version.
  final List<String>? versions;

  /// Cap on the concurrent QUIC streams each peer may open toward this server.
  final int? maxStreams;

  /// Danger: write TLS session secrets to the file `SSLKEYLOGFILE` names, for
  /// decrypting a capture. Off by default; on without `SSLKEYLOGFILE` fails.
  final bool keylog;

  /// The caller's own product tokens, such as `my-app/1.2`, advertised in
  /// SETUP ahead of this package's `moq-dart/<version>`.
  final String? implementation;

  /// Origin whose broadcasts are served to incoming sessions. Null gives each
  /// accepted session a fresh one of its own.
  final OriginProducer? publish;

  /// Origin that receives broadcasts published by incoming sessions. Null gives
  /// each accepted session a fresh one of its own; with [publish] also null,
  /// it is the same origin, so a session reads back what it publishes.
  final OriginProducer? consume;

  const ListenOptions({
    this.bind = '[::]:443',
    this.tlsCert,
    this.tlsKey,
    this.tlsGenerate,
    this.versions,
    this.maxStreams,
    this.keylog = false,
    this.implementation,
    this.publish,
    this.consume,
  });
}

/// A listening MoQ server with publishing and subscription conveniences.
///
/// Build one with [Server.listen]. Routes created on the
/// [ListenOptions.publish] origin are served to incoming sessions, and
/// [requests] streams each incoming [Request] for the caller to accept or
/// reject. [close] stops accepting new sessions, closes every connection,
/// releases the listening socket, and frees the native handle before it
/// returns.
final class Server {
  /// The underlying server handle, freed by [close].
  final MoqServer server;

  /// The bound local address, e.g. `127.0.0.1:4443`. Resolved by [listen].
  final String localAddr;

  bool _closed = false;

  Server._(this.server, this.localAddr);

  /// Bind a server at [ListenOptions.bind] and start accepting.
  ///
  /// Sessions are isolated by default: an omitted [ListenOptions.publish] or
  /// [ListenOptions.consume] origin gives each accepted session its own. Pass
  /// the same [OriginProducer], created with [OriginConfig.proxy], as both to
  /// relay between sessions, or answer a [Request] with
  /// `accept(publish:, consume:)` to choose per session.
  static Future<Server> listen({
    ListenOptions options = const ListenOptions(),
  }) async {
    final server = MoqServer(
      config: MoqServerConfig(
        bind: options.bind,
        versions: options.versions ?? const [],
        tls: MoqServerTls(
          cert: options.tlsCert ?? const [],
          key: options.tlsKey ?? const [],
          generate: options.tlsGenerate ?? const [],
        ),
        quic: MoqQuicConfig(
          maxStreams: options.maxStreams,
          keylog: options.keylog,
        ),
        implementation: version.implementation(options.implementation),
        publish: options.publish,
        consume: options.consume,
      ),
    );
    try {
      final localAddr = await server.listen();
      return Server._(server, localAddr);
    } catch (_) {
      // listen() failed: don't leak the server handle.
      try {
        server.cancel();
      } finally {
        server.dispose();
      }
      rethrow;
    }
  }

  /// SHA-256 fingerprints of the configured TLS certificates, hex-encoded.
  ///
  /// Useful for pinning a generated self-signed certificate in a browser via
  /// WebTransport's `serverCertificateHashes`.
  ///
  /// Throws [StateError] after [close].
  List<String> certFingerprints() {
    _check();
    return server.certFingerprints();
  }

  /// Stream of incoming sessions.
  ///
  /// Each [Request] must be answered with `accept()` to complete the handshake,
  /// or refused with `reject(code:)`, which sends an application code, or
  /// `rejectUnauthorized()`; the returned session must be held to keep
  /// the connection alive. The stream ends when the server stops accepting.
  /// Cancelling releases only its pending accept; the server keeps listening.
  /// Throws [StateError] after [close]; a stream it already returned ends
  /// once the server closes, even if first listened to after.
  Stream<Request> requests() {
    _check();
    return _Requests(this).cast<Request>();
  }

  /// Stop accepting new sessions, close every connection, and release the
  /// listening socket before returning so the address can be bound again
  /// immediately, then free the native handle. Calling it again does nothing.
  void close() {
    if (_closed) return;
    _closed = true;
    try {
      server.cancel();
    } finally {
      server.dispose();
    }
  }

  void _check() {
    if (_closed) throw StateError('the server is closed');
  }
}

final class _Requests extends NativeStream<Request?> {
  final Server server;
  _Requests(this.server);

  @override
  UniffiRustFuture<Request?> read() {
    server._check();
    return server.server.accept();
  }

  /// A request accepted just before [Server.close] is released, not delivered: the server had
  /// already stopped accepting.
  @override
  bool finished(Request? value) {
    if (value == null) return true;
    if (!server._closed) return false;
    discard(value);
    return true;
  }

  /// Once the server closed, a read failing on its freed handle is the end.
  @override
  bool ended(Object error) => server._closed;

  @override
  void discard(Request? value) {
    if (value == null) return;
    try {
      value.cancel();
    } finally {
      value.dispose();
    }
  }
}
