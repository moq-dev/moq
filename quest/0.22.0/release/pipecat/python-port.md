# [M] Port Pipecat Python MOQTransport to moq-rs 0.22.x

## Goal

A clean `moq/0.22` branch on `kixelated/pipecat` (based on upstream
`pipecat-ai/pipecat` `main`) runs `MOQTransport` on published `moq-rs`
`0.22.x` (`moq-rs~=0.22.1`), passes Pipecat's existing MoQ unit suites, and
passes new real-`moq-rs` (no-mock) serve-mode and client-mode integration
tests proving audio encode/decode, barge-in cuts, compressed RTVI transcript
streams, auth refusal, and clean teardown.

Done when the `moq/0.22` branch is pushed to `kixelated/pipecat` with all
checks green (do not open an upstream PR on `pipecat-ai/pipecat` until
[e2e-validation.md](/quest/0.22.0/release/pipecat/e2e-validation.md)
completes paired browser validation). Delete this quest once the branch is
ready and verified.

## Plan

Follow `origin/release:py/moq-rs/MIGRATE.md` strictly against the published
`0.22.1` wheel (`moq-ffi ~= 0.22.0`), not unreleased `main` (`0.23`). Keep
the diff strictly scoped to the `0.22.x` migration and tests for easy
upstream review.

1. **Dependencies (`pyproject.toml`):**
   - Bump `moq = [ "moq-rs~=0.22.1", "cryptography>=45.0.0" ]` (Python
     `>=3.11` is already required by `pipecat-ai/pipecat`).

2. **Transport port (`src/pipecat/transports/moq/transport.py`):**
   - **Submodules & format constructors:** migrate `moq.Audio*` to
     `moq.audio.*` (`SampleFormat.s16()`, `Codec.opus()`), `moq.JsonStream*`
     to `moq.json.Stream*`, and catalog calls to `moq.media.CatalogProducer`
     / `moq.media.CatalogConsumer`.
   - **Route ownership:** replace `origin.create_broadcast(path)` +
     `broadcast.announce()` with `route = origin.route(path, hidden=True)`,
     use `route.broadcast`, and call `route.announce()`. **Store
     `self._publish_route` on `MOQTransportClient`** (and replace it in
     `_rebuild_publish_side`) so GC never withdraws the broadcast.
   - **Client & Server config:** update `moq.Client` to
     `tls=moq.ClientTls(insecure=not verify_ssl, cert=..., key=..., roots=..., fingerprints=...)`,
     `once=True` (was `reconnect=False`), and `consume=` (was `subscribe=`);
     update `moq.Server` to `consume=` (was `subscribe=`).
   - **Outbound audio:** create `moq.audio.Producer(moq.media.CatalogProducer(broadcast), moq.audio.EncoderInput(...), moq.audio.EncoderOutput(..., frame_duration=timedelta(milliseconds=...)), track=...)`,
     replace `reset_epoch()` with `reanchor()`, and stamp frames with
     `moq.audio.Frame(timestamp=moq.Timestamp(value=self._publish_pts_us, scale=1_000_000), data=audio)`.
   - **Inbound audio:** subscribe via
     `await moq.media.CatalogConsumer.subscribe(peer_broadcast)` and
     `await moq.audio.Consumer.subscribe(peer_broadcast, track_name, audio, moq.audio.DecoderOutput(..., delay=moq.Delay(max=timedelta(milliseconds=...))))`.
     Filter `moq.audio.Read` items with `isinstance(item, moq.audio.Frame)`
     so `Gap`, `End`, and `Unknown` items never raise `AttributeError` on
     `.data` (and verify whether `channels=1` native remix works cleanly vs
     keeping the mono downmix fallback).
   - **RTVI transcript stream:** publish with
     `broadcast.publish_track(name, moq.TrackInfo(timescale=1_000, compression=moq.Compression.deflate()))`
     wrapped by `moq.json.StreamProducer(broadcast, track)` and
     `append(record, catalog.now())`. Consume with
     `moq.json.StreamConsumer(await peer_broadcast.subscribe_track(name))`
     and unwrap `timed.value` (`moq.json.Timed`).
   - **Discovery & errors:** replace `consumer.announced_broadcast(path)`
     with `consumer.follow(path)` and handle `None` from `available()` when a
     path goes offline. Drop removed `moq.ProtocolKind.SESSION_CLOSED` and
     `KEY_VALUE_FORMATTING` references; handle `moq.Error.Closed`,
     `NotFound`, `Dropped`, and `Unauthorized` alongside `moq.is_shutdown`,
     `moq.is_auth`, and `moq.retry`. Re-check whether
     `_install_moq_task_exception_filter` is still needed now that
     `moq.Server.serve()` reaps session task exceptions.

3. **Verification (mocks + real `moq-rs` `0.22.1`):**
   - Update `tests/moq_transport_helpers.py` and `tests/test_moq_transport.py`
     to match `0.22.x` signatures and run `pytest tests/test_moq_transport.py tests/test_runner_default_transport_params.py tests/test_runner_run.py`.
   - Because `test_moq_transport.py` runs entirely on `FakeMoq`, add a real
     `moq-rs` integration test (no mocks) covering:
     1. Serve mode (`MOQParams(serve=True)` + real `moq.Client` peer, zero
        external binaries so it runs directly in standard Pipecat CI): Opus
        audio encode/decode round-trip, interruption `cut_audio()` /
        `reanchor()`, compressed RTVI transcript stream round-trip and
        replay dedupe, and clean `session-ending` shutdown with no
        unretrieved-task warnings.
     2. Client mode against a local `moq-relay` `0.22.x`:
        auth refusal (`401`/`403`/expired JWT → `AUTHENTICATION` /
        `AUTHORIZATION` with no retry loop) and relay kill/restart redial
        within `connection_timeout`.
   - Include a negative control verifying a `Gap`/`End` read on
     `moq.audio.Consumer` does not crash audio forwarding and that releasing
     the `Route` handle withdraws the broadcast (proving retention is tested).

Public API: none. Wire: none (in `moq-dev/moq`).

## Related

- [Adopt MoQ 0.22.x in Pipecat](/quest/0.22.0/release/pipecat/README.md) -
  parent epic and wire decisions
- [Port @pipecat-ai/moq-transport to @moq/* 0.22.x](/quest/0.22.0/release/pipecat/js-port.md) -
  parallel browser-side port
