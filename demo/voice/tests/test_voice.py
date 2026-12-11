"""Unit tests for the voice.json v2 timeline window and word placement."""

from __future__ import annotations

from unittest.mock import Mock

import moq
import pytest
from pipecat.frames.frames import (
    InterruptionFrame,
    OutputAudioRawFrame,
    TTSStartedFrame,
    TTSStoppedFrame,
)

from moq_voice_demo.voice import AgentWords, UserTrack, VoiceTimeline, _legacy_timestamp_us


def _broadcast_now() -> moq.Timestamp:
    return moq.Timestamp(0, 1_000)


def _rows(window: Mock) -> list[dict]:
    return [call.args[0] for call in window.push.call_args_list]


def test_arrivals_preserve_order_and_floor_ticks():
    window = Mock()
    clock = iter([1_000, 1_005, 1_040])
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: next(clock))
    timeline.track("mic", 48_000)
    timeline.arrival("mic", 90_000)
    timeline.arrival("mic", 70_000)
    arrivals = _rows(window)
    assert [(row["version"], row["media_ticks"], row["arrival_ns"]) for row in arrivals] == [
        (2, 4_320, 5),
        (2, 3_360, 40),
    ]
    assert [row["sequence"] for row in arrivals] == [0, 1]


def test_boundary_pops_records_before_latest_exchange():
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 0)
    timeline.track("mic", 1_000)
    timeline.arrival("mic", 100_000)  # idx 0
    timeline.vad("mic", True, 100, 10, 0)  # idx 1 -> _speech=0
    timeline.turn("mic", True, 100, 0)  # idx 2 -> _user_start=0
    timeline.turn("mic", False, 200, 0)  # idx 3 -> boundary (min start 0, pops 0)
    timeline.llm("request", 0)  # idx 4 -> _agent_start=4
    timeline.tts("end", "c1", 0)  # idx 5 -> boundary (min(0, 4) = 0)

    timeline.arrival("mic", 500_000)  # idx 6
    timeline.vad("mic", True, 500, 10, 0)  # idx 7 -> _speech=6
    timeline.turn("mic", True, 500, 0)  # idx 8 -> _user_start=6
    timeline.turn("mic", False, 600, 0)  # idx 9 -> boundary (min(6, 4) = 4 -> pops 4)

    assert len(window.pop.call_args_list) == 1
    assert window.pop.call_args_list[0].args[0] == 4


def test_agent_words_map_onto_published_track_and_drop_on_interruption():
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 0)
    agent = AgentWords(timeline)

    agent.pushed(TTSStartedFrame(context_id="ctx-1"))
    frame = OutputAudioRawFrame(id=1, audio=b"\x00\x00" * 4_800, sample_rate=48_000, num_channels=1)
    agent.published(frame, "bot-audio", 1_000_000)
    agent.pushed(frame)
    agent.words("ctx-1", [("hello", 0.0, 0.05), ("cut", 0.05, 0.20)])
    agent.pushed(InterruptionFrame())
    agent.pushed(TTSStoppedFrame(context_id="ctx-1"))

    words = [row for row in _rows(window) if row["type"] == "word"]
    assert len(words) == 1
    assert words[0]["text"] == "hello"
    assert words[0]["track"] == "bot-audio"
    assert words[0]["start_ticks"] == 48_000
    assert words[0]["end_ticks"] == 50_400


def test_user_track_buffers_words_until_timescale_known():
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 100)
    user = UserTrack(timeline)
    user.words([("hi", 1_000_000_000, 1_250_000_000)], final=True)
    assert _rows(window) == []
    user.track("mic", 48_000)
    (word,) = _rows(window)
    assert (word["speaker"], word["text"], word["start_ticks"], word["end_ticks"]) == ("user", "hi", 48_000, 60_000)


def test_legacy_timestamp_varint_decoding():
    # 1-byte varint 42 followed by payload.
    assert _legacy_timestamp_us(bytes([42, 0xFF])) == 42
    # Timestamp-only frame returns None.
    assert _legacy_timestamp_us(bytes([42])) is None
    with pytest.raises(ValueError, match="no legacy timestamp"):
        _legacy_timestamp_us(b"")
