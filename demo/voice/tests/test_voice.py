"""Unit tests for the voice.json v2 timeline window and word placement."""

from __future__ import annotations

import asyncio
from unittest.mock import AsyncMock, Mock

import moq
import pytest
from pipecat.frames.frames import (
    InputAudioRawFrame,
    InterruptionFrame,
    LLMContextFrame,
    LLMTextFrame,
    OutputAudioRawFrame,
    TTSStartedFrame,
    TTSStoppedFrame,
    UserStartedSpeakingFrame,
)
from pipecat.processors.frame_processor import FrameDirection

from moq_voice_demo import bot, voice
from moq_voice_demo.bot import _FakeLLM, _FakeSTT, _FakeTTS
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


def test_arrivals_stop_at_the_window_bound_until_a_turn_ends(monkeypatch):
    monkeypatch.setattr(voice, "_MAX_ARRIVALS", 2)
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 0)
    timeline.track("mic", 1_000)
    for ts in (1_000, 2_000, 3_000):
        timeline.arrival("mic", ts)
    assert [row["media_ticks"] for row in _rows(window)] == [1, 2]

    timeline.turn("mic", True, 3, 0)
    timeline.turn("mic", False, 3, 0)
    timeline.arrival("mic", 4_000)
    assert _rows(window)[-1]["media_ticks"] == 4


class _Group:
    def __init__(self, frames: list[bytes], error: Exception | None = None) -> None:
        self._frames, self._error = frames, error

    def __aiter__(self):
        return self._iter()

    async def _iter(self):
        for payload in self._frames:
            yield Mock(payload=payload)
        if self._error is not None:
            raise self._error


async def test_failed_group_is_a_gap_not_the_end_of_arrivals():
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 0)
    timeline.track("mic", 1_000_000)
    await timeline._stamp_group("mic", _Group([bytes([10, 0])], RuntimeError("group expired")))
    await timeline._stamp_group("mic", _Group([bytes([20, 0])]))
    assert [row["media_ticks"] for row in _rows(window)] == [10, 20]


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


@pytest.mark.parametrize("hang_up", [True, False])
async def test_fake_llm_follow_up(monkeypatch, hang_up):
    sleeping = asyncio.get_running_loop().create_future()
    resume = asyncio.Event()

    async def delay(_seconds: float) -> None:
        sleeping.set_result(asyncio.current_task())
        await resume.wait()

    monkeypatch.setattr(bot, "asyncio", Mock(sleep=delay))
    llm = _FakeLLM()
    llm.push_frame = AsyncMock()
    await llm.process_frame(LLMContextFrame(), FrameDirection.DOWNSTREAM)
    follow_up = await sleeping
    await llm.process_frame(InterruptionFrame(), FrameDirection.DOWNSTREAM)
    if not hang_up:
        resume.set()
        await follow_up

    await llm.cleanup()
    assert follow_up.cancelled() is hang_up
    replies = [call.args[0].text for call in llm.push_frame.await_args_list if isinstance(call.args[0], LLMTextFrame)]
    expected = [1] if hang_up else [1, 2]
    assert replies == [bot._fake_reply(n) for n in expected]


async def test_fake_tts_emits_timed_agent_words_in_voice_window(monkeypatch):
    async def _no_sleep(_seconds: float) -> None:
        return None

    monkeypatch.setattr(bot.asyncio, "sleep", _no_sleep)

    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 0)
    agent = AgentWords(timeline)

    tts = _FakeTTS()
    tts.sample_rate = 48_000  # type: ignore[attr-defined]

    # Mirror pinned Pipecat's TTSService.add_word_timestamps contract: omitted word_ends become None.
    async def _add_word_timestamps(
        word_times: list[tuple[str, float]],
        context_id: str | None = None,
        *,
        word_ends: list[float] | None = None,
    ) -> None:
        if word_ends is not None and len(word_ends) != len(word_times):
            raise ValueError(f"{len(word_ends)} word ends for {len(word_times)} words")
        ends: list[float | None] = list(word_ends) if word_ends is not None else [None] * len(word_times)
        agent.words(context_id, [(word, start, end) for (word, start), end in zip(word_times, ends)])

    tts.add_word_timestamps = _add_word_timestamps  # type: ignore[attr-defined]

    agent.pushed(TTSStartedFrame(context_id="ctx-fake"))
    timestamp_us = 0
    frame_id = 0
    async for frame in tts.run_tts("r1w0 r1w1.", "ctx-fake"):
        frame_id += 1
        frame.id = frame_id
        agent.published(frame, "bot-audio", timestamp_us)
        agent.pushed(frame)
        samples = len(frame.audio) // (2 * frame.num_channels)
        timestamp_us += samples * 1_000_000 // frame.sample_rate
    agent.pushed(TTSStoppedFrame(context_id="ctx-fake"))

    words = [row for row in _rows(window) if row["type"] == "word"]
    assert [(w["speaker"], w["track"], w["text"], w["start_ticks"], w["end_ticks"]) for w in words] == [
        ("agent", "bot-audio", "r1w0", 0, 11_520),
        ("agent", "bot-audio", "r1w1.", 14_400, 25_920),
    ]


async def test_fake_stt_emits_timed_caller_words_in_voice_window():
    window = Mock()
    timeline = VoiceTimeline(window, _broadcast_now, clock_ns=lambda: 500)
    user = UserTrack(timeline)
    user.track("mic", 48_000)

    stt = _FakeSTT()

    async def _call_event_handler(event: str, words: list[tuple[str, int | None, int | None]]) -> None:
        assert event == "on_word_timestamps"
        user.words(words, final=True)

    stt._call_event_handler = _call_event_handler  # type: ignore[attr-defined]

    pcm_20ms = b"\x00\x00" * 960
    for i in range(15):
        await stt.process_frame(
            InputAudioRawFrame(audio=pcm_20ms, sample_rate=48_000, num_channels=1, pts=1_000_000_000 + i * 20_000_000),
            FrameDirection.DOWNSTREAM,
        )
    await stt.process_frame(UserStartedSpeakingFrame(), FrameDirection.DOWNSTREAM)

    words = [row for row in _rows(window) if row["type"] == "word"]
    assert [(w["speaker"], w["track"], w["text"], w["start_ticks"], w["end_ticks"]) for w in words] == [
        ("user", "mic", "tell", 48_000, 52_800),
        ("user", "mic", "me", 52_800, 57_600),
        ("user", "mic", "more", 57_600, 62_400),
    ]
