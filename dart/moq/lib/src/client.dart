import 'package:moq_ffi/moq_ffi.dart';

import 'aliases.dart';
import 'stream.dart';
import 'version.dart' as version;

/// Scope for discovering announcements.
final class AnnounceOptions {
  /// The prefix to list with every path beneath it; empty lists every path.
  final String prefix;

  /// Also list paths with a segment starting with `.` below [prefix].
  final bool hidden;

  const AnnounceOptions({this.prefix = '', this.hidden = false});

  AnnounceConfig get _ffi => AnnounceConfig(prefix: prefix, hidden: hidden);
}

/// Everything [Moq.connect] can be told beyond the URL, named and nested like
/// the FFI's [MoqClientConfig].
///
/// Every field is optional; a null keeps the native default. A value the native
/// side cannot use fails [Moq.connect] with `ConfigMoqException`.
final class ConnectOptions {
  /// Local socket address to bind, e.g. `0.0.0.0:0`.
  final String? bind;

  /// Protocol versions to offer, most preferred first, e.g. `moq-lite-03`.
  /// Null offers every supported version, which [versions] lists.
  final List<String>? versions;

  /// Credentials every dial presents. The first is the connection credential,
  /// sent in SETUP and, while an offered version can't carry it there, the
  /// URL's `?jwt=`; each other one widens the session's grant over in-band
  /// AUTH. A URL that already carries `?jwt=` keeps it, and then every token
  /// rides AUTH. Replace them before they expire through [Moq.tokens].
  final List<String>? tokens;

  /// How long one connect may take, dial and handshake together. Null uses 30s,
  /// and zero is refused.
  final Duration? timeout;

  /// Wait forever for a connect instead. Refused with [timeout] set.
  final bool timeoutUnlimited;

  /// Happy Eyeballs: how long before the next resolved address is also dialed.
  final Duration? race;

  /// Happy Eyeballs: how long IPv4 waits for the full DNS answer.
  final Duration? resolutionDelay;

  /// Certificate trust and the mTLS identity, such as `ClientTls(insecure: true)`
  /// for a self-signed relay during local development.
  final ClientTls? tls;

  /// QUIC transport tuning.
  final QuicConfig? quic;

  /// The WebSocket fallback raced against QUIC for `http(s)` URLs.
  final WebSocketConfig? websocket;

  /// Set true for a one-shot dial. By default an established session redials
  /// with backoff whenever the transport drops. The first dial never retries:
  /// [Moq.connect] throws its error instead.
  final bool once;

  /// Retry pacing for the automatic reconnect.
  final Backoff? backoff;

  /// The caller's own product tokens, such as `my-app/1.2`, advertised in
  /// SETUP ahead of this package's `moq-dart/<version>`.
  final String? implementation;

  /// Origin to announce broadcasts through; auto-created when null.
  final OriginProducer? publish;

  /// Origin to discover broadcasts through; auto-created when null.
  final OriginProducer? consume;

  const ConnectOptions({
    this.bind,
    this.versions,
    this.tokens,
    this.timeout,
    this.timeoutUnlimited = false,
    this.race,
    this.resolutionDelay,
    this.tls,
    this.quic,
    this.websocket,
    this.once = false,
    this.backoff,
    this.implementation,
    this.publish,
    this.consume,
  });

  MoqClientConfig get _ffi => MoqClientConfig(
    bind: bind,
    versions: versions ?? const [],
    tokens: tokens ?? const [],
    timeout: timeout,
    timeoutUnlimited: timeoutUnlimited,
    race: race,
    resolutionDelay: resolutionDelay,
    tls: tls ?? ClientTls(),
    quic: (quic ?? const QuicConfig())._ffi,
    websocket: (websocket ?? const WebSocketConfig())._ffi,
    once: once,
    backoff: backoff ?? MoqBackoff(),
    implementation: version.implementation(implementation),
    publish: publish,
    consume: consume,
  );
}

/// QUIC transport tuning for [ConnectOptions.quic]. The WebSocket fallback
/// takes only [maxStreams], [idleTimeout], [idleTimeoutUnlimited], and
/// [pingInterval], with a 30s idle timeout when [idleTimeout] is null and
/// [idleTimeoutUnlimited] is false. Null fields keep the library or backend
/// default.
final class QuicConfig {
  /// Cap on the concurrent QUIC streams the peer may open toward this
  /// connection. MoQ opens one stream per group, so a subscriber to many
  /// tracks may want this raised.
  final int? maxStreams;

  /// How long an idle connection survives before it is dropped. Null keeps each
  /// transport's own default, which [idleTimeoutDefaults] reports; set, it
  /// governs the WebSocket fallback too. Zero is refused.
  final Duration? idleTimeout;

  /// Never drop an idle connection locally; the peer's idle timeout still
  /// applies. Refused with [idleTimeout] set.
  final bool idleTimeoutUnlimited;

  /// How often an idle QUIC connection sends a PING; null derives it from the
  /// effective idle timeout, and zero is refused.
  final Duration? pingInterval;

  /// UDP generic segmentation offload; null leaves the choice to the backend.
  final bool? gso;

  /// Path MTU discovery; null leaves the choice to the backend.
  final bool? mtuDiscovery;

  /// The congestion control algorithm; null runs BBR v3.
  final CongestionControl? congestionControl;

  /// Directory, which must exist, to write qlog traces into.
  final String? qlog;

  /// Danger: write TLS session secrets to the file `SSLKEYLOGFILE` names, for
  /// decrypting a capture. Off by default; on without `SSLKEYLOGFILE` fails.
  final bool keylog;

  const QuicConfig({
    this.maxStreams,
    this.idleTimeout,
    this.idleTimeoutUnlimited = false,
    this.pingInterval,
    this.gso,
    this.mtuDiscovery,
    this.congestionControl,
    this.qlog,
    this.keylog = false,
  });

  MoqQuicConfig get _ffi => MoqQuicConfig(
    maxStreams: maxStreams,
    idleTimeout: idleTimeout,
    idleTimeoutUnlimited: idleTimeoutUnlimited,
    pingInterval: pingInterval,
    gso: gso,
    mtuDiscovery: mtuDiscovery,
    congestionControl: congestionControl,
    qlog: qlog,
    keylog: keylog,
  );
}

/// The WebSocket fallback for [ConnectOptions.websocket], raced against QUIC
/// for `http(s)` URLs.
final class WebSocketConfig {
  /// Set false to stop the fallback, e.g. against a relay that only serves
  /// QUIC. On by default.
  final bool? enabled;

  /// Head start QUIC gets before the fallback joins the race; 200ms by
  /// default, and zero races both at once.
  final Duration? delay;

  const WebSocketConfig({this.enabled, this.delay});

  MoqWebSocketConfig get _ffi =>
      MoqWebSocketConfig(enabled: enabled, delay: delay);
}

/// The protocol versions offered by default, most preferred first, spelled the
/// way [ConnectOptions.versions] takes them.
List<String> versions() => moqVersions();

/// The default idle timeouts for QUIC and QMux (including WebSocket), for
/// display while [QuicConfig.idleTimeout] is unset.
IdleTimeouts idleTimeoutDefaults() => moqIdleTimeoutDefaults();

/// Start native logging at `error`, `warn`, `info`, `debug`, or `trace` (empty
/// for `info`); a set `RUST_LOG` overrides it. Throws on a second call.
void logLevel(String level) => moqLogLevel(level: level);

/// A MoQ session with publishing and subscription conveniences.
final class Moq {
  final Client _client;

  /// The established raw MoQ session, disposed by [close].
  final Session session;

  Future<void>? _closing;

  Moq._(this.session, this._client);

  /// Connect to a relay at [url].
  ///
  /// Resolves once the first session is established: the peer accepted its
  /// credential or drained it with a GOAWAY, or, on moq-lite 03/04, which
  /// never answer it, it stayed up 1s. Throws the first dial's error instead,
  /// such as `ConnectMoqException` or a refused credential (see `isAuth`),
  /// and never retries it: call again to retry. Once established, watch
  /// `session.state()` for reconnects. A config the native side cannot use
  /// throws too.
  ///
  /// With neither [ConnectOptions.publish] nor [ConnectOptions.consume]
  /// given, both sides of the session share one origin, so a broadcast
  /// announced here is discoverable through [announced]. Wiring either
  /// side opts out and isolates the two directions.
  static Future<Moq> connect(
    String url, {
    ConnectOptions options = const ConnectOptions(),
  }) async {
    final client = Client(config: options._ffi);
    try {
      final session = await client.connect(url: url);
      return Moq._(session, client);
    } catch (_) {
      try {
        client.cancel();
      } finally {
        client.dispose();
      }
      rethrow;
    }
  }

  /// Create a route at exactly [path], owning a new broadcast to fill.
  ///
  /// Visible at once unless [options] is hidden: create it hidden to populate
  /// its `broadcast()` first (calling `requests` if tracks are served on
  /// demand), then `announce()` it. Hold the route: cancelling or disposing it
  /// retracts it, and closing the broadcast ends both.
  MoqRoute route(String path, {RouteOptions? options}) =>
      session.publish().route(path: path, options: options ?? RouteOptions());

  /// List the paths matching [options] as each becomes present or absent;
  /// prefixes stay relative to the origin.
  ///
  /// Listen to `announced(...).updates()` for a [Stream] of [AnnounceEvent]
  /// that releases the cursor when the subscription ends. A new publisher
  /// identity keeps its path present, so use [follow] to see it.
  AnnounceConsumer announced({
    AnnounceOptions options = const AnnounceOptions(),
  }) => session.consume().announced(config: options._ffi);

  /// Follow the broadcast at exactly [path]: each `available()` resolves the
  /// next identity serving it, such as a restarted publisher, or null once the
  /// path goes offline. Pass an [identity] a route reported to follow only that
  /// stream; another one taking over also resolves null.
  Following follow(String path, {Identity? identity}) =>
      session.consume().follow(path: path, identity: identity);

  /// Resolve one publisher identity of the broadcast at [path]. Pass an
  /// [identity] a route reported to refuse any other stream.
  Future<BroadcastConsumer> request(String path, {Identity? identity}) =>
      session.consume().request(path: path, identity: identity);

  /// Consume a named broadcast directly over this session without waiting for
  /// prior announcements or discovery.
  BroadcastConsumer consumeBroadcast(String path) =>
      session.consumeBroadcast(path: path);

  /// The session's bandwidth allocator.
  ///
  /// Every call returns a handle to the same registry. [Allocator.reserve]
  /// a share for an app-owned encoder; dropping the [Reservation] hands
  /// the room back.
  Allocator allocator() => session.allocator();

  /// The session's viewers, dividing the connection's receive estimate among
  /// the broadcasts watched over it.
  ///
  /// Every call returns a handle to the same registry, and the session sends
  /// what its viewers' ceilings add up to as its PROBE target. [Viewers.watch]
  /// a broadcast with the ceiling of the largest rendition the player would
  /// switch to, read its slice with [Viewer.rate], and dispose the [Viewer]
  /// once the broadcast stops being watched.
  Viewers viewers() => session.viewers();

  /// Follow the grant the peer gave this session.
  ///
  /// Listen to [GrantConsumerUpdates.updates] for the current grant and each
  /// change. Every call returns an independent consumer.
  GrantConsumer grants() => session.grants();

  /// The credentials every dial presents ([ConnectOptions.tokens]), to
  /// replace while running.
  ///
  /// [TokensSet.set] replaces them, such as before the current ones expire: the
  /// next dial presents them, and a live session with in-band AUTH presents
  /// them at once, withdrawing each replaced token once its replacements are
  /// answered, even when one is refused. An empty token throws
  /// `ConfigMoqException`. Await [Tokens.answered] for the relay's verdict.
  Tokens tokens() => session.tokens()!;

  /// Present a request token, for a route or [Claim] to carry with `setAuth`.
  ///
  /// On moq-transport it rides each naming route's announcing request; on
  /// moq-lite it needs AUTH, where it earns a grant. The session presents it
  /// again on every reconnect. Await [Credential.answered] for the peer's
  /// verdict. An empty token throws `ConfigMoqException`.
  Credential credential(String token) => session.credential(token: token);

  /// Drain within one second, then stop the client and release [session] and
  /// the client's native handles. Calling it again returns the same future.
  ///
  /// `moq-lite-05` and newer wait for the peer to receive finished tails; older
  /// Lite versions and IETF wait only for transport ACKs. Handles this returned
  /// earlier, such as [tokens] or [announced], stay yours to release. After
  /// `session.cancel()` there is nothing to drain, and this throws the cancel's
  /// error once the handles are released.
  Future<void> close() => _closing ??= _close();

  Future<void> _close() async {
    try {
      session.shutdown();
      await session.closed();
    } finally {
      try {
        _client.cancel();
      } finally {
        session.dispose();
        _client.dispose();
      }
    }
  }
}

/// A [Stream] view over a session's grant.
extension GrantConsumerUpdates on GrantConsumer {
  /// The current grant, then each change, null while there is none.
  ///
  /// Listen once: the consumer is cancelled and released when the subscription
  /// ends. Ends when the session shuts down, and errors with its close reason
  /// otherwise.
  Stream<Grant?> updates() => _Grants(this);
}

/// A [Stream] view over an announcement cursor.
extension AnnounceConsumerUpdates on AnnounceConsumer {
  /// Stream announce events until the cursor ends.
  ///
  /// Listen once: the cursor is cancelled and released when the subscription
  /// ends.
  Stream<AnnounceEvent> updates() => _Updates(this).cast<AnnounceEvent>();
}

final class _Grants extends NativeStream<Grant?> {
  final GrantConsumer grants;
  _Grants(this.grants);

  @override
  Iterable<Grant?> initial() => [grants.grant()];

  @override
  UniffiRustFuture<Grant?> read() => grants.changed();

  @override
  bool ended(Object error) =>
      error is MoqException && moqErrorIsShutdown(err: error);

  @override
  void release() {
    try {
      grants.cancel();
    } finally {
      grants.dispose();
    }
  }
}

final class _Updates extends NativeStream<AnnounceEvent?> {
  final AnnounceConsumer cursor;
  _Updates(this.cursor);

  @override
  UniffiRustFuture<AnnounceEvent?> read() => cursor.next();

  @override
  bool finished(AnnounceEvent? value) => value == null;

  @override
  void release() {
    try {
      cursor.cancel();
    } finally {
      cursor.dispose();
    }
  }
}
