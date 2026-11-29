# moq

**Experimental:** the API may change in any release, and nobody has run it on iOS or in a Flutter application yet.

Idiomatic Dart and Flutter bindings for Media over QUIC.

```dart
import 'package:moq/moq.dart';

final connection = await Moq.connect('https://relay.example.com');
final announced = connection.announced(
  options: const AnnounceOptions(prefix: 'live'),
);
await for (final event in announced.updates()) {
  // The listing reports each path once while it stays present, even as its
  // publisher restarts; `connection.follow(path)` hands out each new run, or
  // null once it goes offline.
  switch (event) {
    case AnnounceEventPresent(:final announce):
      // Prefix stays origin-relative: every path at or beneath `live`.
      print(announce.prefix);
    case AnnounceEventAbsent():
  }
}
```

To serve instead of connect, `Server.listen` binds a socket and streams the
sessions that arrive. Each session gets its own origins unless you pass one, so
serve broadcasts from an explicit `publish` origin:

```dart
final origin = OriginProducer(config: OriginConfig());
final server = await Server.listen(
  options: ListenOptions(
    bind: '127.0.0.1:4443',
    tlsGenerate: const ['localhost'],
    publish: origin,
  ),
);
// Hold the route: disposing it retracts it.
final route = origin.route(path: 'live', options: RouteOptions());
await for (final request in server.requests()) {
  final session = await request.accept();
  print(session.state().connects);
}
route.dispose(); // retracts the route
```

The package uses `Future` for asynchronous operations and `Stream` for
announcements, and `connect` / `listen` take an options struct like Rust does.
Types are spelled without the `Moq` prefix (`Session`, `BroadcastProducer`,
`Backoff`). Spans cross as a `Duration` (`stats.rtt`), and media times as an
exact `Timestamp` with `toDuration()`; a track without a timescale has no
time, so its frames carry `Timestamp.unscaled(groupKey)` instead (a datagram,
its sequence). This package exports only the generated types its API names;
depend on `moq_ffi` directly for the rest of the raw bindings.

Flutter Web is not supported. Browser applications should use the TypeScript
packages under `@moq/*`.
