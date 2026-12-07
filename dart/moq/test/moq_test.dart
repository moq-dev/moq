import 'dart:convert';
import 'dart:io' show Platform;
import 'dart:typed_data';

import 'package:moq/audio.dart' as moq_audio;
import 'package:moq/media.dart' as moq_media;
import 'package:moq/json.dart' as moq_json;
import 'package:moq/moq.dart';
import 'package:moq/video.dart' as moq_video;
import 'package:test/test.dart' hide Retry;

const timeout = Duration(seconds: 10);

/// The next announce event.
/// Subscribe to [name], returning the request it makes and the subscribe its answer completes.
Future<(TrackRequest, Future<TrackConsumer>)> requested(
  BroadcastProducer broadcast,
  BroadcastRequests requests,
  String name,
) async {
  final subscribe = broadcast
      .consume()
      .subscribeTrack(name: name, subscription: null)
      .timeout(timeout);
  final request = (await requests.requestedTrack().timeout(timeout))!;
  expect(request.name(), name);
  return (request, subscribe);
}

Future<AnnounceEvent> nextRoute(AnnounceConsumer announced) async {
  final event = await announced.next().timeout(timeout);
  if (event == null) throw StateError('announce stream ended');
  return event;
}

/// A server on a free local port with a generated certificate.
Future<Server> listen({
  List<String>? versions,
  OriginProducer? publish,
  OriginProducer? consume,
}) => Server.listen(
  options: ListenOptions(
    bind: '127.0.0.1:0',
    tlsGenerate: const ['localhost'],
    versions: versions,
    publish: publish,
    consume: consume,
  ),
).timeout(timeout);

/// Accept the next session [server] receives.
Future<Session> accept(Server server) async =>
    (await server.requests().first.timeout(timeout)).accept().timeout(timeout);

/// A one-shot client to [server] that trusts its generated certificate.
Future<Moq> connect(Server server, {List<String>? versions}) => Moq.connect(
  'https://${server.localAddr}',
  options: ConnectOptions(
    tls: ClientTls(insecure: true),
    bind: '127.0.0.1:0',
    versions: versions,
    once: true,
  ),
).timeout(timeout);

void main() {
  test('datagram-only requests have independent priority demand', () async {
    final broadcast = BroadcastProducer();
    final stream = broadcast.publishTrack(name: 'events', info: null);
    final requests = broadcast.requests().datagrams();
    final consumer = broadcast.consume().datagrams(name: 'events');
    consumer.setPriority(priority: 12);
    final request = (await requests.requested().timeout(timeout))!;
    expect(request.name(), 'events');
    expect(request.priority(), 12);
    final producer = request.accept(info: null);
    expect(producer.priority(), 12);
    expect(stream.demand().wanted(), isFalse);
    producer.write(
      datagram: Datagram(
        timestamp: Timestamp.unscaled(7),
        payload: utf8.encode('seven'),
      ),
    );
    final datagram = await consumer.recv().timeout(timeout);
    expect(datagram?.timestamp.scale, isNull);
    expect(datagram?.timestamp.value, 7);
    expect(datagram?.payload, utf8.encode('seven'));
    // A scale-less datagram's key is its bare unscaled timestamp.
    producer.write(
      datagram: Datagram(
        timestamp: Timestamp.unscaled(9),
        payload: utf8.encode('nine'),
      ),
    );
    expect((await consumer.recv().timeout(timeout))?.timestamp.value, 9);
    consumer.cancel();
    expect(await producer.priorityChanged(last: 12).timeout(timeout), isNull);
    producer.finish();
    requests.cancel();
    broadcast.close();
  });

  test('container timebase belongs to one broadcast', () {
    final owner = BroadcastProducer();
    final other = BroadcastProducer();
    final timebase = moq_media.Timebase(broadcast: owner);
    expect(
      () => moq_media.ContainerProducer(
        broadcast: other,
        init: moq_media.ContainerInit(
          format: moq_media.ContainerFormat.fmp4(),
          data: Uint8List(0),
          timebase: timebase,
        ),
      ),
      throwsA(isA<CodecMoqException>()),
    );
    owner.close();
    expect(
      () => moq_media.Timebase(broadcast: owner),
      throwsA(isA<ClosedMoqException>()),
    );
    other.close();
  });

  test('catalog handle closes with its broadcast', () {
    final broadcast = BroadcastProducer();
    final catalog = moq_media.CatalogProducer(broadcast: broadcast);
    catalog.setSection(name: 'app', json: '{"value":42}');
    catalog.now();
    broadcast.close();
    expect(
      () => catalog.removeSection(name: 'app'),
      throwsA(isA<ClosedMoqException>()),
    );
    expect(() => catalog.now(), throwsA(isA<ClosedMoqException>()));
  });

  // Updates published before the reader joins reach a holding reader in order, each with its
  // timestamp; an arrival reader takes only the newest.
  test('a holding catalog reader reads every update within its delay', () async {
    final broadcast = BroadcastProducer();
    final catalog = moq_media.CatalogProducer(broadcast: broadcast);
    for (final value in ['1', '2']) {
      catalog.setSection(name: 'app', json: value);
    }
    final consumer = broadcast.consume();

    for (final (delay, expected) in [
      (Duration.zero, ['2']),
      (const Duration(minutes: 1), ['1', '2']),
    ]) {
      final reader = await moq_media.CatalogConsumer.subscribe(
        broadcast: consumer,
        delay: delay,
      );
      final read = <String>[];
      var last = 0;
      while (read.isEmpty || read.last != '2') {
        final update = await reader.next().timeout(timeout);
        expect(update, isNotNull, reason: '$delay delay');
        expect(update!.timestamp.scale, isNotNull);
        expect(
          update.timestamp.value,
          greaterThan(last),
          reason: '$delay delay',
        );
        last = update.timestamp.value;
        // The broadcast's first catalog, published before any section, is not one of ours.
        final app = update.sections['app'];
        if (app != null) read.add(app);
      }
      reader.cancel();
      expect(read, expected, reason: '$delay delay');
    }
    broadcast.close();
  });

  test('a metadata subscription reads frame headers', () async {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(
      name: 'video',
      info: TrackInfo(maxAge: Duration.zero, timescale: 1000000),
    );
    final MetaConsumer meta = await broadcast
        .consume()
        .subscribeMeta(name: 'video', subscription: null)
        .timeout(timeout);
    expect(meta.info().timescale, 1000000);

    final group = track.appendGroup(
      frame: Frame(
        payload: utf8.encode('key'),
        timestamp: Timestamp(value: 0, scale: 1000000),
      ),
    );
    group.writeFrame(
      frame: Frame(
        payload: Uint8List(0),
        timestamp: Timestamp(value: 1, scale: 1000000),
      ),
    );
    group.finish();
    track.finish();

    final MetaGroup read = (await meta.recvGroup().timeout(timeout))!;
    expect(read.start(), 0);
    final headers = <(int, int, int?)>[];
    while (true) {
      final FrameHeader? header = await read.nextHeader().timeout(timeout);
      if (header == null) break;
      headers.add((
        header.size,
        header.timestamp.value,
        header.timestamp.scale,
      ));
    }
    expect(headers, [(3, 0, 1000000), (0, 1, 1000000)]);
    expect(await meta.recvGroup().timeout(timeout), isNull);
    meta.cancel();
    broadcast.close();
  });

  test('releasing a producer ends an on-demand track', () async {
    final broadcast = BroadcastProducer();
    final requests = broadcast.requests();

    final idle = broadcast.publishTrack(name: 'idle', info: null);
    final idleDemand = idle.demand();
    while (await idleDemand.wantedChanged().timeout(timeout)) {}
    idle.dispose();
    await expectLater(
      idleDemand.wantedChanged().timeout(timeout),
      throwsA(isA<ClosedMoqException>()),
    );

    // Published upfront, a track is never asked for again: its reader fails.
    final upfront = broadcast.publishTrack(name: 'upfront', info: null);
    final reader = await broadcast
        .consume()
        .subscribeTrack(name: 'upfront', subscription: null)
        .timeout(timeout);
    upfront.dispose();
    await expectLater(
      reader.readFrame().timeout(timeout),
      throwsA(isA<DroppedMoqException>()),
    );

    final (served, subscribe) = await requested(broadcast, requests, 'status');
    final track = served.accept(info: null);
    final late = await subscribe;
    track.dispose();

    final request = (await requests.requestedTrack().timeout(timeout))!;
    expect(request.name(), 'status');
    final next = request.accept(info: null);
    next.writeFrame(
      frame: Frame(
        payload: utf8.encode('served again'),
        timestamp: Timestamp.unscaled(0),
      ),
    );
    final frame = await late.readFrame().timeout(timeout);
    expect(utf8.decode(frame!.payload), 'served again');
    late.cancel();
    requests.cancel();
    broadcast.close();
  });

  test('raw writes on a scale-less track carry their group key', () async {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(name: 'untimed', info: null);
    final consumer = track.consume(subscription: null);
    track.writeFrame(
      frame: Frame(
        payload: utf8.encode('payload'),
        timestamp: Timestamp.unscaled(0),
      ),
    );
    final frame = await consumer.readFrame().timeout(timeout);
    expect(frame?.timestamp.scale, isNull);
    expect(frame?.timestamp.value, 0);
    expect(consumer.info().timescale, isNull);
    // A scaled timestamp disagrees with the scale-less track.
    expect(
      () => track.writeFrame(
        frame: Frame(
          payload: utf8.encode('payload'),
          timestamp: Duration.zero.toTimestamp(),
        ),
      ),
      throwsA(
        isA<ProtocolMoqException>().having(
          (error) => error.details.kind,
          'kind',
          ProtocolKind.timestampMismatch,
        ),
      ),
    );
    track.finish();
    broadcast.close();
  });

  test('a group finishes at its known end', () {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(name: 'ends', info: null);
    Frame at(int key) =>
        Frame(payload: Uint8List(0), timestamp: Timestamp.unscaled(key));
    track.appendGroup(frame: at(10)).finishAt(end: 20);
    // An end below the group's start is refused.
    expect(
      () => track.appendGroup(frame: at(30)).finishAt(end: 25),
      throwsA(isA<MoqException>()),
    );
    track.finish();
    broadcast.close();
  });

  test('an omitted max age is zero and a null one sets none', () {
    final broadcast = BroadcastProducer();
    for (final (i, info) in [null, TrackInfo()].indexed) {
      final omitted = broadcast
          .publishTrack(name: 'omitted$i', info: info)
          .consume(subscription: null)
          .info();
      expect(omitted.maxAge, Duration.zero);
    }
    final unlimited = broadcast
        .publishTrack(name: 'unlimited', info: TrackInfo(maxAge: null))
        .consume(subscription: null)
        .info();
    expect(unlimited.maxAge, isNull);
    broadcast.close();
  });

  test(
    'a refresh reads back as published and an omitted one asks for nothing',
    () {
      final broadcast = BroadcastProducer();
      final refreshed = broadcast
          .publishTrack(
            name: 'refresh',
            info: TrackInfo(
              refresh: TrackRefresh(
                ratio: 2,
                interval: const Duration(milliseconds: 500),
              ),
            ),
          )
          .consume(subscription: null)
          .info()
          .refresh;
      expect(refreshed.ratio, 2);
      expect(refreshed.interval, const Duration(milliseconds: 500));
      final plain = broadcast
          .publishTrack(name: 'plain', info: TrackInfo())
          .consume(subscription: null)
          .info()
          .refresh;
      expect(plain.ratio, isNull);
      expect(plain.interval, isNull);
      broadcast.close();
    },
  );

  test('a subscriber refresh with nothing to send returns at once', () async {
    final broadcast = BroadcastProducer();
    final consumer = broadcast
        .publishTrack(
          name: 'status',
          info: TrackInfo(refresh: TrackRefresh(ratio: 0)),
        )
        .consume(subscription: null);
    // A track with no group has nothing more to send: its first is already asked for.
    await consumer.refresh();
    broadcast.close();
  });

  test('refresh returns once the first subscriber asks for a group', () async {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(
      name: 'status',
      info: TrackInfo(refresh: TrackRefresh(ratio: 0)),
    );
    final demand = track.demand();
    final consumer = track.consume(subscription: null);
    await demand.refresh().timeout(timeout);
    consumer.cancel();
    track.finish();
    broadcast.close();
  });

  test('a default subscription skips superseded groups at once', () {
    for (final subscription in [defaultSubscription(), Subscription()]) {
      expect(subscription.delay.min, isNull);
      expect(subscription.delay.max, Duration.zero);
    }
    final stated = Delay(min: Duration.zero, max: null);
    expect(stated.min, Duration.zero);
    expect(stated.max, isNull);
  });

  test('a negative duration in a raw record is refused', () {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(name: 'negative', info: null);
    expect(
      () => track.consume(
        subscription: Subscription(
          delay: Delay(max: const Duration(microseconds: -1)),
        ),
      ),
      throwsArgumentError,
    );
    broadcast.close();
  });

  test(
    'an ascending subscription reads a cached backlog oldest first',
    () async {
      final broadcast = BroadcastProducer();
      final track = broadcast.publishTrack(
        name: 'backlog',
        info: TrackInfo(maxAge: null, timescale: 1000000),
      );
      for (var ms = 0; ms < 3; ms++) {
        final group = track.appendGroup(
          frame: Frame(
            payload: utf8.encode('x'),
            timestamp: Duration(milliseconds: ms).toTimestamp(),
          ),
        );
        group.finish();
      }

      final consumer = track.consume(
        subscription: Subscription(
          delay: Delay(max: const Duration(seconds: 10)),
          ranges: [Range(start: Timestamp.unscaled(0), order: Order.ascending)],
        ),
      );
      final starts = <int>[];
      for (var i = 0; i < 3; i++) {
        final group = await consumer.recvGroup().timeout(timeout);
        starts.add(group!.start());
      }
      expect(starts, [0, 1000, 2000]);
      broadcast.close();
    },
  );

  test('both sides read the grant their peer gave them', () async {
    const version = ['moq-lite-07'];
    final server = await listen(versions: version);
    final accepted = accept(server);

    final client = await connect(server, versions: version);
    final serverSession = await accepted;

    // Generated records compare by identity, so compare the fields.
    void expectEverything(Grant? grant) {
      expect(grant?.publish, ['']);
      expect(grant?.subscribe, ['']);
      expect(grant?.expires, isNull);
    }

    expectEverything(
      await client
          .grants()
          .updates()
          .firstWhere((g) => g != null)
          .timeout(timeout),
    );
    expectEverything(
      await serverSession
          .grants()
          .updates()
          .firstWhere((g) => g != null)
          .timeout(timeout),
    );
    expect(serverSession.tokens(), isNull);

    // A peer that verifies no tokens of its own refuses another one.
    client.tokens().set(tokens: ['extra']);
    await expectLater(
      client.tokens().answered().timeout(timeout),
      throwsA(isA<UnsupportedMoqException>()),
    );
    expectEverything(client.grants().grant());

    // The client drains first: cancelling the server session would fail its shutdown.
    await client.close();
    // Closing again is the same close, and the session handle is released.
    expect(identical(client.close(), client.close()), isTrue);
    expect(() => client.session.state(), throwsStateError);
    serverSession.cancel(code: 0);
    server.close();
  });

  test(
    'a credential is answered, names a route and a claim, and cancels',
    () async {
      const version = ['moq-lite-07'];
      final server = await listen(versions: version);
      final accepted = accept(server);

      final client = await connect(server, versions: version);
      final serverSession = await accepted;

      expect(() => client.credential(''), throwsA(isA<ConfigMoqException>()));
      final Credential credential = client.credential('extra');
      // The server verifies no tokens of its own, so it refuses this one.
      await expectLater(
        credential.answered().timeout(timeout),
        throwsA(isA<UnsupportedMoqException>()),
      );

      final route = client.route('room/x', options: RouteOptions(hidden: true));
      final claim = client.session.publish().claim(
        prefix: 'live',
        options: RouteOptions(hidden: true),
      );
      route.setAuth(credential: credential);
      claim.setAuth(credential: credential);
      route.setAuth(credential: null);
      claim.setAuth(credential: null);

      credential.cancel();
      await expectLater(
        credential.answered().timeout(timeout),
        throwsA(isA<CancelledMoqException>()),
      );
      expect(
        () => route.setAuth(credential: credential),
        throwsA(isA<CancelledMoqException>()),
      );
      expect(
        () => claim.setAuth(credential: credential),
        throwsA(isA<CancelledMoqException>()),
      );
      route.cancel();
      claim.cancel();

      await client.close();
      serverSession.cancel(code: 0);
      server.close();
    },
  );

  test('an announced identity pins request and follow', () async {
    // moq-lite-06 carries no identity, so the session mints one for the route.
    const version = ['moq-lite-06'];
    final origin = OriginProducer(config: OriginConfig());
    final server = await listen(versions: version, publish: origin);
    final accepted = accept(server);
    final route = origin.route(path: 'live', options: RouteOptions());

    final client = await connect(server, versions: version);
    final serverSession = await accepted;

    final announced = client.announced();
    final present = await nextRoute(announced) as AnnounceEventPresent;
    final minted = present.announce.route.identity;
    expect(minted.isMinted(), isTrue);

    await client.request('live', identity: minted).timeout(timeout);
    final following = client.follow('live', identity: minted);
    expect(await following.available().timeout(timeout), isNotNull);

    // The same text, parsed, names another identity that nothing serves.
    final named = Identity.parse(text: minted.text());
    expect(named.isMinted(), isFalse);
    expect(named, isNot(minted));
    await expectLater(
      client.request('live', identity: named).timeout(timeout),
      throwsA(isA<ProtocolMoqException>()),
    );

    following.cancel();
    announced.cancel();
    await client.close();
    serverSession.cancel(code: 0);
    route.cancel();
    server.close();
  });

  test('connects, announces, subscribes, and delivers a frame', () async {
    final relay = OriginProducer(config: OriginConfig());
    final server = await listen(publish: relay, consume: relay);

    final accepted = accept(server);

    final client = await Moq.connect(
      'https://${server.localAddr}',
      options: ConnectOptions(
        tls: ClientTls(insecure: true),
        bind: '127.0.0.1:0',
      ),
    );
    final serverSession = await accepted;
    expect(client.allocator(), isA<Allocator>());

    final viewers = client.viewers();
    expect(viewers, isA<Viewers>());
    final viewer = viewers.watch(maxBps: 4000000);
    expect(viewer, isA<Viewer>());
    // A slice never exceeds its ceiling, whether or not QUIC has an estimate yet.
    viewer.update(maxBps: 1000000);
    expect(viewer.rate() ?? 0, lessThanOrEqualTo(1000000));
    viewers.setTarget(targetBps: 0);
    viewers.setTarget(targetBps: null);
    // Past what a PROBE target carries: refused.
    expect(
      () => viewers.watch(maxBps: 1 << 53),
      throwsA(isA<OutOfRangeMoqException>()),
    );
    viewer.dispose();

    final announcement = client.announced().updates().firstWhere(
      (event) => event is AnnounceEventPresent,
    );
    final route = relay.route(
      path: 'live',
      options: RouteOptions(hidden: true),
    );
    final track = route.broadcast().publishTrack(
      name: 'events',
      info: TrackInfo(timescale: 1000000),
    );
    route.announce();
    final announced =
        (await announcement.timeout(timeout) as AnnounceEventPresent).announce;
    expect(announced.prefix, 'live');

    final requested = await client.request(announced.prefix).timeout(timeout);
    final consumer = await requested
        .subscribeTrack(name: 'events', subscription: null)
        .timeout(timeout);

    // Routed subscriptions pull their source lazily when the consumer is first read.
    final nextGroup = consumer.nextGroup();
    final demand = track.demand();
    while (!await demand.wantedChanged().timeout(timeout)) {}

    final producer = track.appendGroup(
      frame: Frame(
        payload: utf8.encode('dart round trip'),
        timestamp: Duration.zero.toTimestamp(),
      ),
    );
    producer.finish();

    final group = await nextGroup.timeout(timeout);
    final frame = await group?.readFrame().timeout(timeout);
    expect(frame, isNotNull);
    expect(utf8.decode(frame!.payload), 'dart round trip');

    await client.close();
    serverSession.cancel(code: 0);
    server.close();
  });

  test('Server.listen serves a broadcast to a connected client', () async {
    final origin = OriginProducer(config: OriginConfig());
    final server = await Server.listen(
      options: ListenOptions(
        bind: '127.0.0.1:0',
        tlsGenerate: const ['localhost'],
        versions: const ['moq-lite-07'],
        publish: origin,
      ),
    ).timeout(timeout);
    expect(server.certFingerprints(), isNotEmpty);

    final accepted = () async {
      final request = await server.requests().first.timeout(timeout);
      // The caller's tokens, then the wrapper's, ahead of moq-ffi's, so a
      // server can tell apps and bindings apart.
      expect(request.peerImplementation(), startsWith('my-app/1.0 moq-dart/'));
      return request.accept().timeout(timeout);
    }();

    // A one-shot QUIC-only dial with explicit pacing: every knob reaches the
    // FFI client, and QUIC alone still connects.
    final client = await Moq.connect(
      'https://${server.localAddr}',
      options: ConnectOptions(
        tls: ClientTls(insecure: true, hostName: 'localhost'),
        bind: '127.0.0.1:0',
        versions: const ['moq-lite-07'],
        timeout: Duration(seconds: 5),
        race: Duration.zero,
        resolutionDelay: Duration.zero,
        quic: QuicConfig(
          idleTimeout: Duration(seconds: 5),
          gso: false,
          mtuDiscovery: true,
          congestionControl: CongestionControl.cubic(),
          keylog: false,
        ),
        once: true,
        backoff: Backoff(
          initial: const Duration(milliseconds: 1),
          max: const Duration(milliseconds: 2),
          timeout: const Duration(milliseconds: 3),
        ),
        websocket: WebSocketConfig(enabled: false, delay: Duration.zero),
        implementation: 'my-app/1.0',
      ),
    );
    final serverSession = await accepted;

    final announcement = client.announced().updates().firstWhere(
      (event) => event is AnnounceEventPresent,
    );
    final route = origin.route(
      path: 'live',
      options: RouteOptions(hidden: true),
    );
    final broadcast = route.broadcast();
    final track = broadcast.publishTrack(name: 'events', info: null);
    route.announce();
    final announced =
        (await announcement.timeout(timeout) as AnnounceEventPresent).announce;
    expect(announced.prefix, 'live');

    await client.close();
    serverSession.cancel(code: 0);
    track.finish();
    broadcast.close();
    broadcast.close(); // a second close is a no-op
    route.dispose();
    server.close();
  });

  test('a server without origins isolates its sessions', () async {
    final server = await listen();
    // Connect returns only once the server accepts, so accept alongside it.
    final aliceAccepted = accept(server);
    final alice = await connect(server);
    final aliceRoute = alice.route('alice');
    final aliceSession = await aliceAccepted;
    final aliceListing = aliceSession.consume().announced(
      config: AnnounceConfig(),
    );
    final present = await nextRoute(aliceListing) as AnnounceEventPresent;
    expect(present.announce.prefix, 'alice');

    // A shared origin would list alice first: it sorts first and is already there.
    final bobAccepted = accept(server);
    final bob = await connect(server);
    final bobRoute = bob.route('bob');
    final bobSession = await bobAccepted;
    final bobListing = bobSession.consume().announced(config: AnnounceConfig());
    final first = await nextRoute(bobListing) as AnnounceEventPresent;
    expect(first.announce.prefix, 'bob');

    for (final listing in [aliceListing, bobListing]) {
      listing.cancel();
    }
    aliceRoute.cancel();
    bobRoute.cancel();
    await alice.close();
    await bob.close();
    aliceSession.cancel(code: 0);
    bobSession.cancel(code: 0);
    server.close();
  });

  test('a negative websocket delay is refused before dialing', () {
    expect(
      Moq.connect(
        'https://localhost',
        options: const ConnectOptions(
          websocket: WebSocketConfig(delay: Duration(microseconds: -1)),
        ),
      ),
      throwsArgumentError,
    );
  });

  test('an invalid config fails before dialing', () {
    expect(
      Moq.connect(
        'https://localhost',
        options: const ConnectOptions(versions: ['moq-lite-99']),
      ),
      throwsA(isA<ConfigMoqException>()),
    );
  });

  test(
    'keylog without SSLKEYLOGFILE fails the listen',
    () {
      expect(
        Server.listen(
          options: const ListenOptions(
            bind: '127.0.0.1:0',
            tlsGenerate: ['localhost'],
            keylog: true,
          ),
        ),
        throwsA(isA<ConfigMoqException>()),
      );
    },
    // dart:io cannot unset a variable, so a run that inherits one skips.
    skip: (Platform.environment['SSLKEYLOGFILE'] ?? '').isNotEmpty
        ? 'SSLKEYLOGFILE is set'
        : false,
  );

  test('closing a server releases its port', () async {
    final first = await Server.listen(
      options: const ListenOptions(
        bind: '127.0.0.1:0',
        tlsGenerate: ['localhost'],
      ),
    ).timeout(timeout);
    final addr = first.localAddr;
    first.close();

    // No retry: close() released the listening socket before returning.
    final second = await Server.listen(
      options: ListenOptions(bind: addr, tlsGenerate: ['localhost']),
    ).timeout(timeout);
    expect(second.localAddr, addr);
    second.close();
  });

  test('a finished catalog leaves the broadcast up until closed', () {
    final broadcast = BroadcastProducer();
    final catalog = moq_media.CatalogProducer(broadcast: broadcast);
    broadcast.publishTrack(name: 'status', info: null).finish();
    catalog.finish();
    // Finishing the content leaves the broadcast up until it closes.
    broadcast.consume();
    broadcast.close();
    expect(() => catalog.finish(), throwsA(isA<ClosedMoqException>()));
  });

  test('a broadcast consumer\'s closed() resolves once it closes', () async {
    final broadcast = BroadcastProducer();
    var resolved = false;
    final closed = broadcast.consume().closed().then((_) => resolved = true);
    await Future<void>.delayed(const Duration(milliseconds: 10));
    expect(resolved, isFalse, reason: 'resolved while the broadcast is live');
    broadcast.close();
    await closed.timeout(timeout);
  });

  test('timestamps round-trip exactly at the track scale', () async {
    final broadcast = BroadcastProducer();
    final track = broadcast.publishTrack(
      name: 'video',
      info: TrackInfo(timescale: 90000),
    );
    final consumer = track.consume(subscription: null);
    // A present zero stays present, and one 90 kHz tick reads back as itself
    // rather than the 11 us a microsecond field floors it to.
    for (final value in [0, 1]) {
      track.writeFrame(
        frame: Frame(
          payload: utf8.encode('frame'),
          timestamp: Timestamp(value: value, scale: 90000),
        ),
      );
      final frame = await consumer.readFrame().timeout(timeout);
      expect(frame?.timestamp.value, value);
      expect(frame?.timestamp.scale, 90000);
    }

    for (final invalid in [
      Timestamp(value: 0, scale: 0),
      Timestamp(value: 0, scale: 1 << 62),
      Timestamp(value: 1 << 61, scale: 90000),
    ]) {
      expect(
        () => track.writeFrame(
          frame: Frame(payload: utf8.encode('frame'), timestamp: invalid),
        ),
        throwsA(isA<TimeOverflowMoqException>()),
      );
    }
    track.finish();
    broadcast.close();
  });

  test('timestamps convert to and from Durations', () {
    final exact = const Duration(milliseconds: 20).toTimestamp();
    expect([exact.value, exact.scale], [20000, 1000000]);
    expect(exact.toDuration(), const Duration(milliseconds: 20));
    // 5 ticks at 90 kHz is 55.6 us, and half a microsecond is 0.5: both round down.
    expect(
      Timestamp(value: 5, scale: 90000).toDuration(),
      const Duration(microseconds: 55),
    );
    expect(Timestamp(value: 1, scale: 2000000).toDuration(), Duration.zero);
    expect(
      () => Timestamp(value: (1 << 61) - 1, scale: 1).toDuration(),
      throwsRangeError,
    );
    expect(
      () => const Duration(microseconds: -1).toTimestamp(),
      throwsArgumentError,
    );
    expect(
      () => Timestamp(value: 3, scale: 0).toDuration(),
      throwsArgumentError,
    );
    // A u64 past 2^63 reads as a negative int, and still converts as unsigned.
    expect(() => Timestamp(value: -1, scale: 1).toDuration(), throwsRangeError);
    expect(
      Timestamp(value: 1 << 62, scale: -1).toDuration(),
      const Duration(microseconds: 250000),
    );
    // A scale-less track's key is no time.
    final unscaled = Timestamp.unscaled(3);
    expect([unscaled.value, unscaled.scale], [3, null]);
    expect(unscaled.toDuration, throwsStateError);
  });

  test('a broadcast is reachable only while announced', () async {
    final origin = OriginProducer(config: OriginConfig());
    final route = origin.route(
      path: 'live',
      options: RouteOptions(hidden: true),
    );
    final broadcast = route.broadcast();
    broadcast.publishTrack(name: 'events', info: null);
    final consumer = origin.consume();
    await expectLater(
      consumer.request(path: 'live').timeout(timeout),
      throwsA(anything),
    );

    route.announce();
    final announced = consumer.announced(config: AnnounceConfig());
    final first = await nextRoute(announced);
    expect(first, isA<AnnounceEventPresent>());
    expect((first as AnnounceEventPresent).announce.prefix, 'live');
    expect(first.announce.route.identity, route.identity());

    route.withdraw();
    final retracted = await nextRoute(announced);
    expect(retracted, isA<AnnounceEventAbsent>());
    expect((retracted as AnnounceEventAbsent).announce.prefix, 'live');
    await expectLater(
      consumer.request(path: 'live').timeout(timeout),
      throwsA(anything),
    );

    // Announcing again continues the same stream.
    route.announce();
    final again = await nextRoute(announced) as AnnounceEventPresent;
    expect(again.announce.route.identity, route.identity());
    await consumer.request(path: 'live').timeout(timeout);

    // Disposing the broadcast handle keeps the route; cancelling the route retracts it,
    // and its broadcast lives on.
    broadcast.dispose();
    await consumer.request(path: 'live').timeout(timeout);
    final kept = route.broadcast();
    route.cancel();
    expect(await nextRoute(announced), isA<AnnounceEventAbsent>());
    expect(() => route.announce(), throwsA(isA<CancelledMoqException>()));
    kept.publishTrack(name: 'after', info: null);
    kept.close();
    route.dispose();
    announced.cancel();
    announced.dispose();
  });

  test('closing the broadcast retracts its route', () async {
    final origin = OriginProducer(config: OriginConfig());
    final announced = origin.consume().announced(config: AnnounceConfig());
    final route = origin.route(path: 'live', options: RouteOptions());
    expect(await nextRoute(announced), isA<AnnounceEventPresent>());
    route.broadcast().close();
    expect(await nextRoute(announced), isA<AnnounceEventAbsent>());
    expect(() => route.announce(), throwsA(isA<ClosedMoqException>()));
    route.dispose();
    announced.cancel();
    announced.dispose();
  });

  test('a closed route leaves its replacement alone', () async {
    final origin = OriginProducer(config: OriginConfig());
    final stale = origin.route(path: 'live', options: RouteOptions());
    stale.broadcast().close();

    final replacement = origin.route(path: 'live', options: RouteOptions());
    expect(() => stale.announce(), throwsA(isA<ClosedMoqException>()));
    expect(() => stale.setCost(cost: 1), throwsA(isA<ClosedMoqException>()));
    stale.withdraw();
    await origin.consume().request(path: 'live').timeout(timeout);
    replacement.broadcast().close();
    stale.dispose();
    replacement.dispose();
  });

  test('a new route restarts followers but stays listed', () async {
    final origin = OriginProducer(config: OriginConfig());
    final consumer = origin.consume();
    final announced = consumer.announced(config: AnnounceConfig());
    final following = consumer.follow(path: 'identity');
    final first = origin.route(path: 'identity', options: RouteOptions());

    final present = await nextRoute(announced) as AnnounceEventPresent;
    expect(present.announce.route.identity, first.identity());
    (await following.available().timeout(timeout))!.dispose();

    final camera = Identity.parse(text: 'camera');
    expect(camera.isMinted(), isFalse);
    final second = origin.route(
      path: 'identity',
      options: RouteOptions(identity: StableIdentity(id: camera, epoch: 1)),
    );
    expect(second.identity(), camera);
    (await following.available().timeout(timeout))!.dispose();

    // The takeover was not listed, so the next event is the path going absent, and
    // the absence retracts the identity it listed.
    first.withdraw();
    second.withdraw();
    final absent = await nextRoute(announced) as AnnounceEventAbsent;
    expect(absent.announce.route.identity, first.identity());

    expect(
      () => Identity.parse(text: ''),
      throwsA(isA<InvalidIdentityMoqException>()),
    );
    first.cancel();
    second.cancel();
    first.dispose();
    second.dispose();
    following.cancel();
    following.dispose();
    announced.cancel();
    announced.dispose();
  });

  test(
    'a follower reports the path going offline and the next broadcast',
    () async {
      final origin = OriginProducer(config: OriginConfig());
      final following = origin.consume().follow(path: 'offline');
      final route = origin.route(path: 'offline', options: RouteOptions());
      (await following.available().timeout(timeout))!.dispose();

      route.withdraw();
      expect(await following.available().timeout(timeout), isNull);

      route.announce();
      (await following.available().timeout(timeout))!.dispose();

      route.cancel();
      route.dispose();
      following.cancel();
      following.dispose();
    },
  );

  test('announced lists a prefix and refuses a wildcard', () async {
    final origin = OriginProducer(config: OriginConfig());
    final announced = origin.consume().announced(
      config: AnnounceConfig(prefix: 'room/alice'),
    );
    final other = origin.route(path: 'room/bob/chat', options: RouteOptions());
    final route = origin.route(
      path: 'room/alice/chat',
      options: RouteOptions(),
    );

    final update = await nextRoute(announced) as AnnounceEventPresent;
    expect(update.announce.prefix, 'room/alice/chat');
    expect(
      () =>
          origin.consume().announced(config: AnnounceConfig(prefix: 'room/*')),
      throwsA(isA<InvalidPrefixMoqException>()),
    );
    other.dispose();
    route.dispose();
  });

  test('dynamic serves a request under a prefix', () async {
    final origin = OriginProducer(config: OriginConfig());
    final dynamic = origin.claim(prefix: 'live', options: RouteOptions());
    final pending = origin.consume().request(path: 'live/cam');
    final request = (await dynamic.requested().timeout(timeout))!;
    expect(request.path(), 'live/cam');
    // A hidden job route answers nobody until it announces, under its own identity.
    final served = request.route(options: RouteOptions(hidden: true));
    expect(served.identity(), isNot(dynamic.identity()));
    served.announce();
    await pending.timeout(timeout);
    // Closing the job's broadcast ends its route.
    served.broadcast().close();
    expect(() => served.announce(), throwsA(isA<ClosedMoqException>()));
    dynamic.cancel();
    await expectLater(
      dynamic.requested(),
      throwsA(isA<CancelledMoqException>()),
    );
    dynamic.dispose();
    served.dispose();
  });

  test('JSON tracks take over a raw track', () async {
    final broadcast = BroadcastProducer();
    final producer = moq_json.SnapshotProducer(
      broadcast: broadcast,
      track: broadcast.publishTrack(
        name: 'status',
        info: TrackInfo(timescale: 1000000, compression: Compression.deflate()),
      ),
      config: moq_json.SnapshotConfig(),
    );
    final consumer = moq_json.SnapshotConsumer(
      broadcast: broadcast.consume(),
      name: 'status',
    );

    for (var n = 1; n <= 4; n++) {
      producer.update(
        value: jsonEncode({'n': n}),
        timestamp: Duration(milliseconds: n).toTimestamp(),
      );
    }

    // next() yields every state in order; latest() skips the buffered third.
    moq_json.Value? value = await consumer.next().timeout(timeout);
    expect(jsonDecode(value!.value), {'n': 1});
    expect(value.timestamp.toDuration(), const Duration(milliseconds: 1));
    value = await consumer.next().timeout(timeout);
    expect(jsonDecode(value!.value), {'n': 2});
    value = await consumer.latest().timeout(timeout);
    expect(jsonDecode(value!.value), {'n': 4});
    expect(value.timestamp.toDuration(), const Duration(milliseconds: 4));

    consumer.cancel();
    producer.finish();
    broadcast.close();
  });

  test('native encoders serve a renewal', () async {
    final broadcast = BroadcastProducer();
    final requests = broadcast.requests();
    final catalog = moq_media.CatalogProducer(broadcast: broadcast);

    final mic = moq_audio.ProducerOptions(
      input: moq_audio.EncoderInput(
        format: moq_audio.SampleFormat.f32(),
        sampleRate: 48000,
        channels: 1,
      ),
      output: moq_audio.EncoderOutput(codec: moq_audio.Codec.opus()),
    );
    final (micRequest, micSubscribe) = await requested(
      broadcast,
      requests,
      'mic',
    );
    final audio = moq_audio.Producer.requested(
      catalog: catalog,
      request: micRequest,
      options: mic,
    );
    var late = await micSubscribe;
    audio.dispose();
    var request = (await requests.requestedTrack().timeout(timeout))!;
    expect(request.name(), 'mic');
    final served = moq_audio.Producer.requested(
      catalog: catalog,
      request: request,
      options: mic,
    );
    for (var i = 0; i < 3; i++) {
      served.write(
        frame: moq_audio.Frame(
          timestamp: Timestamp(value: i * 20000, scale: 1000000),
          data: Uint8List(960 * 4),
        ),
      );
    }
    expect(await late.readFrame().timeout(timeout), isNotNull);
    late.cancel();

    final camera = moq_video.ProducerOptions(
      input: moq_video.EncoderInput(
        format: moq_video.PixelFormat.rgba(),
        width: 320,
        height: 240,
        framerate: moq_video.FrameRate(numerator: 30, denominator: 1),
      ),
      output: moq_video.EncoderOutput(
        codec: moq_video.Codec.h264(),
        backend: moq_video.Software(),
      ),
    );
    final (cameraRequest, cameraSubscribe) = await requested(
      broadcast,
      requests,
      'camera',
    );
    final video = await moq_video.Producer.requested(
      catalog: catalog,
      request: cameraRequest,
      options: camera,
    );
    late = await cameraSubscribe;
    video.dispose();
    request = (await requests.requestedTrack().timeout(timeout))!;
    expect(request.name(), 'camera');
    final next = await moq_video.Producer.requested(
      catalog: catalog,
      request: request,
      options: camera,
    );
    await next.write(
      frame: moq_video.Frame(
        timestamp: Timestamp(value: 0, scale: 1000000),
        data: Uint8List(320 * 240 * 4)..fillRange(0, 320 * 240 * 4, 0x80),
      ),
    );
    await next.finish();
    expect(await late.readFrame().timeout(timeout), isNotNull);
    late.cancel();
    requests.cancel();
    broadcast.close();
  });

  test('JSON release serves a reader of a requested track', () async {
    final broadcast = BroadcastProducer();
    final requests = broadcast.requests();
    final info = MoqTrackInfo(timescale: 1000000, refresh: MoqTrackRefresh());
    final (served, subscribe) = await requested(broadcast, requests, 'events');
    final producer = moq_json.StreamProducer(
      broadcast: broadcast,
      track: served.accept(info: info),
    );
    final late = moq_json.StreamConsumer(track: await subscribe);
    producer.dispose();

    final request = (await requests.requestedTrack().timeout(timeout))!;
    expect(request.name(), 'events');
    final next = moq_json.StreamProducer(
      broadcast: broadcast,
      track: request.accept(info: info),
    );
    next.append(
      value: jsonEncode('served again'),
      timestamp: Duration.zero.toTimestamp(),
    );
    final record = await late.next().timeout(timeout);
    expect(jsonDecode(record!.value), 'served again');
    late.cancel();
    requests.cancel();
    broadcast.close();
  });

  test('JSON window yields pushes and pops in order', () async {
    final broadcast = BroadcastProducer();
    final producer = moq_json.WindowProducer(
      track: broadcast.publishTrack(
        name: 'log',
        info: TrackInfo(timescale: 1000000, compression: Compression.deflate()),
      ),
      config: moq_json.WindowConfig(),
    );
    final track = await broadcast
        .consume()
        .subscribeTrack(name: 'log', subscription: null)
        .timeout(timeout);
    final consumer = moq_json.WindowConsumer(track: track);

    for (var n = 0; n < 3; n++) {
      producer.push(
        value: jsonEncode({'n': n}),
        timestamp: Duration(milliseconds: n).toTimestamp(),
      );
    }
    producer.pop(
      count: 2,
      timestamp: const Duration(milliseconds: 3).toTimestamp(),
    );

    for (var n = 0; n < 3; n++) {
      final timed = await consumer.next().timeout(timeout);
      final push = timed!.event as moq_json.WindowEventPush;
      expect(push.index, n);
      expect(jsonDecode(push.value), {'n': n});
      expect(timed.timestamp.toDuration(), Duration(milliseconds: n));
    }
    final timed = await consumer.next().timeout(timeout);
    final pop = timed!.event as moq_json.WindowEventPop;
    expect([pop.start, pop.end], [0, 2]);
    expect(timed.timestamp.toDuration(), const Duration(milliseconds: 3));

    // The cut's new group restates record 2, which this reader already has.
    producer.cut();
    producer.push(
      value: jsonEncode({'n': 3}),
      timestamp: const Duration(milliseconds: 4).toTimestamp(),
    );
    final pushed = await consumer.next().timeout(timeout);
    final push = pushed!.event as moq_json.WindowEventPush;
    expect(push.index, 3);
    expect(pushed.timestamp.toDuration(), const Duration(milliseconds: 4));

    producer.finish();
    expect(await consumer.next().timeout(timeout), isNull);
    broadcast.close();
  });

  test('decoded video frame owns its picture', () async {
    final broadcast = BroadcastProducer();
    final video = await moq_video.Producer.open(
      catalog: moq_media.CatalogProducer(broadcast: broadcast),
      options: moq_video.ProducerOptions(
        input: moq_video.EncoderInput(
          format: moq_video.PixelFormat.rgba(),
          width: 320,
          height: 240,
          framerate: moq_video.FrameRate(numerator: 30000, denominator: 1001),
        ),
        output: moq_video.EncoderOutput(
          codec: moq_video.Codec.h264(),
          backend: moq_video.Software(),
        ),
        track: 'camera',
      ),
    );

    // Seed the track so a subscriber joining below lands on encoded media.
    final rgba = Uint8List(320 * 240 * 4)..fillRange(0, 320 * 240 * 4, 0x80);
    await video.cut();
    for (var i = 0; i < 10; i++) {
      await video.write(
        frame: moq_video.Frame(
          timestamp: Timestamp(value: i * 3003, scale: 90000),
          data: rgba,
        ),
      );
    }

    final consumer = broadcast.consume();
    final catalogs = await moq_media.CatalogConsumer.subscribe(
      broadcast: consumer,
      delay: Duration.zero,
    );
    final catalog = await catalogs.next().timeout(timeout);
    final decoder = await moq_video.Consumer.subscribe(
      broadcast: consumer,
      config: moq_video.TrackConfig(
        id: 'camera',
        rendition: catalog!.video['camera']!,
        output: moq_video.DecoderOutput(
          delay: Delay(max: null),
          backend: moq_video.Software(),
        ),
      ),
    ).timeout(timeout);

    // Keep the encoder fed so the decoder sees frames after it joined.
    for (var i = 10; i < 40; i++) {
      await video.write(
        frame: moq_video.Frame(
          timestamp: Timestamp(value: i * 3003, scale: 90000),
          data: rgba,
        ),
      );
    }

    final read = await decoder.next().timeout(timeout);
    final frame = (read as moq_video.ReadFrame).frame;
    // The frame outlives its consumer's cancellation.
    decoder.cancel();
    final pixels = frame.width() * frame.height();
    expect(
      frame.pixels(format: moq_video.PixelFormat.i420()).length,
      pixels * 3 ~/ 2,
    );
    final packed = frame.pixels(format: moq_video.PixelFormat.rgba());
    expect(packed.length, pixels * 4);
    for (var i = 3; i < packed.length; i += 4) {
      expect(packed[i], 0xFF);
    }
    expect(frame.surface(), isNull);
    // Closing releases the picture before the handle goes.
    frame.close();
    frame.close();
    expect(
      () => frame.pixels(format: moq_video.PixelFormat.rgba()),
      throwsA(isA<ClosedMoqException>()),
    );
    expect(frame.surface, throwsA(isA<ClosedMoqException>()));
    frame.dispose();

    await video.finish();
    catalogs.cancel();
    broadcast.close();
  });

  // A failed call carries its retry verdict and shutdown flag: a write after the finish finds
  // the producer closed.
  test('a video write after its finish is closed', () async {
    final broadcast = BroadcastProducer();
    final video = await moq_video.Producer.open(
      catalog: moq_media.CatalogProducer(broadcast: broadcast),
      options: moq_video.ProducerOptions(
        input: moq_video.EncoderInput(
          format: moq_video.PixelFormat.rgba(),
          width: 320,
          height: 240,
          framerate: moq_video.FrameRate(numerator: 30, denominator: 1),
        ),
        output: moq_video.EncoderOutput(
          codec: moq_video.Codec.h264(),
          backend: moq_video.Software(),
        ),
        track: 'camera',
      ),
    );
    moq_video.Frame picture(int i) => moq_video.Frame(
      timestamp: Timestamp(value: i, scale: 30),
      data: Uint8List(320 * 240 * 4),
    );

    await video.write(frame: picture(0));
    await video.finish();
    await expectLater(
      video.write(frame: picture(1)),
      throwsA(
        isA<ClosedMoqException>()
            .having((error) => error.retry, 'retry', Retry.same)
            .having((error) => error.isShutdown, 'isShutdown', isTrue),
      ),
    );
    broadcast.close();
  });

  // A fixed playout delay is reported back as is, and an estimated one moves as frames are read.
  test('audio consumer reports its playout delay', () async {
    final broadcast = BroadcastProducer();
    final audio = moq_audio.Producer(
      catalog: moq_media.CatalogProducer(broadcast: broadcast),
      options: moq_audio.ProducerOptions(
        input: moq_audio.EncoderInput(
          format: moq_audio.SampleFormat.f32(),
          sampleRate: 48000,
          channels: 1,
        ),
        output: moq_audio.EncoderOutput(codec: moq_audio.Codec.opus()),
        track: 'mic',
      ),
    );

    final consumer = broadcast.consume();
    final catalogs = await moq_media.CatalogConsumer.subscribe(
      broadcast: consumer,
      delay: Duration.zero,
    );
    final rendition = (await catalogs.next().timeout(timeout))!.audio['mic']!;

    // No max delay: a zero one skips a group once its successor is a warmup old by the
    // native wall clock, so a read that starts late under load never returns.
    final fixedOutput = moq_audio.DecoderOutput(
      format: moq_audio.SampleFormat.f32(),
      delay: Delay(min: Duration(milliseconds: 80), max: null),
      estimate: false,
    );
    final fixed = await moq_audio.Consumer.subscribe(
      broadcast: consumer,
      config: moq_audio.TrackConfig(
        id: 'mic',
        rendition: rendition,
        output: fixedOutput,
      ),
    ).timeout(timeout);
    final estimated = await moq_audio.Consumer.subscribe(
      broadcast: consumer,
      config: moq_audio.TrackConfig(
        id: 'mic',
        rendition: rendition,
        output: moq_audio.DecoderOutput(
          format: moq_audio.SampleFormat.f32(),
          delay: Delay(max: null),
        ),
      ),
    ).timeout(timeout);
    expect(fixed.delay(), const Duration(milliseconds: 80));
    final initial = estimated.delay();

    // Two 20 ms Opus frames of silence at 48 kHz mono.
    for (var i = 0; i < 2; i++) {
      audio.write(
        frame: moq_audio.Frame(
          timestamp: Duration(milliseconds: i * 20).toTimestamp(),
          data: Uint8List(960 * 4),
        ),
      );
    }
    expect(await fixed.next().timeout(timeout), isA<moq_audio.ReadFrame>());
    expect(await estimated.next().timeout(timeout), isA<moq_audio.ReadFrame>());

    expect(fixed.delay(), const Duration(milliseconds: 80));
    expect(estimated.delay(), isNot(initial));

    fixed.cancel();
    estimated.cancel();
    audio.finish();
    catalogs.cancel();
    broadcast.close();
  });

  test('audio producer encodes opus', () {
    final broadcast = BroadcastProducer();
    final producer = moq_audio.Producer(
      catalog: moq_media.CatalogProducer(broadcast: broadcast),
      options: moq_audio.ProducerOptions(
        input: moq_audio.EncoderInput(
          format: moq_audio.SampleFormat.f32(),
          sampleRate: 48000,
          channels: 1,
        ),
        output: moq_audio.EncoderOutput(
          codec: moq_audio.Codec.opus(),
          frameDuration: const Duration(milliseconds: 10),
        ),
        track: 'mic',
      ),
    );
    producer.write(
      frame: moq_audio.Frame(
        timestamp: Duration.zero.toTimestamp(),
        data: Uint8List(960 * 4),
      ),
    );
    expect(producer.demand().name(), 'mic');
    producer.finish();
    broadcast.close();
  });
}
