"""Unit tests for request matching, session lifecycle, and status transitions."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import moq
import pytest

from moq_voice_demo.bot import SessionSpec
from moq_voice_demo.config import Config
from moq_voice_demo.main import StatusPublisher, VoiceWorker, parse_request_id


@pytest.mark.parametrize(
    ("path", "expected"),
    [
        ("viewer/voice/abcdef0123456789.hang", "abcdef0123456789"),
        ("viewer/voice/abcdef0123456789.hang/extra.hang", None),
        ("viewer/voice/UPPERCASE0123456.hang", None),
        ("viewer/voice/short.hang", None),
        ("viewer/voice/status", None),
        ("other/voice/abcdef0123456789.hang", None),
    ],
)
def test_parse_request_id(path: str, expected: str | None):
    assert parse_request_id("viewer/voice", path) == expected


def _present(path: str):
    return moq.AnnounceEventPresent(SimpleNamespace(prefix=path))


def _absent(path: str):
    return moq.AnnounceEventAbsent(SimpleNamespace(prefix=path))


async def test_worker_admits_cancels_on_absent_and_updates_status():
    started = asyncio.Event()
    cancelled = asyncio.Event()
    seen: list[SessionSpec] = []

    async def fake_runner(spec: SessionSpec) -> None:
        seen.append(spec)
        started.set()
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            cancelled.set()
            raise

    cfg = Config.from_environ({"VOICE_MAX_SESSIONS": "1"}, fake=True)
    worker = VoiceWorker(cfg, system_prompt="prompt", greeting="hi", runner=fake_runner, wall=lambda: 1_700_000_000.0)
    broadcast = moq.BroadcastProducer()
    status_pub = StatusPublisher(broadcast)
    worker._status_pub = status_pub

    worker.handle_event(_present("viewer/voice/aaaaaaaaaaaaaaaa.hang"))
    await started.wait()
    assert len(seen) == 1
    assert seen[0].request_path == "viewer/voice/aaaaaaaaaaaaaaaa.hang"
    assert seen[0].response_path == "voice/aaaaaaaaaaaaaaaa.hang"
    assert status_pub._producer.values[-1][0]["active"] == 1  # type: ignore[index]
    assert status_pub._producer.values[-1][0]["busy"] is True  # type: ignore[index]

    # Second caller at capacity is refused without launching a second runner.
    worker.handle_event(_present("viewer/voice/bbbbbbbbbbbbbbbb.hang"))
    await asyncio.sleep(0)
    assert len(seen) == 1

    # Unannouncing cancels the active session and clears busy status.
    worker.handle_event(_absent("viewer/voice/aaaaaaaaaaaaaaaa.hang"))
    await cancelled.wait()
    await asyncio.sleep(0)
    assert status_pub._producer.values[-1][0]["active"] == 0  # type: ignore[index]
    assert status_pub._producer.values[-1][0]["busy"] is False  # type: ignore[index]

    await worker.close()
