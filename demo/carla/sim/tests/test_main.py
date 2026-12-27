import asyncio
import json
import socket
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from moq_carla_sim import main as main_module
from moq_carla_sim.bridge import encode_hello
from moq_carla_sim.main import broadcast_path, default_trucks, driver_prefix, parse_args
from moq_carla_sim.watchdog import Heartbeat


def test_default_trucks_are_the_checked_in_list() -> None:
    expected = json.loads(main_module.TRUCKS_FILE.read_text())
    assert expected
    assert parse_args(["--url", "http://localhost:4443"]).trucks == expected


def test_default_trucks_refuses_a_malformed_list(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    for body in ("[]", '["truck1", ""]', '{"trucks": ["truck1"]}'):
        path = tmp_path / "trucks.json"
        path.write_text(body)
        monkeypatch.setattr(main_module, "TRUCKS_FILE", path)
        with pytest.raises(ValueError, match="non-empty list of truck names"):
            default_trucks()


def test_relay_url_defaults_from_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("MOQ_URL", "https://relay.example.test/demo?jwt=secret")
    assert parse_args([]).url == "https://relay.example.test/demo?jwt=secret"


def test_relay_url_defaults_to_the_local_relay(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("MOQ_URL", raising=False)
    assert parse_args([]).url == "http://localhost:4443"


def test_paths_match_the_player() -> None:
    assert broadcast_path("truck1", "front") == "carla/truck1/front.hang"
    assert driver_prefix("truck1") == "viewer/carla/truck1"


def test_log_level_configures_python_and_rust(monkeypatch: pytest.MonkeyPatch) -> None:
    levels = []

    async def fake_run(args: SimpleNamespace) -> None:
        levels.append(args.log_level)

    monkeypatch.setattr(main_module.moq, "log_level", levels.append, raising=False)
    monkeypatch.setattr(main_module, "run", fake_run)

    assert main_module.main(["--url", "http://localhost:4443", "--log-level", "debug"]) == 0
    assert levels == ["debug", "debug"]


def test_bridge_socket_defaults_to_where_the_server_puts_it(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("CARLA_BRIDGE_SOCKET", raising=False)
    monkeypatch.delenv("CARLA_BRIDGE_DIR", raising=False)
    # A dev shell sets TMPDIR, which server.sh ignores.
    monkeypatch.setenv("TMPDIR", "/nix-shell")
    monkeypatch.delenv("XDG_RUNTIME_DIR", raising=False)
    assert parse_args(["--url", "x"]).bridge_socket == "/tmp/carla-bridge/bridge.sock"
    monkeypatch.setenv("XDG_RUNTIME_DIR", "/run/user/1000")
    assert parse_args(["--url", "x"]).bridge_socket == "/run/user/1000/carla-bridge/bridge.sock"
    monkeypatch.setenv("CARLA_BRIDGE_DIR", "/srv/bridge")
    assert parse_args(["--url", "x"]).bridge_socket == "/srv/bridge/bridge.sock"
    monkeypatch.setenv("CARLA_BRIDGE_SOCKET", "/elsewhere.sock")
    assert parse_args(["--url", "x"]).bridge_socket == "/elsewhere.sock"


def test_a_missing_bridge_says_how_the_simulator_must_run(bridge_socket) -> None:
    with pytest.raises(RuntimeError, match="-moq-bridge-socket"):
        asyncio.run(main_module.connect_bridge(bridge_socket))


async def never_fails() -> None:
    await asyncio.Event().wait()


def supervise_with(closed, clock_failed=never_fails) -> tuple[BaseException | None, asyncio.Task]:
    """Run `supervise` against a truck that never ends and a session that does.

    Returns whatever ended the run plus the truck task, so a test can assert it
    was cancelled and awaited rather than left to loop teardown.
    """

    async def scenario() -> tuple[BaseException | None, asyncio.Task]:
        client = SimpleNamespace(session=SimpleNamespace(closed=closed))
        clock = SimpleNamespace(wait_failed=clock_failed)
        watchdog = SimpleNamespace(pulse=never_fails)
        truck = asyncio.create_task(asyncio.Event().wait(), name="truck:truck1")
        try:
            await asyncio.wait_for(main_module.supervise(client, [truck], clock, watchdog), timeout=1.0)
        except BaseException as err:  # the test asserts on it
            return err, truck
        return None, truck

    return asyncio.run(scenario())


def test_dead_session_ends_the_run() -> None:
    """A session that stops for good must fail the process, not be ignored.

    The trucks keep running against a dead session: their tracks accept frames
    and no task ever finishes, so without this the relay announces nothing while
    systemd sees a healthy worker.
    """

    async def closed() -> None:
        return None

    err, truck = supervise_with(closed)
    assert isinstance(err, RuntimeError)
    assert "relay session closed" in str(err)
    assert truck.cancelled()


def test_dead_session_surfaces_the_transport_error() -> None:
    async def closed() -> None:
        raise main_module.moq.Error("UnexpectedEnd")

    err, _ = supervise_with(closed)
    assert isinstance(err, main_module.moq.Error)
    assert "UnexpectedEnd" in str(err)


def test_stopped_clock_ends_the_run() -> None:
    """A world nobody ticks is frozen, and nothing else would notice."""

    async def closed() -> None:
        await asyncio.Event().wait()

    async def clock_failed() -> None:
        raise RuntimeError("simulation clock stopped")

    err, truck = supervise_with(closed, clock_failed)
    assert isinstance(err, RuntimeError)
    assert "simulation clock stopped" in str(err)
    assert truck.cancelled()


def test_second_worker_on_the_same_simulator_is_refused(monkeypatch: pytest.MonkeyPatch, tmp_path) -> None:
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(tmp_path))

    first = main_module.claim_simulator("127.0.0.1", 2000)
    with pytest.raises(RuntimeError, match="another worker already owns the simulator at 127.0.0.1:2000"):
        main_module.claim_simulator("127.0.0.1", 2000)
    # A different simulator is a different world.
    main_module.claim_simulator("127.0.0.1", 2001).close()

    first.close()
    main_module.claim_simulator("127.0.0.1", 2000).close()


def test_sigterm_unwinds_like_ctrl_c(monkeypatch: pytest.MonkeyPatch) -> None:
    """Before the loop's handlers exist, SIGTERM must reach `run`'s cleanup."""
    handlers = {}
    monkeypatch.setattr(main_module.signal, "signal", lambda signum, handler: handlers.__setitem__(signum, handler))
    monkeypatch.setattr(main_module.moq, "log_level", lambda _level: None, raising=False)

    async def fake_run(_args) -> None:
        handlers[main_module.signal.SIGTERM](main_module.signal.SIGTERM, None)

    monkeypatch.setattr(main_module, "run", fake_run)

    assert main_module.main(["--url", "http://localhost:4443"]) == 0


@pytest.mark.parametrize("failure", [None, "supervise", "session.open"])
def test_bridge_eof_before_destroy_and_destroy_before_relay_close(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, failure: str | None
) -> None:
    """At the blocking destroy call, EOF must already be observable without another loop turn."""
    worker, peer = socket.socketpair()
    peer.setblocking(False)
    events: list[str] = []
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(tmp_path))

    class FakeWorld:
        trucks: list = []

        def __init__(self) -> None:
            self.clock = SimpleNamespace(start=lambda: events.append("clock.start"), heartbeat=Heartbeat("clock"))

        def sweep(self) -> None:
            events.append("sweep")

        def spawn(self, _names, _camera, _camera_name) -> None:
            events.append("spawn")

        def map_name(self) -> str:
            return "Town"

        def ready(self) -> None:
            events.append("ready")

        def destroy(self) -> None:
            assert peer.recv(1) == b""
            events.append("destroy")

    class FakeConnect:
        async def __aenter__(self):
            events.append("session.open")
            if failure == "session.open":
                raise RuntimeError(failure)
            return SimpleNamespace()

        async def __aexit__(self, *_exc) -> None:
            events.append("session.close")

    async def fake_supervise(_client, tasks, _clock, _watchdog) -> None:
        events.append("supervise")
        if failure == "supervise":
            raise RuntimeError(failure)

    async def fake_connect_bridge(_path: str) -> main_module.Bridge:
        events.append("bridge.connect")
        return main_module.Bridge(*await asyncio.open_unix_connection(sock=worker))

    monkeypatch.setattr(main_module.World, "connect", staticmethod(lambda *_args: FakeWorld()))
    monkeypatch.setattr(main_module, "connect_bridge", fake_connect_bridge)
    monkeypatch.setattr(main_module.moq, "connect", lambda _url: FakeConnect(), raising=False)
    monkeypatch.setattr(main_module, "supervise", fake_supervise)

    with peer:
        run = main_module.run(parse_args(["--url", "http://localhost:4443"]))
        if failure is None:
            asyncio.run(run)
        else:
            with pytest.raises(RuntimeError, match=failure):
                asyncio.run(run)

    # Sweep and spawn need the clock. The bridge starts with the cameras.
    assert events[:6] == ["clock.start", "sweep", "spawn", "ready", "bridge.connect", "session.open"]
    if failure != "session.open":
        assert events[6] == "supervise"
        assert events[7:] == ["destroy", "session.close", "destroy"]
    else:
        assert events[6:] == ["destroy", "destroy"]


@pytest.mark.parametrize("stall", ["hello", "relay", "config"])
def test_startup_timeout_disconnects_before_destroy(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, stall: str
) -> None:
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(tmp_path))
    world = Mock(trucks=[SimpleNamespace(name="truck1")])
    monkeypatch.setattr(main_module.World, "connect", lambda *_: world)
    monkeypatch.setattr(main_module, "Watchdog", Mock())
    relay = Mock()
    reached = []

    class Connect:
        async def __aenter__(self):
            reached.append("relay")
            if stall == "relay":
                await never_fails()
            return relay

        async def __aexit__(self, *_exc):
            world.destroy.assert_called()
            reached.append("closed")

    monkeypatch.setattr(main_module.moq, "connect", lambda _: Connect(), raising=False)

    async def scenario(peer: socket.socket, worker: socket.socket) -> None:
        # Preconnect so the zero deadline expires at the stalled await, without
        # timing socket setup or relying on the host's scheduling latency.
        reader, writer = await asyncio.open_unix_connection(sock=worker)

        async def connected(*_args, **_kwargs):
            world.ready.assert_called_once()
            reached.append("hello")
            if stall != "hello":
                reader.feed_data(bytes.fromhex("03000000810100"))
            return reader, writer

        monkeypatch.setattr(asyncio, "open_unix_connection", connected)
        peer.setblocking(False)
        requests = bytearray()

        def destroy() -> None:
            while data := peer.recv(4096):
                requests.extend(data)
            assert requests.startswith(encode_hello())

        world.destroy.side_effect = destroy
        with pytest.raises(TimeoutError):
            await main_module.run(parse_args(["--carla-timeout", "0"]))
        world.destroy.assert_called()
        assert (len(requests) > len(encode_hello())) == (stall == "config")
        assert (
            reached == {"hello": ["hello"], "relay": ["hello", "relay"], "config": ["hello", "relay", "closed"]}[stall]
        )

    worker, peer = socket.socketpair()
    with peer:
        asyncio.run(scenario(peer, worker))
