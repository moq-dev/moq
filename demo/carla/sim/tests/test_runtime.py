import asyncio
import contextlib
from types import SimpleNamespace

import pytest

from moq_carla_sim import runtime
from moq_carla_sim.drive import Command, Drive, DriveState, Gear, TimestampEntry
from moq_carla_sim.publish import Pose
from moq_carla_sim.runtime import MAX_STAGE_MS, StuckDetector, latency_breakdown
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


class Revocations:
    """Records which driver runs the truck revoked, until their departure."""

    def __init__(self) -> None:
        self.revoked_runs: list[tuple[str, str | None]] = []

    def revoke(self, driver: str, identity: str | None) -> None:
        self.revoked_runs.append((driver, identity))

    def revoked(self, command: Command) -> bool:
        key = (command.driver_id, command.identity)
        if key not in self.revoked_runs:
            return False
        if command.kind == "driver_left":
            self.revoked_runs.remove(key)
        return True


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


def test_latency_breakdown_survives_any_finite_timestamps() -> None:
    stages = (
        TimestampEntry(label="received", ts=-1e308),
        TimestampEntry(label="decoded", ts=1e308),
        TimestampEntry(label="rendered", ts=-1e308),
    )

    assert [stage["ms"] for stage in latency_breakdown(stages)] == [MAX_STAGE_MS, 0]


@pytest.mark.parametrize("gear", [Gear.FORWARD, Gear.REVERSE])
def test_takeover_preserves_steering_and_gear_but_resets_pedals(gear: Gear) -> None:
    async def scenario() -> None:
        measured = DriveState(steering=-0.3, throttle=0.85, brake=0.0, gear=gear)
        commands = asyncio.Queue()
        commands.put_nowait(Command(kind="drive", driver_id="driver", identity="driver", sequence=1, state=measured))

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(
            name="truck1",
            autonomous=True,
        )
        session._drive = Drive()
        session._commands = commands
        session._deadline = None
        session._drivers = Revocations()
        actuated = []
        published = asyncio.Event()
        session._truck.actuate = lambda accepted, *, has_driver: actuated.append((accepted, has_driver))
        session._publish = published.set

        task = asyncio.create_task(session._loop())
        published_waiter = asyncio.create_task(published.wait())
        try:
            await asyncio.wait({task, published_waiter}, return_when=asyncio.FIRST_COMPLETED)
            if task.done():
                await task
            assert session._drive.driver == "driver"
            assert session._drive.state == DriveState(steering=-0.3, throttle=0.0, brake=1.0, gear=gear)
            assert actuated == [(session._drive.accepted(), True)]
        finally:
            task.cancel()
            published_waiter.cancel()
            await asyncio.gather(task, published_waiter, return_exceptions=True)

    asyncio.run(scenario())


def test_only_the_holders_accepted_commands_are_acknowledged_in_status() -> None:
    """The ack and the pipeline echo are the holder's alone."""

    async def scenario() -> None:
        stages = (TimestampEntry(label="received", ts=10.0), TimestampEntry(label="decoded", ts=14.0))
        commands = asyncio.Queue()
        for command in (
            Command(kind="drive", driver_id="holder", identity="s1", sequence=1, state=DriveState(), timestamps=stages),
            # Another run of the same id is another driver, refused while the lease is held.
            Command(kind="drive", driver_id="holder", identity="s2", sequence=2, state=DriveState()),
            # A bystander's e-stop latches, but is not the lease's to acknowledge.
            Command(kind="estop", driver_id="bystander", identity="s3", sequence=3),
            Command(kind="estop", driver_id="holder", identity="s1", sequence=4),
        ):
            commands.put_nowait(command)

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", autonomous=False)
        session._drive = Drive()
        session._commands = commands
        session._deadline = None
        session._media_pipeline = {}
        session._drivers = Revocations()
        session._actuate = lambda: None
        published: list[tuple[int | None, dict]] = []
        session._publish = lambda: published.append((session._drive.sequence, session._media_pipeline))

        task = asyncio.create_task(session._loop())
        try:
            for _ in range(10):
                if commands.empty():
                    break
                await asyncio.sleep(0)
            await asyncio.sleep(0)
            assert published == [
                (1, {"holder": [{"label": "received→decoded", "ms": 4}]}),
                # The bystander's latch publishes, still echoing the holder's sequence.
                (1, {"holder": [{"label": "received→decoded", "ms": 4}]}),
                (4, {"holder": []}),
            ]
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


def test_only_unestopped_lease_holder_can_respawn_truck() -> None:
    async def scenario() -> None:
        commands = asyncio.Queue()
        commands.put_nowait(Command(kind="respawn", driver_id="bystander", identity="bystander", sequence=2))
        commands.put_nowait(Command(kind="respawn", driver_id="holder", identity="holder", sequence=3))
        commands.put_nowait(Command(kind="reset_estop", driver_id="holder", identity="holder", sequence=4))
        commands.put_nowait(Command(kind="respawn", driver_id="holder", identity="holder", sequence=5))
        respawns: list[str] = []
        published: list[bool] = []

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", respawn=lambda: respawns.append("truck1"))
        session._drive = Drive()
        session._stuck = StuckDetector()
        assert session._drive.apply(
            Command(kind="drive", driver_id="holder", identity="holder", sequence=1, state=DriveState())
        )
        assert session._drive.apply(Command(kind="estop", driver_id="bystander", identity="bystander", sequence=2))
        session._commands = commands
        session._deadline = None
        session._drivers = Revocations()
        session._actuate = lambda: None
        session._publish = lambda: published.append(True)

        task = asyncio.create_task(session._loop())
        try:
            for _ in range(10):
                if respawns:
                    break
                await asyncio.sleep(0)
            assert respawns == ["truck1"]
            assert session._drive.driver is None
            assert published == [True, True]
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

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
    session._deadline = None
    session._drivers = Revocations()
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

        # A held truck, or one whose e-stop is latched, is not handed back.
        for hold in (holding, estopped_by_bystander):
            ticks = releases = 0
            session = telemetry_session(pose=lambda: Pose(x=0.0, y=0.0, yaw=0.0, speed=0.0), autonomous=False)
            session._truck.release = release
            session._publish = lambda _telemetry: None
            hold(session._drive)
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


@pytest.mark.parametrize("reset_before_handback", [False, True], ids=["latched", "reset"])
@pytest.mark.parametrize("handback", ["driver_left", "watchdog_expired"])
def test_a_wedged_truck_handed_back_respawns_whether_or_not_its_estop_was_reset(
    monkeypatch: pytest.MonkeyPatch, reset_before_handback: bool, handback: str
) -> None:
    """The public-demo incident: a viewer drives, e-stops, and leaves.

    Nobody may come back to reset the latch, so a latched truck must not sit
    wedged forever: the stuck watchdog respawns it and clears the latch.
    """

    async def scenario() -> None:
        clock = 0.0
        respawns: list[float] = []
        controls: list[SimpleNamespace] = []
        published: list[tuple[bool, str | None, bool]] = []
        wedged = Pose(x=5.0, y=5.0, yaw=90.0, speed=0.0)
        vehicle = SimpleNamespace(
            get_transform=lambda: SimpleNamespace(),
            get_control=lambda: controls[-1],
            get_velocity=lambda: SimpleNamespace(x=0.0, y=0.0, z=0.0),
            set_autopilot=lambda *_args: None,
            apply_control=controls.append,
        )
        truck = Truck(
            "truck1", vehicle, [], SimpleNamespace(listen=lambda _callback: None), 8000, road_map=SimpleNamespace()
        )
        truck.telemetry = lambda: SimpleNamespace(pose=wedged, measured=DriveState(gear=Gear.FORWARD))

        def respawn() -> None:
            respawns.append(clock)
            truck.engage_autonomy()

        truck.respawn = respawn
        session = telemetry_session(pose=lambda: wedged)
        session._truck = truck

        def publish(_telemetry=None) -> None:
            published.append((session._drive.estopped, session._drive.estop_by, truck.autonomous))

        session._publish = publish

        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: clock)

        async def command(command: Command) -> None:
            commands = iter([command])

            async def next_command() -> Command:
                next_ = next(commands, None)
                if next_ is None:
                    raise asyncio.CancelledError
                return next_

            with monkeypatch.context() as patch:
                patch.setattr(session, "_next_command", next_command)
                with pytest.raises(asyncio.CancelledError):
                    await session._loop()

        # Claim with the brake applied, then supply a pedal input. This also
        # exercises a genuine manual takeover with the takeover pedal hold.
        await command(
            Command(
                kind="drive", driver_id="holder", identity="holder", sequence=1, state=DriveState(gear=Gear.FORWARD)
            )
        )
        await command(
            Command(
                kind="drive",
                driver_id="holder",
                identity="holder",
                sequence=2,
                state=DriveState(throttle=0.5, brake=0.0, gear=Gear.FORWARD),
            )
        )
        assert not truck.autonomous
        assert controls[-1].throttle == 0.5
        await command(Command(kind="estop", driver_id="holder", identity="holder", sequence=3))
        assert controls[-1].brake == 1.0 and controls[-1].hand_brake
        if reset_before_handback:
            await command(Command(kind="reset_estop", driver_id="holder", identity="holder", sequence=4))
        if handback == "watchdog_expired":
            assert session._deadline is not None
            clock = session._deadline
            expired = await session._next_command()
            assert expired.kind == "watchdog_expired"
            await command(expired)
        else:
            await command(Command(kind="driver_left", driver_id="holder", identity="holder"))
        assert session._drive.driver is None
        assert session._drive.estopped is not reset_before_handback
        assert truck.autonomous is reset_before_handback
        assert session._clock.running
        handed_back = clock

        async def sleep(delay: float) -> None:
            nonlocal clock
            clock += delay
            if clock - handed_back > runtime.STUCK_TIMEOUT + 1.0:
                raise asyncio.CancelledError

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()

        assert len(respawns) == 1
        assert runtime.STUCK_TIMEOUT <= respawns[0] - handed_back < runtime.STUCK_TIMEOUT + 1.0
        # The respawn cleared the latch and its attribution, and the status
        # says so, so the player stops showing the truck as e-stopped.
        assert session._drive.driver is None
        assert not session._drive.estopped and session._drive.estop_by is None
        assert truck.autonomous
        assert published[-1] == (False, None, True)
        # Until then the latch stood, attributed to the driver who set it.
        if not reset_before_handback:
            assert (True, "holder", False) in published

    asyncio.run(scenario())


def holding(drive: Drive) -> None:
    """A driver parked with the brake on."""
    assert drive.apply(
        Command(kind="drive", driver_id="holder", identity="holder", sequence=1, state=DriveState(brake=1.0))
    )


def estopped_holding(drive: Drive) -> None:
    """A driver who e-stopped and still holds the lease."""
    holding(drive)
    assert drive.apply(Command(kind="estop", driver_id="holder", identity="holder", sequence=2))
    assert drive.driver == "holder" and drive.estopped


def estopped_by_bystander(drive: Drive) -> None:
    """A bystander's e-stop outlives the lease it never held."""
    assert drive.apply(Command(kind="estop", driver_id="bystander", identity="bystander", sequence=1))
    assert drive.driver is None and drive.estopped


@pytest.mark.parametrize("hold", [holding, estopped_holding])
def test_a_held_truck_stopped_for_the_timeout_respawns_and_revokes_its_driver(
    monkeypatch: pytest.MonkeyPatch, hold
) -> None:
    """An open tab holds the lease for as long as it heartbeats, e-stopped or not."""

    async def scenario() -> None:
        clock = 0.0
        respawns: list[float] = []

        async def sleep(delay: float) -> None:
            nonlocal clock
            clock += delay
            if clock > runtime.STUCK_TIMEOUT + 1.0:
                raise asyncio.CancelledError

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: clock)

        session = telemetry_session(pose=lambda: Pose(x=5.0, y=5.0, yaw=0.0, speed=0.0), autonomous=False)

        def respawn() -> None:
            respawns.append(clock)
            session._truck.autonomous = True

        session._truck.respawn = respawn
        session._publish = lambda _telemetry: None
        hold(session._drive)
        # Whatever the lease held, the respawn must let go of it.
        session._clock.hold(drive_hold("truck1"))

        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()

        assert len(respawns) == 1
        assert runtime.STUCK_TIMEOUT <= respawns[0] < runtime.STUCK_TIMEOUT + 1.0
        assert session._drivers.revoked_runs == [("holder", "holder")]
        assert session._drive.driver is None and not session._drive.estopped
        assert session._clock.held == set()

    asyncio.run(scenario())


def test_a_revoked_drivers_commands_never_reclaim_the_fresh_spawn() -> None:
    async def scenario() -> None:
        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", actuate=lambda *_args, **_kwargs: None)
        session._drive = Drive()
        session._deadline = None
        session._media_pipeline = {}
        session._drivers = Revocations()
        session._drivers.revoke("holder", "holder")
        session._publish = lambda: None
        session._commands = asyncio.Queue()
        session._commands.put_nowait(
            Command(kind="drive", driver_id="holder", identity="holder", sequence=9, state=DriveState(throttle=0.5))
        )
        session._commands.put_nowait(Command(kind="estop", driver_id="holder", identity="holder", sequence=10))
        session._commands.put_nowait(Command(kind="driver_left", driver_id="holder", identity="holder"))
        task = asyncio.create_task(session._loop())
        try:
            while not session._commands.empty():
                await asyncio.sleep(0)
            await asyncio.sleep(0)
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
        assert session._drive.driver is None and not session._drive.estopped
        # Its departure was read last, which forgot the run.
        assert session._drivers.revoked_runs == []

    asyncio.run(scenario())


def test_a_wedged_truck_latched_by_a_bystander_respawns_and_clears_the_latch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A latch nobody holds a lease over is still cleared by the respawn."""

    async def scenario() -> None:
        clock = 0.0
        respawns: list[float] = []

        async def sleep(delay: float) -> None:
            nonlocal clock
            clock += delay
            if clock > runtime.STUCK_TIMEOUT + 1.0:
                raise asyncio.CancelledError

        monkeypatch.setattr(runtime.asyncio, "sleep", sleep)
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: clock)

        session = telemetry_session(pose=lambda: Pose(x=5.0, y=5.0, yaw=0.0, speed=0.0), autonomous=False)

        def respawn() -> None:
            respawns.append(clock)
            session._truck.autonomous = True

        session._truck.respawn = respawn
        session._publish = lambda _telemetry: None
        estopped_by_bystander(session._drive)

        with pytest.raises(asyncio.CancelledError):
            await session._publish_telemetry()

        assert len(respawns) == 1
        assert runtime.STUCK_TIMEOUT <= respawns[0] < runtime.STUCK_TIMEOUT + 1.0
        assert not session._drive.estopped and session._drive.estop_by is None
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


def test_a_driver_keeps_the_world_stepping_with_nobody_watching(monkeypatch: pytest.MonkeyPatch) -> None:
    """Video demand and the lease are independent; the gate must hold for both."""

    async def scenario() -> None:
        # Time stands still, so only the watchdog command below ends the lease.
        monkeypatch.setattr(asyncio.get_running_loop(), "time", lambda: 0.0)
        commands = asyncio.Queue()
        commands.put_nowait(
            Command(kind="drive", driver_id="holder", identity="holder", sequence=1, state=DriveState(throttle=0.5))
        )

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", autonomous=False)
        session._drive = Drive()
        session._commands = commands
        session._deadline = None
        session._drivers = Revocations()
        session._stuck = StuckDetector()
        session._actuate = lambda: None
        session._publish = lambda: None

        task = asyncio.create_task(session._loop())
        try:
            await expect_held(session, {"drive:truck1"})

            # The watchdog hands the truck back, and the hold goes with the lease.
            session._commands.put_nowait(Command(kind="watchdog_expired"))
            await expect_held(session, set())
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

    asyncio.run(scenario())


@pytest.mark.parametrize("latched", [False, True], ids=["autonomous", "latched"])
def test_a_parked_world_is_not_a_stuck_truck(monkeypatch: pytest.MonkeyPatch, latched: bool) -> None:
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
        session = telemetry_session(pose=lambda: samples.append(pose) or pose, autonomous=not latched)
        session._clock = clock
        session._truck.respawn = lambda: respawns.append(True)
        session._publish = lambda telemetry: published.append(telemetry.pose)
        if latched:
            estopped_by_bystander(session._drive)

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
        assert session._drive.estopped is latched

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


def test_an_estopped_holder_neither_steps_the_world_nor_keeps_its_lease(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A latched truck stands still, so its refused frames must let the lease lapse."""

    async def scenario() -> None:
        now = 0.0
        loop = asyncio.get_running_loop()
        monkeypatch.setattr(loop, "time", lambda: now)
        published: list[bool] = []

        session = runtime.TruckSession.__new__(runtime.TruckSession)
        session._clock = FakeClock()
        session._truck = SimpleNamespace(name="truck1", autonomous=False)
        session._drive = Drive()
        session._commands = asyncio.Queue()
        session._deadline = None
        session._drivers = Revocations()
        session._actuate = lambda: None
        session._publish = lambda: published.append(True)

        async def settle(count: int) -> None:
            for _ in range(10):
                if len(published) == count:
                    return
                await asyncio.sleep(0)
            pytest.fail(f"expected {count} publishes, saw {len(published)}")

        task = asyncio.create_task(session._loop())
        try:
            session._commands.put_nowait(
                Command(kind="drive", driver_id="holder", identity="holder", sequence=1, state=DriveState(brake=1.0))
            )
            await settle(1)
            assert session._clock.held == {"drive:truck1"}

            session._commands.put_nowait(Command(kind="estop", driver_id="holder", identity="holder", sequence=2))
            await settle(2)
            assert session._drive.driver == "holder"
            assert session._clock.held == set()
            assert session._deadline == runtime.COMMAND_TIMEOUT

            # The holder keeps sending and the gate refuses every frame. A
            # bystander's e-stop publishes without refreshing the lease, which
            # marks the refused frame as processed.
            now = runtime.COMMAND_TIMEOUT / 2
            session._commands.put_nowait(
                Command(kind="drive", driver_id="holder", identity="holder", sequence=3, state=DriveState(throttle=0.5))
            )
            session._commands.put_nowait(Command(kind="estop", driver_id="bystander", identity="bystander", sequence=1))
            await settle(3)
            assert session._deadline == runtime.COMMAND_TIMEOUT
            assert session._clock.held == set()
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

    asyncio.run(scenario())
