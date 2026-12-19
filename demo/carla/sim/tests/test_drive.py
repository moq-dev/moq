"""Single-driver fidelity and shared controls."""

from dataclasses import replace
from itertools import permutations

import pytest

from moq_carla_sim.drive import Command, Drive, DriveState, Gear


def test_first_input_and_direct_shifts_preserve_both_wheel_pedals() -> None:
    gate = Drive()
    assert gate.state == DriveState.stopped()
    for gear in (Gear.FORWARD, Gear.REVERSE, Gear.NEUTRAL):
        state = DriveState(steering=-0.25, throttle=0.9, brake=0.15, gear=gear)
        assert gate.apply(Command("drive", "wheel", state=state), now=0)
        assert gate.state == state


@pytest.mark.parametrize(
    ("other", "expected"),
    [
        (DriveState(1, 1, 0, Gear.FORWARD), DriveState(0, 0.75, 0, Gear.FORWARD)),
        (DriveState(1, 1, 0, Gear.REVERSE), DriveState(0, 0.25, 0, Gear.REVERSE)),
        (DriveState(1, 0.5, 0, Gear.REVERSE), DriveState(0, 0, 0, Gear.NEUTRAL)),
        (DriveState(1, 1, 0.25, Gear.NEUTRAL), DriveState(0, 0.125, 0, Gear.FORWARD)),
        (DriveState(1, 0, 0.5, Gear.NEUTRAL), DriveState(0, 0, 0.25, Gear.NEUTRAL)),
        (DriveState(1, 0, 1, Gear.NEUTRAL), DriveState(0, 0, 0.5, Gear.NEUTRAL)),
    ],
)
def test_signed_drive_and_braking_are_averaged_separately(other: DriveState, expected: DriveState) -> None:
    gate = Drive()
    assert gate.apply(Command("drive", "a", state=DriveState(-4, 0.5, -1, Gear.FORWARD)), now=0)
    assert gate.state == DriveState(-1, 0.5, 0, Gear.FORWARD)
    assert gate.apply(Command("drive", "b", state=other), now=0)
    assert gate.state == expected


def test_three_way_blend_counts_every_driver_once_in_any_order() -> None:
    commands = [
        Command("drive", "a", state=DriveState(1, 1, 0.25, Gear.REVERSE)),
        Command("drive", "b", state=DriveState(2, 9, -1, Gear.REVERSE)),
        Command("drive", "c", state=DriveState(-0.5, 0.5, 0.5, Gear.FORWARD)),
    ]
    for order in permutations(commands):
        gate = Drive()
        for command in order:
            assert gate.apply(command, now=0)
        assert gate.apply(replace(order[0], sequence=2), now=1)
        assert gate.state == DriveState(0.5, 0.25, 0, Gear.REVERSE)


@pytest.mark.parametrize("kind", ["driver_left", "watchdog_expired"])
def test_only_the_matching_run_leaves_and_the_survivor_passes_through(kind: str) -> None:
    gate = Drive()
    wheel = DriveState(0.3, 0.7, 0.1, Gear.REVERSE)
    assert gate.apply(Command("drive", "a", "old"), now=0)
    assert gate.apply(Command("drive", "b", "wheel", state=wheel), now=0)
    assert not gate.apply(Command("drive", "a", "new"), now=0)
    assert not gate.apply(Command(kind, "a", "new"), now=0)
    assert gate.apply(Command(kind, "a", "old"), now=0)
    assert gate.state == wheel
    assert gate.apply(Command("drive", "a", "new"), now=0)
    assert not gate.apply(Command(kind, "a", "old"), now=0)
    assert list(gate.drivers) == ["b", "a"]
    assert gate.apply(Command(kind, "a", "new"), now=0)
    assert gate.apply(Command(kind, "b", "wheel"), now=0)
    assert not gate.drivers
    assert gate.state == DriveState.stopped()


def test_full_truck_still_accepts_heartbeats_and_reuses_vacated_slots() -> None:
    gate = Drive()
    for i in range(16):
        assert gate.apply(Command("drive", str(i)), now=0)
    assert not gate.apply(Command("drive", "extra"), now=0)
    assert gate.apply(Command("drive", "0", sequence=2), now=1)
    assert gate.drivers["0"].sequence == 2
    assert gate.apply(Command("driver_left", "1"), now=1)
    assert gate.apply(Command("drive", "extra"), now=1)
    assert len(gate.drivers) == 16
