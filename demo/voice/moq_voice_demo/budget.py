"""Worker-side concurrency and daily UTC budget enforcement."""

from __future__ import annotations

import math
import time
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import Literal

RefusalReason = Literal["busy", "daily_budget"]

# Refuse a new session rather than granting a sub-minute call right before the daily cap.
MIN_GRANT_SECS = 30


def _utc_day(now: float) -> str:
    return datetime.fromtimestamp(now, tz=UTC).strftime("%Y-%m-%d")


def seconds_until_utc_midnight(now: float) -> float:
    """Seconds until the next 00:00 UTC rollover."""
    current = datetime.fromtimestamp(now, tz=UTC)
    tomorrow = (current + timedelta(days=1)).replace(hour=0, minute=0, second=0, microsecond=0)
    return max(1.0, (tomorrow - current).total_seconds())


@dataclass(frozen=True)
class Lease:
    """A granted session slot and its reserved time window."""

    session_id: str
    day: str
    started_at: float
    reserved_secs: int
    duration_secs: int


@dataclass(frozen=True)
class GateStatus:
    """Snapshot published on `voice/status` so browsers see availability over MoQ."""

    active: int
    max_sessions: int
    busy: bool
    budget_exhausted: bool
    max_duration_secs: int

    def to_payload(self) -> dict[str, int | bool]:
        return {
            "active": self.active,
            "max": self.max_sessions,
            "busy": self.busy,
            "budget_exhausted": self.budget_exhausted,
            "max_duration_secs": self.max_duration_secs,
        }


class SessionGate:
    """Bound active sessions and aggregate connected seconds per UTC day.

    Each admitted session reserves its maximum duration up front against its
    start UTC day, and returns unused seconds when it finishes. That keeps
    concurrent sessions from overshooting the daily cap without holding any
    per-caller history beyond active sessions.
    """

    def __init__(
        self,
        *,
        max_sessions: int,
        max_duration_secs: int,
        daily_budget_secs: int,
        wall: Callable[[], float] = time.time,
    ) -> None:
        if max_sessions < 1 or max_duration_secs < 1 or daily_budget_secs < 1:
            raise ValueError("session limits must be positive")
        self._max_sessions = max_sessions
        self._max_duration_secs = max_duration_secs
        self._daily_budget_secs = daily_budget_secs
        self._wall = wall
        self._active: dict[str, Lease] = {}
        self._day: str = _utc_day(wall())
        self._spent_secs: int = 0

    def _roll_day(self, now: float) -> str:
        today = _utc_day(now)
        if today != self._day:
            self._day = today
            self._spent_secs = 0
        return today

    def _reserved_today(self, today: str) -> int:
        return sum(lease.reserved_secs for lease in self._active.values() if lease.day == today)

    def _remaining_today(self, today: str) -> int:
        return max(0, self._daily_budget_secs - self._spent_secs - self._reserved_today(today))

    def status(self, now: float | None = None) -> GateStatus:
        """Current capacity snapshot for `voice/status`."""
        ts = self._wall() if now is None else now
        today = self._roll_day(ts)
        remaining = self._remaining_today(today)
        min_needed = min(MIN_GRANT_SECS, self._max_duration_secs, self._daily_budget_secs)
        budget_exhausted = remaining < min_needed
        active = len(self._active)
        busy = active >= self._max_sessions
        return GateStatus(
            active=active,
            max_sessions=self._max_sessions,
            busy=busy,
            budget_exhausted=budget_exhausted,
            max_duration_secs=self._max_duration_secs,
        )

    def acquire(self, session_id: str, now: float | None = None) -> Lease | RefusalReason:
        """Claim a slot and reserve time, or return the refusal reason."""
        ts = self._wall() if now is None else now
        today = self._roll_day(ts)
        if session_id in self._active or len(self._active) >= self._max_sessions:
            return "busy"
        remaining = self._remaining_today(today)
        min_needed = min(MIN_GRANT_SECS, self._max_duration_secs, self._daily_budget_secs)
        if remaining < min_needed:
            return "daily_budget"
        duration = min(self._max_duration_secs, remaining)
        lease = Lease(
            session_id=session_id,
            day=today,
            started_at=ts,
            reserved_secs=duration,
            duration_secs=duration,
        )
        self._active[session_id] = lease
        return lease

    def release(self, lease: Lease, now: float | None = None) -> int:
        """Release a session slot and charge only the seconds actually used."""
        current = self._active.pop(lease.session_id, None)
        if current is None:
            return 0
        ts = self._wall() if now is None else now
        today = self._roll_day(ts)
        elapsed = max(0, min(current.reserved_secs, math.ceil(max(0.0, ts - current.started_at))))
        if current.day == today:
            self._spent_secs = min(self._daily_budget_secs, self._spent_secs + elapsed)
        return elapsed
