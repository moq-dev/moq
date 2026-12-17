"""Blend the latest sanitized controls from each active driver run."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, replace
from enum import Enum
from math import fsum
from typing import Literal

# Bound both the blend and the per-driver status echo on a public truck.
MAX_DRIVERS = 16


class Gear(str, Enum):
    """Transmission gear, as the `control` and `status` tracks spell it."""

    NEUTRAL = "neutral"
    FORWARD = "forward"
    REVERSE = "reverse"


def _clamp(value: float, low: float, high: float) -> float:
    return max(low, min(high, value))


@dataclass(frozen=True)
class DriveState:
    """The actuation request: what the truck has been asked to do right now.

    The defaults are the safe resting state: stopped, brake on, neutral.
    """

    steering: float = 0.0
    throttle: float = 0.0
    brake: float = 1.0
    gear: Gear = Gear.NEUTRAL

    def sanitized(self) -> DriveState:
        """Clamp analog axes into range.

        A misbehaving or malicious driver must never be able to request
        out-of-range actuation.
        """
        return replace(
            self,
            steering=_clamp(self.steering, -1.0, 1.0),
            throttle=_clamp(self.throttle, 0.0, 1.0),
            brake=_clamp(self.brake, 0.0, 1.0),
        )

    @property
    def signed_throttle(self) -> float:
        if self.gear is Gear.NEUTRAL:
            return 0.0
        return self.throttle if self.gear is Gear.FORWARD else -self.throttle

    @staticmethod
    def stopped() -> DriveState:
        """The all-stop state reported when no driver is connected."""
        return DriveState()


@dataclass(frozen=True)
class TimestampEntry:
    """One media-clock timestamp from the driver, in milliseconds."""

    label: str
    ts: float


CommandKind = Literal[
    "drive",
    "estop",
    "reset_estop",
    "respawn",
    "driver_left",
    "watchdog_expired",
]


@dataclass(frozen=True)
class Command:
    """A parsed driver command with the originating driver attached.

    `drive`, `estop`, `reset_estop`, and `respawn` arrive on the wire;
    `driver_left` and `watchdog_expired` are synthesized locally.

    `driver_id` is the driver's path segment, which `status` echoes. `identity`
    names the run that sent it, one per publisher identity serving the path: the
    same id under another identity is a different run.
    """

    kind: CommandKind
    driver_id: str
    identity: str | None = None
    sequence: int = 0
    state: DriveState | None = None
    timestamps: tuple[TimestampEntry, ...] = ()


@dataclass(frozen=True)
class Driver:
    """One active run and its last accepted input."""

    identity: str | None
    state: DriveState
    sequence: int
    timestamps: tuple[TimestampEntry, ...]
    updated_at: float


class Drive:
    """One run per path, in join order so a heartbeat never changes the legacy driver."""

    def __init__(self) -> None:
        self._drivers: dict[str, Driver] = {}
        self.state = DriveState.stopped()

    @property
    def drivers(self) -> Mapping[str, Driver]:
        return self._drivers

    def active(self, command: Command) -> bool:
        driver = self._drivers.get(command.driver_id)
        return driver is not None and driver.identity == command.identity

    def apply(self, command: Command, *, now: float) -> bool:
        """Only drive frames refresh a run. Legacy stop/reset frames are inert."""
        if command.kind == "drive":
            if command.driver_id in self._drivers:
                if not self.active(command):
                    return False
            elif len(self._drivers) >= MAX_DRIVERS:
                return False
            self._drivers[command.driver_id] = Driver(
                identity=command.identity,
                state=(command.state or DriveState.stopped()).sanitized(),
                sequence=command.sequence,
                timestamps=command.timestamps,
                updated_at=now,
            )
        elif command.kind in ("driver_left", "watchdog_expired") and self.active(command):
            del self._drivers[command.driver_id]
        else:
            return False

        self.state = self._blend()
        return True

    def _blend(self) -> DriveState:
        count = len(self._drivers)
        if not count:
            return DriveState.stopped()
        if count == 1:
            # A wheel can legitimately request both pedals at once.
            return next(iter(self._drivers.values())).state

        states = [driver.state for driver in self._drivers.values()]
        steering = fsum(state.steering for state in states) / count
        brake = fsum(state.brake for state in states) / count
        drive = fsum(state.signed_throttle for state in states) / count
        if abs(drive) > brake:
            gear = Gear.FORWARD if drive > 0 else Gear.REVERSE
            return DriveState(steering, abs(drive) - brake, 0.0, gear).sanitized()
        return DriveState(steering, 0.0, brake, Gear.NEUTRAL).sanitized()
