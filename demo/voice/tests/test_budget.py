"""Unit tests for worker-side concurrency and daily UTC budget enforcement."""

from __future__ import annotations

from datetime import UTC, datetime

from moq_voice_demo.budget import Lease, SessionGate, seconds_until_utc_midnight


def _ts(year: int, month: int, day: int, hour: int = 0, minute: int = 0, second: int = 0) -> float:
    return datetime(year, month, day, hour, minute, second, tzinfo=UTC).timestamp()


def test_concurrency_cap_and_release():
    now = _ts(2026, 12, 11, 12, 0, 0)
    gate = SessionGate(max_sessions=2, max_duration_secs=300, daily_budget_secs=3600, wall=lambda: now)

    lease1 = gate.acquire("aaaaaaaaaaaaaaaa")
    lease2 = gate.acquire("bbbbbbbbbbbbbbbb")
    assert isinstance(lease1, Lease)
    assert isinstance(lease2, Lease)
    assert gate.status().busy is True
    assert gate.acquire("cccccccccccccccc") == "busy"
    assert gate.acquire("aaaaaaaaaaaaaaaa") == "busy"

    now += 42.3
    used = gate.release(lease1)
    assert used == 43
    assert gate.status().busy is False
    assert isinstance(gate.acquire("cccccccccccccccc"), Lease)


def test_daily_budget_reserves_up_front_and_refunds_unused():
    now = _ts(2026, 12, 11, 12, 0, 0)
    gate = SessionGate(max_sessions=3, max_duration_secs=300, daily_budget_secs=400, wall=lambda: now)

    lease1 = gate.acquire("aaaaaaaaaaaaaaaa")
    assert isinstance(lease1, Lease)
    assert lease1.duration_secs == 300

    # 100s remain for the day, so a concurrent caller gets clamped to 100s.
    lease2 = gate.acquire("bbbbbbbbbbbbbbbb")
    assert isinstance(lease2, Lease)
    assert lease2.duration_secs == 100
    assert gate.status().budget_exhausted is True
    assert gate.acquire("cccccccccccccccc") == "daily_budget"

    # Releasing lease1 after 20s returns 280s to today's budget.
    now += 20
    assert gate.release(lease1) == 20
    assert gate.status().budget_exhausted is False
    lease3 = gate.acquire("cccccccccccccccc")
    assert isinstance(lease3, Lease)
    assert lease3.duration_secs == 280


def test_daily_budget_resets_at_utc_midnight():
    now = _ts(2026, 12, 11, 23, 54, 0)
    gate = SessionGate(max_sessions=2, max_duration_secs=300, daily_budget_secs=300, wall=lambda: now)

    lease = gate.acquire("aaaaaaaaaaaaaaaa")
    assert isinstance(lease, Lease)
    now += 300
    gate.release(lease)
    assert gate.status().budget_exhausted is True
    assert gate.acquire("bbbbbbbbbbbbbbbb") == "daily_budget"

    # Crossing into 2026-12-12 00:00:00 UTC resets the daily budget.
    now = _ts(2026, 12, 12, 0, 0, 0)
    assert gate.status().budget_exhausted is False
    assert isinstance(gate.acquire("bbbbbbbbbbbbbbbb"), Lease)


def test_seconds_until_utc_midnight():
    assert seconds_until_utc_midnight(_ts(2026, 12, 11, 23, 59, 30)) == 30.0
