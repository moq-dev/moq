import asyncio
import contextlib
from types import SimpleNamespace

import pytest

from moq_carla_sim import runtime
from moq_carla_sim.drive import Command, Drive, DriveState, Gear, TimestampEntry
from moq_carla_sim.publish import Drivers, Pose
from moq_carla_sim.runtime import MAX_STAGE_MS, StuckDetector, capture_publish_summary, latency_breakdown
from moq_carla_sim.world import STARTUP_HOLD, Clock, Truck, drive_hold, status_hold


class FakeClock:
    """Records holds so a test can assert what keeps the world stepping."""

    def __init__(self, running: bool = True) -> None:
        self.held: set[str] = set()
        self.running = running

    def hold(self, reason: str) -> None:
        self.held.add(reason)

    def release(self, reason: str) -> None:
        self.held.discard(reason)


class DemandPublisher:
    def __init__(self) -> None:
        self.use = asyncio.Event()
        self.unuse = asyncio.Event()
        self.cuts = 0

    async def used(self) -> None:
        await self.use.wait()
        self.use.clear()

    async def unused(self) -> None:
        await self.unuse.wait()
        self.unuse.clear()

    def cut(self) -> None:
        self.cuts += 1


@pytest.mark.parametrize(
    ("timestamps", "expected"),
    [
        ((1000, 900, 884), [100, 16]),
        ((1000, 1000, 1000), [0, 0]),
        # A stage ahead of the one before it, as across a track restart, trails by nothing.
        ((40, 900, 884), [0, 16]),
    ],
)
def test_latency_breakdown_measures_how_far_each_stage_trails(
    timestamps: tuple[float, ...], expected: list[int]
) -> None:
    stages = tuple(map(TimestampEntry, ("received", "decoded", "rendered"), timestamps))

    assert latency_breakdown(stages) == [
        {"label": "received→decoded", "ms": expected[0]},
        {"label": "decoded→rendered", "ms": expected[1]},
    ]


def test_latency_breakdown_survives_any_finite_timestamps() -> None:
    stages = (
        TimestampEntry(label="received", ts=-1e308),
        TimestampEntry(label="decoded", ts=1e308),
        TimestampEntry(label="rendered", ts=-1e308),
    )

    assert [stage["ms"] for stage in latency_breakdown(stages)] == [0, MAX_STAGE_MS]


def test_capture_publish_summary_reports_mean_p95_and_max_in_ms() -> None:
    assert capture_publish_summary([0.01, 0.02, 0.03]) == pytest.approx((20.0, 30.0, 30.0))


def test_report_video_logs_and_resets_capture_publish_samples(monkeypatch: pytest.MonkeyPatch, caplog) -> None:
    async def scenario() -> None:
        now = 0.0
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: now)
        samples = [[[0.01, 0.02, 0.03], [0.04]], [[], []]]
        taken: list[list[list[float]]] = []
        video = SimpleNamespace(published=[0, 0], rendition_names=["sd", "hd"])

        def take_capture_publish_latencies() -> list[list[float]]:
            value = samples.pop(0)
            taken.append(value)
            return value

        video.take_capture_publish_latencies = take_capture_publish_latencies
        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._video = video
        session._truck = SimpleNamespace(name="truck1")

        async def sleep(delay: float) -> None:
            nonlocal now
            assert delay == runtime.REPORT_INTERVAL
            now += delay
            if len(taken) == 2:
                raise asyncio.CancelledError
            if not taken:
                video.published[:] = [2, 1]

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        with pytest.raises(asyncio.CancelledError):
            await session._report_video()

        assert taken == [[[0.01, 0.02, 0.03], [0.04]], [[], []]]

    with caplog.at_level("INFO"):
        asyncio.run(scenario())
    assert "truck1: publishing sd=0.2 fps, hd=0.1 fps" in caplog.text
    assert (
        "truck1: capture→publish sd (mean 20.0 ms, p95 30.0 ms, max 30.0 ms), "
        "hd (mean 40.0 ms, p95 40.0 ms, max 40.0 ms)"
    ) in caplog.text


def control_session() -> runtime.TruckSession:
    """Exercise the gate, CARLA actuation and snapshot publisher with a stationary actor."""
    controls = []
    vehicle = SimpleNamespace(
        get_transform=SimpleNamespace,
        get_control=lambda: controls[-1],
        get_velocity=lambda: SimpleNamespace(x=0.0, y=0.0, z=0.0),
        set_autopilot=lambda *_args: None,
        apply_control=controls.append,
    )
    truck = Truck(
        "truck1", vehicle, [], SimpleNamespace(listen=lambda _callback: None), 8000, road_map=SimpleNamespace()
    )
    truck.telemetry = lambda: None
    route = SimpleNamespace(
        broadcast=SimpleNamespace(publish_track=lambda *_args: SimpleNamespace(demand=SimpleNamespace)),
        announce=lambda: None,
    )
    return runtime.TruckSession(truck, route, SimpleNamespace(), None, None, FakeClock())


def test_independent_watchdogs_ignore_legacy_stops_and_queued_traffic(monkeypatch: pytest.MonkeyPatch) -> None:
    async def scenario() -> None:
        now = 0.0
        monkeypatch.setattr(asyncio.get_running_loop(), "time", lambda: now)
        session = control_session()
        published = session._status._producer.values
        stages = (TimestampEntry("received", 14), TimestampEntry("decoded", 10))
        forward = DriveState(-0.5, 0.75, 0, Gear.FORWARD)
        reverse = DriveState(0.5, 0.25, 0, Gear.REVERSE)
        session._handle(Command("drive", "a", "first", 1, forward, stages))
        assert session._truck._vehicle.get_control().throttle == 0.75
        assert session._clock.held == {"drive:truck1"}

        now = runtime.COMMAND_TIMEOUT / 2
        session._handle(Command("drive", "b", "second", 2, reverse))
        session._handle(Command("estop", "a", "first", 3))
        session._handle(Command("reset_estop", "a", "first", 4))
        session._handle(Command("estop", "c", "other", 5))
        assert len(published) == 2
        assert published[-1]["accepted"] == {"steering": 0, "throttle": 0.25, "brake": 0, "gear": "forward"}
        assert published[-1]["media_pipeline"] == {"a": [{"label": "received→decoded", "ms": 4}], "b": []}
        assert published[-1]["sequence"] == 1
        assert published[-1]["estopped"] is False
        assert session._truck._vehicle.get_control().throttle == 0.25

        now = runtime.COMMAND_TIMEOUT
        session.commands.put_nowait(Command("drive", "b", "second", 6, reverse, stages))
        expired = await session._next_command()
        assert expired == Command("watchdog_expired", "a", "first")
        session._handle(expired)
        assert published[-1]["media_pipeline"] == {"b": []}
        assert published[-1]["driver"] == "b"
        assert published[-1]["sequence"] == 2
        assert session._truck._vehicle.get_control().reverse
        assert not session._truck.autonomous
        assert session._clock.held == {"drive:truck1"}

        session._handle(await session._next_command())
        assert published[-1]["drivers"]["b"]["sequence"] == 6
        assert published[-1]["media_pipeline"] == {"b": [{"label": "received→decoded", "ms": 4}]}

        # With an empty queue the timer itself must wake the control loop.
        def advance() -> None:
            nonlocal now
            now += runtime.COMMAND_TIMEOUT

        asyncio.get_running_loop().call_soon(advance)
        session._handle(await session._next_command())
        assert published[-1]["drivers"] == published[-1]["media_pipeline"] == {}
        assert published[-1]["autonomy"] == "autonomous"
        assert session._clock.held == set()

    asyncio.run(scenario())


def test_only_active_runs_can_respawn_and_all_their_queued_inputs_are_revoked() -> None:
    async def scenario() -> None:
        session = control_session()
        published = session._status._producer.values
        session._truck.respawn = session._truck.engage_autonomy
        first = Command("drive", "a", "first")
        second = Command("drive", "b", "second")
        session._handle(first)
        session._handle(second)
        session._handle(Command("respawn", "c", "other"))
        session._handle(Command("respawn", "a", "stale"))
        assert len(published) == 2

        session._handle(Command("respawn", "b", "second"))
        session._handle(first)
        session._handle(second)
        assert len(published) == 3
        assert published[-1]["drivers"] == published[-1]["media_pipeline"] == {}
        assert published[-1]["autonomy"] == "autonomous"
        assert session._clock.held == set()

        session._handle(Command("drive", "a", "new"))
        session._handle(Command("driver_left", "a", "first"))
        assert published[-1]["driver"] == "a"
        assert not session._drivers.revoked(first)

    asyncio.run(scenario())


def test_video_demand_renders_the_world_for_the_truck() -> None:
    """The stream's demand is what turns the simulator's renderer on for a truck."""

    async def wait_forever(*_args: object) -> None:
        await asyncio.Event().wait()

    async def scenario() -> None:
        demanded: list[bool] = []
        watching = asyncio.Event()

        async def watch_demand(on_demand) -> None:
            on_demand(True)
            on_demand(False)
            watching.set()
            await asyncio.Event().wait()

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", set_video_demand=demanded.append)
        session._commands = asyncio.Queue()
        session._video = SimpleNamespace(watch_demand=watch_demand, published=[0, 0], rendition_names=["sd", "hd"])
        session._status = DemandPublisher()
        session._publish = lambda: None
        session._loop = wait_forever
        session._drivers = SimpleNamespace(run=wait_forever)

        run = asyncio.create_task(session.run(SimpleNamespace(), "viewer/carla/truck1"))
        await watching.wait()
        run.cancel()
        await asyncio.gather(run, return_exceptions=True)
        assert demanded == [True, False]

    asyncio.run(scenario())


def test_session_exits_when_its_video_demand_fails() -> None:
    """A world that cannot start rendering for a viewer fails the session."""

    async def wait_forever(*_args: object) -> None:
        await asyncio.Event().wait()

    async def fail_demand(_on_demand) -> None:
        raise RuntimeError("CARLA rejected settings")

    async def scenario() -> None:
        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", set_video_demand=lambda _demanded: None)
        session._commands = asyncio.Queue()
        session._video = SimpleNamespace(watch_demand=fail_demand, published=[0], rendition_names=["hd"])
        session._status = DemandPublisher()
        session._publish = lambda: None
        session._loop = wait_forever
        session._drivers = SimpleNamespace(run=wait_forever)

        with pytest.raises(ExceptionGroup) as failure:
            await session.run(SimpleNamespace(), "viewer/carla/truck1")

        assert len(failure.value.exceptions) == 1
        assert str(failure.value.exceptions[0]) == "CARLA rejected settings"

    asyncio.run(scenario())


def test_status_republishes_on_a_timer_so_telemetry_keeps_arriving(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An autonomous truck publishes no accepted-state change, but still drives."""

    async def scenario() -> None:
        published: list[int] = []
        slept: list[float] = []

        async def sleep(delay: float) -> None:
            slept.append(delay)
            if len(slept) == 3:
                raise asyncio.CancelledError

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        session = telemetry_session(pose=lambda: Pose(x=0.0, y=0.0, yaw=0.0, speed=0.0))
        session._publish = lambda _telemetry: published.append(len(published))

        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()

        assert slept == [runtime.TELEMETRY_INTERVAL] * 3
        assert len(published) == 2

    asyncio.run(scenario())


def telemetry_session(pose, *, autonomous: bool = True) -> runtime.TruckSession:
    """A session with just what the telemetry timer touches, at the resting state."""
    session = runtime.TruckSession.__new__(runtime.TruckSession)
    session._clock = FakeClock()
    session._truck = SimpleNamespace(
        name="truck1",
        autonomous=autonomous,
        telemetry=lambda: SimpleNamespace(pose=pose()),
        respawn=lambda: None,
        release=lambda: None,
    )
    session._drive = Drive()
    session._drivers = Drivers(asyncio.Queue())
    session._stuck = StuckDetector()
    return session


def test_telemetry_timer_keeps_releasing_a_driverless_truck(monkeypatch: pytest.MonkeyPatch) -> None:
    """The handback merges over several ticks, so the timer must revisit it."""

    async def scenario() -> None:
        ticks = 0
        releases = 0

        async def sleep(_delay: float) -> None:
            nonlocal ticks
            ticks += 1
            if ticks > 5:
                raise asyncio.CancelledError

        def release() -> None:
            nonlocal releases
            releases += 1

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        session = telemetry_session(pose=lambda: Pose(x=0.0, y=0.0, yaw=0.0, speed=8.0), autonomous=False)
        session._truck.release = release
        session._publish = lambda _telemetry: None

        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()
        assert releases == 5

        ticks = releases = 0
        assert session._drive.apply(Command("drive", "a"), now=0)
        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()
        assert releases == 0

    asyncio.run(scenario())


def test_stuck_detector_fires_only_after_the_timeout_without_displacement() -> None:
    detector = StuckDetector(timeout=300.0, distance=2.0)
    parked = Pose(x=10.0, y=10.0, yaw=0.0, speed=0.0)

    assert not detector.update(parked, now=0.0)
    assert not detector.update(parked, now=299.9)
    # Grinding sideways against a barrier stays inside the window.
    assert not detector.update(Pose(x=11.0, y=10.0, yaw=0.0, speed=0.3), now=299.9)
    assert detector.update(parked, now=300.0)

    # Getting clear re-anchors and restarts the clock.
    assert not detector.update(Pose(x=12.0, y=10.0, yaw=0.0, speed=0.0), now=301.0)
    assert not detector.update(Pose(x=12.0, y=10.0, yaw=0.0, speed=0.0), now=600.0)
    assert detector.update(Pose(x=12.0, y=10.0, yaw=0.0, speed=0.0), now=601.0)


def test_autonomous_truck_wedged_for_the_timeout_is_respawned(monkeypatch: pytest.MonkeyPatch) -> None:
    async def scenario() -> None:
        clock = 0.0
        respawns: list[float] = []
        published: list[Pose] = []

        async def sleep(delay: float) -> None:
            nonlocal clock
            clock += delay
            if clock > runtime.STUCK_TIMEOUT + 1.0:
                raise asyncio.CancelledError

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: clock)

        wedged = Pose(x=5.0, y=5.0, yaw=0.0, speed=0.0)
        session = telemetry_session(pose=lambda: wedged)
        session._truck.respawn = lambda: respawns.append(clock)
        session._publish = lambda telemetry: published.append(telemetry.pose)

        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()

        assert len(respawns) == 1
        assert runtime.STUCK_TIMEOUT <= respawns[0] < runtime.STUCK_TIMEOUT + 1.0
        # Status keeps flowing through the whole wait, and after the respawn.
        assert len(published) > respawns[0] / runtime.TELEMETRY_INTERVAL

    asyncio.run(scenario())


def test_a_wedged_truck_revokes_every_active_run_on_respawn(monkeypatch: pytest.MonkeyPatch) -> None:
    async def scenario() -> None:
        now = 0.0
        monkeypatch.setattr(asyncio.get_running_loop(), "time", lambda: now)
        session = control_session()
        session._truck.respawn = session._truck.engage_autonomy
        wedged = Pose(x=5.0, y=5.0, yaw=0.0, speed=0.0)
        session._truck.telemetry = lambda: SimpleNamespace(pose=wedged)
        session._publish = lambda *_args: None
        first = Command("drive", "a", "first")
        second = Command("drive", "b", "second")

        async def sleep(_delay: float) -> None:
            nonlocal now
            if now > runtime.STUCK_TIMEOUT:
                raise asyncio.CancelledError
            now += runtime.COMMAND_TIMEOUT / 2
            session._handle(first)
            session._handle(second)

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()
        session._handle(first)
        session._handle(second)
        assert not session._drive.drivers
        assert session._truck.autonomous
        assert session._clock.held == set()

    asyncio.run(scenario())


def test_session_announces_after_populating_tracks() -> None:
    """The player lists trucks from announcements, and the route starts hidden,
    so a session that never announces is invisible."""
    calls: list[object] = []
    route = SimpleNamespace(
        broadcast=SimpleNamespace(
            publish_track=lambda name, info=None: calls.append(name) or SimpleNamespace(demand=SimpleNamespace)
        ),
        announce=lambda: calls.append("announce"),
    )

    # The video tracks were advertised when the bridge stream opened.
    runtime.TruckSession(SimpleNamespace(name="truck1"), route, SimpleNamespace(), None, None, FakeClock())

    assert calls == ["status", "announce"]


async def expect_held(session: runtime.TruckSession, held: set[str]) -> None:
    """Let the session's tasks run until the world's holds are `held`."""
    for _ in range(10):
        if session._clock.held == held:
            return
        await asyncio.sleep(0)
    pytest.fail(f"holds never became {held}, still {session._clock.held}")


def test_last_departure_returns_to_autonomy(monkeypatch: pytest.MonkeyPatch) -> None:
    async def scenario() -> None:
        monkeypatch.setattr(asyncio.get_running_loop(), "time", lambda: 0.0)
        session = control_session()
        for command in (
            Command("drive", "a", "first"),
            Command("drive", "b", "second"),
            Command("driver_left", "a", "first"),
            Command("driver_left", "b", "second"),
        ):
            session.commands.put_nowait(command)
        snapshots = asyncio.Queue()
        session._status.publish = snapshots.put_nowait
        task = asyncio.create_task(session._loop())
        try:
            assert [(await snapshots.get())["autonomy"] for _ in range(4)] == [
                "manual",
                "manual",
                "manual",
                "autonomous",
            ]
            assert not session._clock.held
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


def test_a_parked_world_is_not_a_stuck_truck(monkeypatch: pytest.MonkeyPatch) -> None:
    """Nothing is meant to be moving, so respawning on it would fire forever."""

    async def scenario() -> None:
        clock = Clock(SimpleNamespace(), 30)
        clock.release(STARTUP_HOLD)
        respawns = []
        samples = []
        published = []
        ticks = asyncio.Queue()
        yield_once = asyncio.sleep
        now = 0.0
        monkeypatch.setattr(asyncio.get_running_loop(), "time", lambda: now)

        async def sleep(delay: float) -> None:
            assert clock.running, "scheduled a telemetry tick while parked"
            assert delay == runtime.TELEMETRY_INTERVAL
            await ticks.get()

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        pose = Pose(x=5.0, y=5.0, yaw=0.0, speed=0.0)
        session = telemetry_session(pose=lambda: samples.append(pose) or pose)
        session._clock = clock
        session._truck.respawn = lambda: respawns.append(True)
        session._publish = lambda telemetry: published.append(telemetry.pose)

        task = asyncio.create_task(session._publish_telemetry())
        try:
            await yield_once(0)
            for reason in (status_hold("truck1"), drive_hold("truck2")):
                if task.done():
                    await task
                clock.hold(reason)
                ticks.put_nowait(None)
                await yield_once(0)
                assert published == [pose]
                clock.release(reason)
                ticks.put_nowait(None)  # The timer already in flight expires after parking.
                await yield_once(0)
                assert samples == published == [pose]
                now += runtime.STUCK_TIMEOUT * 2
                samples.clear()
                published.clear()
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

        assert respawns == []

    asyncio.run(scenario())


def test_a_status_subscriber_keeps_the_world_stepping() -> None:
    """The map draws positions from `status`, so an open map must not freeze."""

    async def scenario() -> None:
        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1")
        session._status = DemandPublisher()
        watcher = asyncio.create_task(session._watch_status_demand())

        try:
            session._status.use.set()
            await expect_held(session, {"status:truck1"})
            session._status.unuse.set()
            await expect_held(session, set())
            session._status.use.set()
            await expect_held(session, {"status:truck1"})
        finally:
            watcher.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await watcher
        # Cancelled mid-subscription, as a session shutting down would be.
        assert session._clock.held == set()

    asyncio.run(scenario())
