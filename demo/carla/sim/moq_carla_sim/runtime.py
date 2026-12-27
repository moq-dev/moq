"""The per-truck control loop.

One `TruckSession` per truck: it owns the safety gate, the MoQ broadcast, the
drivers it follows, and the truck's bridge stream, whose compressed video the
bridge publishes into that broadcast.
"""

from __future__ import annotations

import asyncio
import logging
import math
import statistics
from typing import TYPE_CHECKING, Any

import moq

from .drive import Command, Drive, TimestampEntry
from .publish import Drivers, Pose, Status, StatusPublisher, Telemetry, status_payload
from .world import drive_hold, status_hold

if TYPE_CHECKING:
    from .bridge import BridgeStream
    from .world import Clock, Truck

log = logging.getLogger(__name__)

# How long each driver's last input contributes to the blend.
# The web player heartbeats at 250 ms.
COMMAND_TIMEOUT = 1.0

# How often a session reports its published frame rate.
REPORT_INTERVAL = 10.0

# How often status republishes the vehicle's own telemetry, so map markers keep
# moving and measured feedback keeps arriving while nobody is driving.
TELEMETRY_INTERVAL = 0.1

# Pending driver commands held before publishers are made to wait.
COMMAND_QUEUE_DEPTH = 64

# A truck that has not moved this far in this long is wedged or abandoned, not
# waiting: Traffic Manager would have deleted an autonomous one, which is what
# the hero role forbids, and an open tab can keep sending the
# same controls indefinitely. Town10's lights cycle in well under a
# minute, so this clears a light plus the queue behind it. Displacement rather
# than speed, because a truck grinding against a barrier reports velocity while
# going nowhere.
STUCK_TIMEOUT = 120.0
STUCK_DISTANCE = 2.0


class StuckDetector:
    """Notices a truck that has stopped going anywhere.

    `update` anchors on the first pose it sees and reports stuck once the truck
    has stayed within `distance` of that anchor for `timeout`. Moving that far
    re-anchors and restarts the clock.
    """

    def __init__(self, timeout: float = STUCK_TIMEOUT, distance: float = STUCK_DISTANCE) -> None:
        self._timeout = timeout
        self._distance = distance
        self._anchor: Pose | None = None
        self._since = 0.0

    def reset(self) -> None:
        self._anchor = None

    def update(self, pose: Pose, now: float) -> bool:
        anchor = self._anchor
        if anchor is None or math.hypot(pose.x - anchor.x, pose.y - anchor.y) >= self._distance:
            self._anchor = pose
            self._since = now
            return False
        return now - self._since >= self._timeout


# Longer than any real pipeline stage. A driver's timestamps are any finite
# floats, whose difference can be infinite, so it is clamped before `int`.
MAX_STAGE_MS = 60_000


def latency_breakdown(timestamps: tuple[TimestampEntry, ...]) -> list[dict[str, Any]]:
    """How far each stage trails the one before it, in milliseconds.

    Each timestamp is the media time of the newest frame to reach that stage, so
    a later stage holds an older one.
    """
    return [
        {"label": f"{a.label}→{b.label}", "ms": int(min(max(a.ts - b.ts, 0), MAX_STAGE_MS))}
        for a, b in zip(timestamps, timestamps[1:])
    ]


def capture_publish_summary(samples: list[float]) -> tuple[float, float, float]:
    """Return mean, p95, and maximum capture-to-publish latency in milliseconds."""
    if not samples:
        raise ValueError("latency summary needs at least one sample")
    ordered = sorted(samples)
    p95 = ordered[math.ceil(len(ordered) * 0.95) - 1]
    return statistics.fmean(samples) * 1000, p95 * 1000, max(ordered) * 1000


class TruckSession:
    """One truck's gate, broadcast, and control loop."""

    def __init__(
        self,
        truck: Truck,
        route: moq.Route,
        video: BridgeStream,
        location: str | None,
        map_name: str | None,
        clock: Clock,
    ) -> None:
        self._truck = truck
        # Held for the session's lifetime: dropping the route retracts the broadcast.
        self._route = route
        self._video = video
        self._clock = clock
        self._location = location
        self._map_name = map_name
        self._drive = Drive()
        self._status = StatusPublisher(route.broadcast)
        # Bounded: drivers are untrusted publishers, so an unbounded queue is a
        # memory-growth path under one that floods; a full queue instead blocks
        # that driver's own task.
        self._commands: asyncio.Queue[Command] = asyncio.Queue(maxsize=COMMAND_QUEUE_DEPTH)
        self._drivers = Drivers(self._commands)
        self._stuck = StuckDetector()
        # The route starts hidden; the player discovers trucks by announcement,
        # so advertise once the status and video tracks exist. The stream's are
        # there already: opening it advertised them. The route mints a fresh
        # identity, so viewers see a restarted worker as a restart rather than
        # a stalled broadcast.
        route.announce()

    def stop_video(self) -> None:
        """End the video tracks cleanly and stop the bridge encoding them."""
        self._video.finish()

    @property
    def commands(self) -> asyncio.Queue[Command]:
        return self._commands

    async def run(self, client: moq.Client, drivers: str) -> None:
        """Consume driver commands and actuate until cancelled.

        Driver discovery under `drivers` runs in a task group rather than a bare task, so a
        failure there fails the session. A detached task's exception is never
        retrieved: the truck would keep publishing video and status while
        silently accepting no driver ever again, which reads as healthy.
        """
        self._publish()
        async with asyncio.TaskGroup() as group:
            watcher = group.create_task(self._drivers.run(client, drivers), name=f"drivers:{self._truck.name}")
            # Video demand is what renders the world for this truck, and the
            # bridge follows the same demand to pick its camera.
            demand = group.create_task(
                self._video.watch_demand(self._truck.set_video_demand), name=f"demand:{self._truck.name}"
            )
            video = group.create_task(self._report_video(), name=f"video:{self._truck.name}")
            telemetry = group.create_task(self._publish_telemetry(), name=f"telemetry:{self._truck.name}")
            viewers = group.create_task(self._watch_status_demand(), name=f"viewers:{self._truck.name}")
            try:
                await self._loop()
            finally:
                # Before the tasks, so a truck on its way out cannot leave the
                # world stepping for a driver it no longer has.
                self._clock.release(drive_hold(self._truck.name))
                watcher.cancel()
                video.cancel()
                demand.cancel()
                telemetry.cancel()
                viewers.cancel()

    async def _loop(self) -> None:
        while True:
            self._handle(await self._next_command())

    def _handle(self, command: Command) -> None:
        if self._drivers.revoked(command):
            return
        if command.kind == "respawn":
            if not self._drive.active(command):
                return
            self._respawn()
        else:
            if not self._drive.apply(command, now=asyncio.get_running_loop().time()):
                return
            self._hold_clock()
            self._truck.actuate(self._drive.state, has_driver=bool(self._drive.drivers))

        # Publish after actuation so the autonomy echo reflects the handoff.
        self._publish()

    async def _report_video(self) -> None:
        """Log the published frame rate per rendition.

        A truck whose simulator cannot keep up still publishes, just at a lower
        rate, so nothing else would say so.
        """
        loop = asyncio.get_running_loop()
        published = list(self._video.published)
        since = loop.time()
        while True:
            await asyncio.sleep(REPORT_INTERVAL)
            now = loop.time()
            current = list(self._video.published)
            rates = [(count - before) / (now - since) for count, before in zip(current, published)]
            latencies = self._video.take_capture_publish_latencies()
            if any(rates):
                log.info(
                    "%s: publishing %s",
                    self._truck.name,
                    ", ".join(f"{name}={rate:.1f} fps" for name, rate in zip(self._video.rendition_names, rates)),
                )
                summaries = []
                for name, rate, samples in zip(self._video.rendition_names, rates, latencies):
                    if rate <= 0 or not samples:
                        continue
                    mean, p95, maximum = capture_publish_summary(samples)
                    summaries.append(f"{name} (mean {mean:.1f} ms, p95 {p95:.1f} ms, max {maximum:.1f} ms)")
                if summaries:
                    log.info("%s: capture→publish %s", self._truck.name, ", ".join(summaries))
            published, since = current, now

    async def _publish_telemetry(self) -> None:
        """Republish on a timer so a truck nobody is driving still reports.

        The drive loop publishes only when the gate's accepted state changes,
        and the vehicle's own telemetry moves independently of it: without this
        an autonomous truck would pin its map marker wherever the last driver
        let go of it, and report the pedals it was applying at that moment.

        Unbounded on purpose: a publish that fails raises out of this task and
        into the session's task group rather than being retried, so the timer
        cannot outlive the track it publishes to.

        The tick also drives the handback: a released truck steers itself
        onto a lane before Traffic Manager takes it, and nothing else runs
        often enough to drive it.

        The stuck watchdog rides on the same tick, for every truck but one
        handing back, which engages autonomy within a tick once it slows to
        walking pace. Even a parked tab can keep sending heartbeats.
        """
        while True:
            if not self._clock.running:
                # Parked time must never count towards the stuck watchdog.
                self._stuck.reset()
                await self._clock.wait_running()
            await asyncio.sleep(TELEMETRY_INTERVAL)
            if not self._clock.running:
                continue
            telemetry = self._truck.telemetry()
            if not self._drive.drivers:
                self._truck.release()
            handing_back = not self._drive.drivers and not self._truck.autonomous
            if handing_back:
                self._stuck.reset()
            elif self._stuck.update(telemetry.pose, asyncio.get_running_loop().time()):
                log.warning("%s: no movement in %.0f s, respawning", self._truck.name, STUCK_TIMEOUT)
                self._respawn()
                telemetry = self._truck.telemetry()
            self._publish(telemetry)

    def _respawn(self) -> None:
        """Revoke all active runs so queued heartbeats cannot reclaim the new spawn."""
        self._truck.respawn()
        for name, driver in self._drive.drivers.items():
            self._drivers.revoke(name, driver.identity)
        self._drive = Drive()
        self._stuck.reset()
        self._hold_clock()

    async def _next_command(self) -> Command:
        """An overdue run expires even when another driver keeps the queue full."""
        drivers = self._drive.drivers
        if not drivers:
            return await self._commands.get()

        name, driver = min(drivers.items(), key=lambda item: item[1].updated_at)
        deadline = driver.updated_at + COMMAND_TIMEOUT
        if deadline > asyncio.get_running_loop().time():
            try:
                async with asyncio.timeout_at(deadline):
                    return await self._commands.get()
            except TimeoutError:
                pass
        return Command(kind="watchdog_expired", driver_id=name, identity=driver.identity)

    async def _watch_status_demand(self) -> None:
        """Step the world while anyone subscribes to this truck's status.

        The map draws every truck from `status`, not video, so parking on video
        demand alone froze every marker under an open map. The release is in a
        `finally` so a cancelled watcher cannot leave the world stepping.
        """
        reason = status_hold(self._truck.name)
        while True:
            await self._status.used()
            self._clock.hold(reason)
            try:
                await self._status.unused()
            finally:
                self._clock.release(reason)

    def _hold_clock(self) -> None:
        """Step the world while this truck has a driver, whoever is watching.

        Video demand parks the clock, and the two do not have to agree: a driver
        whose viewer has gone would otherwise steer a frozen world, with every
        command accepted and nothing moving.
        """
        reason = drive_hold(self._truck.name)
        if self._drive.drivers:
            self._clock.hold(reason)
        else:
            self._clock.release(reason)

    def _publish(self, telemetry: Telemetry | None = None) -> None:
        self._status.publish(
            status_payload(
                Status(
                    accepted=self._drive.state,
                    drivers=self._drive.drivers,
                    autonomous=self._truck.autonomous,
                    media_pipeline={
                        name: latency_breakdown(driver.timestamps) for name, driver in self._drive.drivers.items()
                    },
                    location=self._location,
                    map_name=self._map_name,
                    telemetry=self._truck.telemetry() if telemetry is None else telemetry,
                )
            )
        )


__all__ = [
    "COMMAND_TIMEOUT",
    "STUCK_DISTANCE",
    "STUCK_TIMEOUT",
    "TELEMETRY_INTERVAL",
    "StuckDetector",
    "TruckSession",
    "latency_breakdown",
]
