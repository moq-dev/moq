import 'dart:convert';
import 'dart:typed_data';

import 'package:moq_ffi/moq_ffi.dart';
import 'package:test/test.dart';

void main() {
  test('destroyed object arguments are refused before native calls', () {
    final broadcast = MoqBroadcastProducer();
    broadcast.dispose();

    expect(
      () => MoqMediaCatalogProducer(broadcast: broadcast),
      throwsStateError,
    );
  });

  test('a group abort reaches a reader as a stream cancel', () async {
    final track = MoqBroadcastProducer().publishTrack(
      name: 'errors',
      info: null,
    );
    final consumer = track.consume(subscription: null);
    final producer = track.appendGroup(
      frame: MoqFrame(
        payload: Uint8List(0),
        timestamp: MoqTimestamp(value: 0, scale: null),
      ),
    );
    final group = await consumer.nextGroup();
    producer.abort();
    await expectLater(
      group!.readFrame(),
      throwsA(
        isA<ProtocolMoqException>().having(
          (error) => error.details,
          'protocol details',
          isA<MoqProtocolException>()
              .having((details) => details.scope, 'scope', MoqErrorScope.stream)
              .having((details) => details.code, 'code', 1)
              .having(
                (details) => details.kind,
                'kind',
                MoqProtocolKind.cancel,
              ),
        ),
      ),
    );
  });

  test('an exception prints the Rust error message', () {
    expect(ClosedMoqException().toString(), 'closed');
    expect(TransportMoqException('reset').toString(), 'transport: reset');
  });

  test('raw track round trips a frame', () async {
    final broadcast = MoqBroadcastProducer();
    final track = broadcast.publishTrack(
      name: 'events',
      info: MoqTrackInfo(timescale: 1000000, refresh: MoqTrackRefresh()),
    );
    final consumer = track.consume(subscription: null);
    final nextGroup = consumer.nextGroup();

    final producer = track.appendGroup(
      frame: MoqFrame(
        payload: utf8.encode('dart'),
        timestamp: MoqTimestamp(value: 0, scale: 1000000),
      ),
    );
    producer.finish();

    final group = await nextGroup;
    final frame = await group?.readFrame();
    expect(frame, isNotNull);
    expect(utf8.decode(frame!.payload), 'dart');
  });
}
