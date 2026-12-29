"""Server tests for end-to-end Server + Client over loopback with TLS."""

import asyncio
import struct
from datetime import timedelta
from typing import Any, cast

import moq
import moq_ffi
import pytest


async def routes(announced: moq.AnnounceConsumer):
    """Yield each route that makes its path present, skipping absences."""
    async for event in announced:
        if isinstance(event, moq.AnnounceEventPresent):
            yield event.announce


def opus_head() -> bytes:
    return (
        b"OpusHead"
        + bytes([1, 2])
        + struct.pack("<H", 0)
        + struct.pack("<I", 48000)
        + struct.pack("<H", 0)
        + bytes([0])
    )


async def wait_phase(session: moq.Session, phase: type) -> moq.ConnectionState:
    state = session.state()
    while not isinstance(state.phase, phase):
        state = await asyncio.wait_for(session.state_changed(state.revision), timeout=10)
    return state


async def test_server_client_roundtrip():
    """Server publishes a broadcast; a client connects and receives a frame."""
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:0",
        versions=["moq-lite-07"],
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        # Publish a broadcast on the server side.
        published = origin.route("hello", hidden=True)
        broadcast = published.broadcast
        media = moq.media.TrackProducer.audio(
            broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
        )
        published.announce()

        # Auto-accept incoming sessions in the background so the handshake
        # completes from the server side. Hold references so the sessions
        # outlive the test.
        sessions: list = []
        implementations: list = []

        async def accept_loop() -> None:
            async for request in server:
                implementations.append(request.peer_implementation)
                sessions.append(await request.accept())

        accept_task = asyncio.create_task(accept_loop())

        try:
            # Connect a client and consume the broadcast.
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
                versions=["moq-lite-07"],
                implementation="test-app/1.0",
            ) as client:
                async for announcement in routes(client.announced()):
                    assert announcement.prefix == "hello"

                    broadcast_consumer = await client.request(announcement.prefix)
                    catalog = await moq.media.catalog(broadcast_consumer)
                    track_name, audio = next(iter(catalog.audio.items()))
                    assert audio.codec == "opus"

                    media_consumer = await moq.media.TrackConsumer.subscribe(broadcast_consumer, track_name, audio)

                    payload = b"hello over the wire"
                    media.write_frame(payload, moq.Timestamp(1_000_000, 1_000_000))

                    async for frame in media_consumer:
                        assert isinstance(frame, moq.media.MediaFrame)
                        assert frame.payload == payload
                        assert frame.timestamp == moq.Timestamp(1_000_000, 1_000_000)
                        break

                    break

            # The caller's tokens, then the wrapper's ahead of moq-ffi's, so a server can tell
            # applications and bindings apart.
            assert implementations[0].startswith("test-app/1.0 moq-py/")
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass
            media.finish()
            broadcast.close()


async def test_client_reconnects_and_resumes_announcements():
    """#2609: the client rides out a transport drop on its own. A broadcast
    published only after the server kills the first session still reaches the
    client's announcements; the old one-shot session stalled silently forever."""
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:0",
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        sessions: list = []
        accepted = asyncio.Event()
        # Gate the redial. status() reports the current status rather than every
        # edge, so if the reconnect landed before we asked, CONNECTED -> CONNECTED
        # is coalesced away and the wait below would block until its timeout.
        regate = asyncio.Event()

        async def accept_loop() -> None:
            async for request in server:
                if sessions:
                    await regate.wait()
                sessions.append(await request.accept())
                accepted.set()

        accept_task = asyncio.create_task(accept_loop())

        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
                # Fast retries so the test doesn't wait out the default backoff.
                mode=moq.ReconnectMode.REDIAL(
                    backoff=moq.Backoff(
                        initial=timedelta(milliseconds=50),
                        multiplier=2,
                        max=timedelta(milliseconds=200),
                        timeout=None,
                    )
                ),
            ) as client:
                session = client.session
                assert session is not None
                # Entering returned once the relay accepted the session, so the drop below redials.
                state = session.state()
                assert isinstance(state.phase, moq.ConnectionPhase.CONNECTED)
                assert state.connects == 1
                assert session.transport == moq.Transport.WEB_TRANSPORT
                assert session.stats().version is not None

                # Kill the transport under the client, like a relay restart.
                await asyncio.wait_for(accepted.wait(), timeout=10)
                assert sessions[0].transport == moq.Transport.WEB_TRANSPORT
                sessions[0].cancel(0)

                # Nothing accepts the redial until the gate opens, so DISCONNECTED
                # is still the current status when we ask for it.
                state = await wait_phase(session, moq.ConnectionPhase.DISCONNECTED)
                # The drop's reason is recorded before the status moves.
                assert isinstance(state.phase, moq.ConnectionPhase.DISCONNECTED)
                assert state.phase.failure is not None
                assert session.stats().version is None
                assert session.transport is None

                # The client redials on its own; the accept loop serves it.
                regate.set()
                state = await wait_phase(session, moq.ConnectionPhase.CONNECTED)
                assert state.connects == 2
                assert session.transport == moq.Transport.WEB_TRANSPORT

                # A broadcast published only after the reconnect still arrives.
                published = origin.route("after-reconnect")
                broadcast = published.broadcast
                async for announcement in routes(client.announced()):
                    assert announcement.prefix == "after-reconnect"
                    break
                broadcast.close()
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass


async def test_failing_first_dial_fails_enter():
    """A first dial that reaches no session fails entering the client rather than retrying."""
    import socket

    # A socket that never answers holds the port, so the dial times out.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as silent:
        silent.bind(("127.0.0.1", 0))
        host, port = silent.getsockname()
        client = moq.Client(
            f"https://{host}:{port}",
            tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
            bind="127.0.0.1:0",
            timeout=timedelta(milliseconds=100),
            websocket=moq.WebSocketConfig.DISABLED(),
        )
        with pytest.raises(moq.Error.Connect):
            async with client:
                pass
        assert client.session is None

    # No transport dials this scheme, so dialing again never works.
    client = moq.Client("gopher://127.0.0.1:1")
    with pytest.raises(moq.Error.Refused):
        async with client:
            pass


async def test_viewers_watch_update_and_target():
    """Viewers are wired through the session; the moq-ffi tests cover how the estimate divides."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        serve_task = asyncio.create_task(server.serve())
        try:
            # The body closes with code 0, so the clean exit's drain reports that clean close.
            with pytest.raises(moq.Error.Closed):
                async with moq.Client(
                    f"https://{server.local_addr}",
                    tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                    bind="127.0.0.1:0",
                    mode=moq.ReconnectMode.ONCE(),
                ) as client:
                    session = client.session
                    assert session is not None
                    viewers = session.viewers()
                    viewer = viewers.watch(1_000_000)
                    # Whether QUIC has a receive estimate yet varies, but a slice never exceeds its ceiling.
                    assert (viewer.rate() or 0) <= 1_000_000
                    viewer.update(500_000)
                    assert (viewer.rate() or 0) <= 500_000
                    viewers.set_target(0)
                    viewers.set_target(None)
                    viewer.cancel()
                    assert viewer.rate() is None
                    with pytest.raises(moq.Error.Cancelled):
                        viewer.update(1)
                    # Past what a PROBE target carries: refused.
                    with pytest.raises(moq.Error.OutOfRange):
                        viewers.watch(2**53)
                    with pytest.raises(moq.Error.OutOfRange):
                        viewers.set_target(2**53)
                    session.cancel(0)
        finally:
            serve_task.cancel()
            try:
                await serve_task
            except asyncio.CancelledError:
                pass


async def test_server_close_releases_port():
    """Exiting the context manager releases the listening socket before it
    returns, so the same address binds again with no retry."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        addr = server.local_addr

    # No retry: __aexit__ closed the socket, so this binds on the first try.
    async with await moq.Server.listen(addr, tls=moq.ServerTls.GENERATE(["localhost"])) as rebound:
        assert rebound.local_addr == addr


@pytest.mark.parametrize("fail_during_handshake", [True, False])
async def test_serve_reaps_session_tasks(monkeypatch, fail_during_handshake):
    started = asyncio.Event()
    stopped = asyncio.Event()

    class Request:
        def __init__(self, fails: bool):
            self.fails = fails

        async def accept(self):
            if self.fails and fail_during_handshake:
                raise RuntimeError("handshake failed")
            return self

        async def closed(self):
            if self.fails:
                raise RuntimeError("session failed")
            started.set()
            try:
                await asyncio.Future()
            finally:
                stopped.set()

    async def requests(_server):
        yield Request(fails=True)
        yield Request(fails=False)
        # Keep accepting until the second task is running and needs cancellation.
        await started.wait()

    errors: list[dict[str, object]] = []
    monkeypatch.setattr(asyncio.get_running_loop(), "call_exception_handler", errors.append)
    monkeypatch.setattr(moq.Server, "__aiter__", requests)

    server = await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]))
    try:
        await server.serve()
    finally:
        server.close()

    assert stopped.is_set(), "serve returned before its cancelled session task finished"
    assert not errors


async def test_nested_enter_is_refused():
    """Entering a server or client that is already entered raises, leaving the outer context live."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        with pytest.raises(RuntimeError, match="already entered"):
            async with server:
                pass
        assert server.cert_fingerprints()

        async def accept_one() -> moq.Session:
            async for request in server:
                return await request.accept()
            raise AssertionError("server closed before a request")

        accept = asyncio.create_task(accept_one())
        async with moq.Client(
            f"https://{server.local_addr}",
            tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
            bind="127.0.0.1:0",
            mode=moq.ReconnectMode.ONCE(),
        ) as client:
            peer = await asyncio.wait_for(accept, timeout=10)
            session = client.session
            with pytest.raises(RuntimeError, match="already entered"):
                async with client:
                    pass
            assert client.session is session
        assert client.session is None
        peer.cancel(0)


async def test_server_request_close():
    """Connect raises an auth error when the server rejects its request as unauthorized."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:

        async def reject_loop() -> None:
            async for request in server:
                await request.reject_unauthorized()

        reject_task = asyncio.create_task(reject_loop())
        try:
            client = moq_ffi.MoqClient(
                moq_ffi.MoqClientConfig(
                    bind="127.0.0.1:0",
                    tls=moq_ffi.MoqClientTls(trust=moq.ClientTrust.INSECURE()),
                    websocket=moq.WebSocketConfig.ENABLED(),
                    timeout=cast(Any, moq_ffi.MoqBound.DEFAULT()),
                    quic=moq_ffi.MoqQuicConfig(idle_timeout=cast(Any, moq_ffi.MoqBound.DEFAULT())),
                    origins=cast(Any, moq_ffi.MoqSessionOrigins.SEPARATE()),
                    mode=cast(Any, moq_ffi.MoqReconnectMode.ONCE()),
                )
            )
            # The refusal fails the connect itself.
            with pytest.raises(moq_ffi.MoqError) as refused:  # type: ignore[arg-type]
                await asyncio.wait_for(client.connect(f"https://{server.local_addr}"), timeout=5.0)
            assert moq.is_auth(refused.value)
        finally:
            reject_task.cancel()
            try:
                await reject_task
            except asyncio.CancelledError:
                pass


async def test_client_websocket_fallback_options():
    """The fallback knobs reach the native client, and QUIC alone still connects."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        sessions: list = []

        async def accept_loop() -> None:
            async for request in server:
                sessions.append(await request.accept())

        accept_task = asyncio.create_task(accept_loop())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
                websocket=moq.WebSocketConfig.DISABLED(),
            ) as client:
                assert client.session is not None
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass

    # A negative duration fails on enter, where the native client is built.
    with pytest.raises(ValueError):
        async with moq.Client(
            "https://localhost", websocket=moq.WebSocketConfig.ENABLED(delay=timedelta(milliseconds=-1))
        ):
            pass


async def test_client_connection_knobs():
    """Every connection knob reaches the native client, and the dial still connects."""
    assert moq.versions()
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        sessions: list = []

        async def accept_loop() -> None:
            async for request in server:
                sessions.append(await request.accept())

        accept_task = asyncio.create_task(accept_loop())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(
                    trust=moq.ClientTrust.FINGERPRINTS(server.cert_fingerprints()), host_name="localhost"
                ),
                bind="127.0.0.1:0",
                versions=moq.versions(),
                timeout=timedelta(seconds=5),
                race=timedelta(0),
                resolution_delay=timedelta(0),
                quic=moq.QuicConfig(
                    idle_timeout=timedelta(seconds=5),
                    gso=False,
                    mtu_discovery=True,
                    congestion_control=moq.CongestionControl.cubic(),
                    keylog=False,
                ),
                websocket=moq.WebSocketConfig.DISABLED(),
            ) as client:
                assert client.session is not None
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass

    # A negative duration fails on enter, where the native client is built.
    with pytest.raises(ValueError):
        async with moq.Client("https://localhost", quic=moq.QuicConfig(idle_timeout=timedelta(milliseconds=-1))):
            pass


async def test_invalid_config_fails_on_enter():
    """A value the native side cannot use fails the connect or listen, not a later call."""
    with pytest.raises(moq.Error.Config):
        async with moq.Client("https://localhost", versions=["moq-lite-99"]):
            pass
    with pytest.raises(moq.Error.Config):
        async with await moq.Server.listen("not-an-address", tls=moq.ServerTls.GENERATE(["localhost"])):
            pass


async def test_server_keylog_requires_sslkeylogfile(monkeypatch):
    """The QUIC config reaches the native server, which refuses keylog without SSLKEYLOGFILE."""
    monkeypatch.delenv("SSLKEYLOGFILE", raising=False)
    async with await moq.Server.listen(
        "127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]), quic=moq.QuicConfig(keylog=False)
    ):
        pass
    with pytest.raises(moq.Error.Config, match="SSLKEYLOGFILE"):
        async with await moq.Server.listen(
            "127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]), quic=moq.QuicConfig(keylog=True)
        ):
            pass


async def test_cert_fingerprints_after_listen():
    """cert_fingerprints() returns hex SHA-256 once the server has bound."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        fps = server.cert_fingerprints()
        assert len(fps) == 1
        assert len(fps[0]) == 64
        assert all(c in "0123456789abcdef" for c in fps[0])


async def test_request_double_accept_returns_already_responded():
    """Calling accept() twice on the same request raises AlreadyResponded."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        sessions: list = []

        async def accept_once() -> None:
            async for request in server:
                sessions.append(await request.accept())
                # A second accept() must fail; MoqError is an Exception at runtime,
                # UniFFI's static rebind hides that from pyright.
                with pytest.raises(moq_ffi.MoqError):  # type: ignore[arg-type]
                    await request.accept()
                with pytest.raises(moq_ffi.MoqError):  # type: ignore[arg-type]
                    await request.reject_unauthorized()
                break

        accept_task = asyncio.create_task(accept_once())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
            ):
                await asyncio.wait_for(accept_task, timeout=5.0)
        finally:
            if not accept_task.done():
                accept_task.cancel()
                try:
                    await accept_task
                except asyncio.CancelledError:
                    pass


async def test_serve_helper_accepts_clients():
    """Server.serve() accepts incoming sessions and holds them automatically."""
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:0",
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        published = origin.route("via-serve")
        broadcast = published.broadcast

        serve_task = asyncio.create_task(server.serve())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
            ) as client:
                async for announcement in routes(client.announced()):
                    assert announcement.prefix == "via-serve"
                    break
        finally:
            serve_task.cancel()
            try:
                await serve_task
            except asyncio.CancelledError:
                pass
            broadcast.close()


async def test_broadcast_route_over_wire():
    """A route received over the wire exposes its cost and identity."""
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:0",
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        published = origin.route("with-route")
        broadcast = published.broadcast

        serve_task = asyncio.create_task(server.serve())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
            ) as client:
                async for announcement in routes(client.announced()):
                    assert announcement.prefix == "with-route"
                    route = announcement.route
                    assert isinstance(route.cost, int)
                    # Every delivered route names the stream it serves.
                    assert route.identity.text()
                    break
        finally:
            serve_task.cancel()
            try:
                await serve_task
            except asyncio.CancelledError:
                pass
            broadcast.close()


async def test_a_minted_identity_pins_request_and_follow():
    """Over a wire that carries no identity, the announced one is minted and pins as is."""
    versions = ["moq-lite-06"]
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:0",
        versions=versions,
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        published = origin.route("live")
        serve_task = asyncio.create_task(server.serve())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                versions=versions,
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
            ) as client:
                announced = client.announced()
                present = await asyncio.wait_for(anext(announced), timeout=10)
                assert isinstance(present, moq.AnnounceEventPresent)
                minted = present.announce.route.identity
                assert minted.is_minted()

                await asyncio.wait_for(client.request("live", identity=minted), timeout=10)
                async with client.follow("live", identity=minted) as following:
                    assert await asyncio.wait_for(following.available(), timeout=10) is not None

                # The same text, named, is another identity, which nothing serves.
                named = moq.Identity.parse(minted.text())
                assert named != minted and not named.is_minted()
                with pytest.raises(moq.Error.Protocol):
                    await asyncio.wait_for(client.request("live", identity=named), timeout=10)
                announced.cancel()
        finally:
            serve_task.cancel()
            try:
                await serve_task
            except asyncio.CancelledError:
                pass
            published.broadcast.close()


async def test_client_context_keeps_the_body_error():
    """An error in the body survives the context manager, and the session is still
    cancelled. A live subscribed track never drains, so draining on the way out would
    wait out the deadline and replace the body's error with a delivery timeout."""
    async with await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"])) as server:
        sessions: list = []
        reading: list = []
        accepted = asyncio.Event()

        async def accept_loop() -> None:
            async for request in server:
                sessions.append(await request.accept())
                accepted.set()

        async def drain(reader: moq.OrderedTrackConsumer) -> None:
            async for _ in reader:
                pass

        accept_task = asyncio.create_task(accept_loop())
        broadcast = None
        session = None
        try:
            with pytest.raises(ZeroDivisionError):
                async with moq.Client(
                    f"https://{server.local_addr}",
                    tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                    bind="127.0.0.1:0",
                ) as client:
                    # Held past the context manager, so the exit has to cancel it
                    # rather than lean on the last session reference dropping.
                    session = client.session
                    assert session is not None
                    published = client.route("live")
                    broadcast = published.broadcast
                    track = broadcast.publish_track("data")
                    await asyncio.wait_for(accepted.wait(), timeout=5.0)
                    consume = sessions[0].consume()
                    async for announcement in routes(consume.announced()):
                        assert announcement.prefix == "live"
                        break
                    consumer = await asyncio.wait_for(consume.request("live"), timeout=5.0)
                    reader = await asyncio.wait_for(consumer.subscribe_track_ordered("data"), timeout=5.0)
                    reading.append(asyncio.create_task(drain(reader)))
                    demand = track.demand()
                    while not await asyncio.wait_for(demand.wanted_changed(), timeout=5.0):
                        pass
                    raise ZeroDivisionError("boom")
            # The error exits the context without draining, but the session is over.
            assert session is not None
            await asyncio.wait_for(session.closed(), timeout=5.0)
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass
            if session is not None:
                # Tear down before the readers so this is deterministic whether or not
                # the exit above cancelled, and a failure surfaces as a failure rather
                # than a wedged event loop.
                session.cancel(0)
            for task in reading:
                task.cancel()
            await asyncio.gather(*reading, return_exceptions=True)
            if broadcast is not None:
                broadcast.close()


async def _await_grant(session: moq.Session, want: moq.Grant) -> None:
    async def follow() -> None:
        async with session.grants() as grants:
            async for grant in grants:
                if grant == want:
                    return

    await asyncio.wait_for(follow(), timeout=5.0)


async def test_session_auth_reads_the_grant():
    """Both sides read the grant their peer gave them; a peer that verifies no tokens refuses one."""
    version = ["moq-lite-07"]
    async with await moq.Server.listen(
        "127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]), versions=version
    ) as server:
        sessions: list = []
        accepted = asyncio.Event()

        async def accept_loop() -> None:
            async for request in server:
                sessions.append(await request.accept())
                accepted.set()

        accept_task = asyncio.create_task(accept_loop())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
                versions=version,
                tokens=["setup"],
            ) as client:
                session = client.session
                assert session is not None
                everything = moq.Grant(publish=("",), subscribe=("",))
                await _await_grant(session, everything)
                await asyncio.wait_for(accepted.wait(), timeout=5.0)
                await _await_grant(sessions[0], everything)
                assert sessions[0].tokens() is None

                tokens = session.tokens()
                assert tokens is not None
                with pytest.raises(moq.Error.Config):
                    tokens.watch("")
                extra = tokens.watch("extra")
                late = tokens.watch("extra")
                initial = await anext(extra)
                assert isinstance(initial.verdict, moq.TokenVerdict.PENDING)
                assert initial.grant is None
                tokens.set(["setup", "extra"])
                with pytest.raises(moq.Error.Unsupported):
                    await asyncio.wait_for(tokens.answered(), timeout=5.0)
                assert session.grants().grant() == everything
                denied = await asyncio.wait_for(anext(extra), timeout=5.0)
                assert isinstance(denied.verdict, moq.TokenVerdict.REFUSED)
                assert isinstance(denied.verdict.error, moq.Error.Unsupported)
                assert denied.grant is None
                # Iteration starts after the answer. It must not replay it at shutdown.
                assert isinstance((await late.changed()).verdict, moq.TokenVerdict.REFUSED)
                async with tokens.watch("setup") as setup:
                    assert isinstance(setup.status().verdict, moq.TokenVerdict.GRANTED)
                assert setup.status().grant == everything
                with pytest.raises(moq.Error.Cancelled):
                    await setup.changed()
                idle = tokens.watch("idle")
                assert isinstance(idle.status().verdict, moq.TokenVerdict.PENDING)
            with pytest.raises(moq.Error.Closed):
                await asyncio.wait_for(idle.changed(), timeout=5.0)
            with pytest.raises(StopAsyncIteration):
                await asyncio.wait_for(anext(extra), timeout=5.0)
            with pytest.raises(StopAsyncIteration):
                await asyncio.wait_for(anext(late), timeout=5.0)
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass
            for session in sessions:
                session.cancel(0)


async def test_session_credential_lifecycle():
    """A credential is answered by the peer, names a route and a claim, and cancels."""
    version = ["moq-lite-07"]
    async with await moq.Server.listen(
        "127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]), versions=version
    ) as server:
        sessions: list = []

        async def accept_loop() -> None:
            async for request in server:
                sessions.append(await request.accept())

        accept_task = asyncio.create_task(accept_loop())
        try:
            async with moq.Client(
                f"https://{server.local_addr}",
                tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()),
                bind="127.0.0.1:0",
                versions=version,
            ) as client:
                session = client.session
                assert session is not None
                with pytest.raises(moq.Error.Config):
                    session.credential("")

                credential = session.credential("extra")
                # The server verifies no tokens of its own, so it refuses this one.
                with pytest.raises(moq.Error.Unsupported):
                    await asyncio.wait_for(credential.answered(), timeout=5.0)

                route = session.publish().route("room/x", hidden=True)
                claim = session.publish().claim("live", hidden=True)
                route.set_auth(credential)
                claim.set_auth(credential)
                route.set_auth(None)
                claim.set_auth(None)

                credential.cancel()
                with pytest.raises(moq.Error.Cancelled):
                    await credential.answered()
                with pytest.raises(moq.Error.Cancelled):
                    route.set_auth(credential)
                with pytest.raises(moq.Error.Cancelled):
                    claim.set_auth(credential)
                route.cancel()
                claim.cancel()
        finally:
            accept_task.cancel()
            try:
                await accept_task
            except asyncio.CancelledError:
                pass
            for session in sessions:
                session.cancel(0)


async def test_proxy_origin_relays_between_sessions():
    """A server relaying through one proxy origin forwards one client's broadcast to
    another over moq-lite-07, which forwards only an origin's own broadcasts without it."""
    versions = ["moq-lite-07"]
    relay = moq.OriginProducer(proxy=True)
    async with await moq.Server.listen(
        "127.0.0.1:0",
        versions=versions,
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SHARED(relay),
    ) as server:
        serve_task = asyncio.create_task(server.serve())
        url = f"https://{server.local_addr}"
        tls = moq.ClientTls(trust=moq.ClientTrust.INSECURE())
        try:
            async with (
                moq.Client(url, versions=versions, tls=tls, bind="127.0.0.1:0") as publisher,
                moq.Client(url, versions=versions, tls=tls, bind="127.0.0.1:0") as viewer,
            ):
                published = publisher.route("relayed")
                track = published.broadcast.publish_track("data", moq.TrackInfo(timescale=1_000_000))
                async with viewer.follow("relayed") as following:
                    broadcast = await asyncio.wait_for(following.available(), timeout=10)
                    assert broadcast is not None
                    reader = await asyncio.wait_for(broadcast.subscribe_track_ordered("data"), timeout=10)
                    track.append_group(b"relayed", moq.Timestamp(0, 1_000_000)).finish()
                    frame = await asyncio.wait_for(reader.read_frame(), timeout=10)
                    assert frame is not None and frame.payload == b"relayed"
                published.broadcast.close()
        finally:
            serve_task.cancel()
            try:
                await serve_task
            except asyncio.CancelledError:
                pass
