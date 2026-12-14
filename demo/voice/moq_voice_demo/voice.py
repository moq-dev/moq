"""The demo's voice.json v2 window records and Pipecat pipeline observer.

Records arrival times, word spans, VAD/turn transitions, LLM/TTS timing,
published audio spans, and barge-in track retirements on a `moq-json` window
track so the browser can draw packet-level timing for the current exchange.
"""

from __future__ import annotations

import asyncio
import math
from collections import deque
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import timedelta
from time import monotonic_ns
from typing import Any, Literal

import moq
from loguru import logger
from moq.json import WindowProducer
from moq.publish import BroadcastProducer
from moq.subscribe import GroupConsumer, TrackConsumer
from moq.types import Subscription
from pipecat.frames.frames import (
    Frame,
    InputAudioRawFrame,
    InterruptionFrame,
    LLMFullResponseEndFrame,
    LLMFullResponseStartFrame,
    LLMTextFrame,
    OutputAudioRawFrame,
    TTSAudioRawFrame,
    TTSStartedFrame,
    TTSStoppedFrame,
    UserStartedSpeakingFrame,
    UserStoppedSpeakingFrame,
    VADUserStartedSpeakingFrame,
    VADUserStoppedSpeakingFrame,
)
from pipecat.observers.base_observer import BaseObserver, FrameProcessed, FramePushed
from pipecat.processors.frame_processor import FrameDirection
from pipecat.transports.moq.transport import (
    OPUS_SAMPLE_RATE,
    MOQTrack,
    MOQTrackType,
    MOQTransport,
)

# Every group the publisher still holds; its own max age clamps this. The
# default budget of zero skips a group as soon as a newer one exists, which
# hides the late frames the arrival records exist to show.
_EVERY_GROUP = timedelta(microseconds=(1 << 53) - 1)

# A joiner whose open group has grown past the window it restates asks for a
# fresh one, so it never replays more than about twice the window.
_REFRESH = moq.TrackRefresh(ratio=1)

# voice.json's ticks per second: every edit is stamped at a whole millisecond.
_TIMESCALE = 1_000

# Arrival records stay in the window until a turn ends, which an open mic or a
# flooding caller may never do. Ten minutes of 20 ms frames, twice the default
# call limit, covers any real exchange; later frames go unstamped so one caller
# cannot grow the shared worker's memory.
_MAX_ARRIVALS = 30_000


def raw_subscription() -> Subscription:
    """The arrival observer's subscription: late groups are delivered, not skipped."""
    return Subscription(delay=moq.Delay(max=_EVERY_GROUP))


class VoiceTimeline:
    """Own one demo session's voice.json window and stamp arrivals on the agent's clock.

    The window holds the latest statement on each side. At each utterance
    boundary (a user turn ends, or a TTS context ends) it cuts the group and
    pops every record before the earlier of the two latest statement starts.
    """

    def __init__(
        self,
        window: WindowProducer,
        broadcast_now: Callable[[], moq.Timestamp],
        *,
        clock_ns: Callable[[], int] = monotonic_ns,
    ) -> None:
        self._window = window
        self._broadcast_now = broadcast_now
        self._clock_ns = clock_ns
        self._epoch_ns = clock_ns()
        self._sequence = 0
        self._stamped: int | None = None
        self._timescales: dict[str, int] = {}
        self._pushed = 0
        self._popped = 0
        self._arrivals: deque[tuple[int, str, int]] = deque()
        self._speech: int | None = None
        self._user_start: int | None = None
        self._agent_start: int | None = None

    @classmethod
    def publish(cls, broadcast: BroadcastProducer) -> VoiceTimeline:
        info = moq.TrackInfo(refresh=_REFRESH, timescale=_TIMESCALE, max_age=None)
        window = WindowProducer(broadcast.publish_track("voice.json", info))
        return cls(window, moq.media.CatalogProducer(broadcast).now)

    def track(self, track: str, timescale: int) -> None:
        """Register a track's media ticks per second; every record naming it carries them."""
        if not isinstance(track, str) or not track or type(timescale) is not int or timescale <= 0:
            raise ValueError("voice tracks require a name and a positive integer timescale")
        known = self._timescales.get(track)
        if known is not None and known != timescale:
            raise ValueError(f"voice track {track!r} already has timescale {known}")
        self._timescales[track] = timescale

    def now_ns(self) -> int:
        """Nanoseconds since this timeline started, on the agent's monotonic clock."""
        now = self._clock_ns() - self._epoch_ns
        if now < 0:
            raise ValueError("voice clock moved backwards")
        return now

    def ago_ns(self, elapsed_ns: int) -> int:
        """Timeline time of an event that happened `elapsed_ns` ago."""
        at_ns = self.now_ns() - elapsed_ns
        if at_ns < 0:
            raise ValueError("voice event predates its timeline")
        return at_ns

    def arrival(self, track: str, timestamp_us: int) -> None:
        """Stamp a raw frame immediately on delivery, before decoder or VAD."""
        self._validate_time(track, timestamp_us)
        if len(self._arrivals) >= _MAX_ARRIVALS:
            return
        media_ticks = timestamp_us * self._timescales[track] // 1_000_000
        index = self._push(
            "arrival",
            sequence=self._sequence,
            **self._on(track),
            media_ticks=media_ticks,
            arrival_ns=self.now_ns(),
        )
        self._arrivals.append((index, track, media_ticks))
        self._sequence += 1

    def word(
        self,
        speaker: Literal["user", "agent"],
        track: str,
        text: str,
        start_ticks: int,
        end_ticks: int,
        at_ns: int | None = None,
    ) -> None:
        """Append an authoritative word span mapped onto its track's ticks."""
        self._validate_span(track, text, start_ticks, end_ticks)
        if speaker not in ("user", "agent") or (speaker == "user") != (at_ns is not None):
            raise ValueError("invalid voice word speaker")
        fields: dict[str, Any] = {}
        if at_ns is not None:
            self._validate_at(at_ns)
            fields["at_ns"] = at_ns
        self._push(
            "word",
            speaker=speaker,
            **self._on(track),
            text=text,
            start_ticks=start_ticks,
            end_ticks=end_ticks,
            **fields,
        )

    def interim(self, track: str, text: str, start_ticks: int, end_ticks: int, at_ns: int) -> None:
        """Append a user word as an interim STT result heard it."""
        self._validate_span(track, text, start_ticks, end_ticks)
        self._validate_at(at_ns)
        self._push(
            "interim",
            **self._on(track),
            text=text,
            start_ticks=start_ticks,
            end_ticks=end_ticks,
            at_ns=at_ns,
        )

    def vad(self, track: str, speaking: bool, media_ticks: int, confirm_ticks: int, at_ns: int) -> None:
        """Append a raw VAD transition decided at `media_ticks` of the request track."""
        self._validate_time(track, media_ticks)
        self._validate_time(track, confirm_ticks)
        self._validate_at(at_ns)
        if type(speaking) is not bool:
            raise ValueError("voice VAD state must be a bool")
        index = self._push(
            "vad",
            **self._on(track),
            speaking=speaking,
            media_ticks=media_ticks,
            confirm_ticks=confirm_ticks,
            at_ns=at_ns,
        )
        if speaking:
            began = media_ticks - confirm_ticks
            self._speech = next((i for i, t, ticks in self._arrivals if t == track and ticks >= began), index)

    def turn(self, track: str, speaking: bool, media_ticks: int, at_ns: int) -> None:
        """Append a user turn decision made with the request track heard to `media_ticks`."""
        self._validate_time(track, media_ticks)
        self._validate_at(at_ns)
        if type(speaking) is not bool:
            raise ValueError("voice turn state must be a bool")
        index = self._push("turn", **self._on(track), speaking=speaking, media_ticks=media_ticks, at_ns=at_ns)
        if speaking:
            self._user_start = index if self._speech is None else self._speech
        else:
            self._boundary()
        self._speech = None

    def llm(self, event: Literal["request", "first_text", "end"], at_ns: int) -> None:
        self._validate_at(at_ns)
        if event not in ("request", "first_text", "end"):
            raise ValueError(f"unknown voice LLM event {event!r}")
        index = self._push("llm", event=event, at_ns=at_ns)
        if event == "request":
            self._agent_start = index

    def tts(
        self,
        event: Literal["request", "first_audio", "end"],
        context: str | None,
        at_ns: int,
    ) -> None:
        self._validate_at(at_ns)
        if event not in ("request", "first_audio", "end"):
            raise ValueError(f"unknown voice TTS event {event!r}")
        if context is not None and (not isinstance(context, str) or not context):
            raise ValueError("a voice TTS context must be a nonempty string")
        self._push("tts", event=event, context=context, at_ns=at_ns)
        if event == "end":
            self._boundary()

    def published(self, track: str, start_ticks: int, end_ticks: int, at_ns: int) -> None:
        """Append the media span of one reply audio chunk and when it was published."""
        self._validate_time(track, start_ticks)
        self._validate_time(track, end_ticks)
        self._validate_at(at_ns)
        if end_ticks <= start_ticks:
            raise ValueError("invalid voice publish span")
        self._push(
            "publish",
            **self._on(track),
            start_ticks=start_ticks,
            end_ticks=end_ticks,
            at_ns=at_ns,
        )

    def retire(self, track: str, unplayed_ticks: int, at_ns: int) -> None:
        """Append a barge-in's retirement of a reply track still holding unplayed audio."""
        self._validate_time(track, unplayed_ticks)
        self._validate_at(at_ns)
        self._push("retire", **self._on(track), unplayed_ticks=unplayed_ticks, at_ns=at_ns)

    async def arrivals(self, track: str, audio: Any, raw: TrackConsumer) -> None:
        """Stamp every request frame as its group lands; cancel on EOF or failure."""
        async with raw:
            if not audio.container.is_legacy():
                raise ValueError("voice arrivals decode only the legacy container")
            self.track(track, audio.sample_rate)
            async with asyncio.TaskGroup() as groups:
                async for group in raw.groups_as_arrived():
                    task = groups.create_task(self._stamp_group(track, group))
                    task.add_done_callback(lambda _, group=group: group.cancel())

    async def _stamp_group(self, track: str, group: GroupConsumer) -> None:
        try:
            async for frame in group:
                timestamp_us = _legacy_timestamp_us(frame.payload)
                if timestamp_us is not None:
                    self.arrival(track, timestamp_us)
        except Exception as e:
            # A group that expires or arrives malformed is a gap; later groups still count.
            logger.debug(f"voice arrivals skipped a group: {e}")

    def finish(self) -> None:
        self._window.finish()

    def _push(self, kind: str, **fields: Any) -> int:
        self._window.push({"version": 2, "type": kind, **fields}, self._stamp())
        index = self._pushed
        self._pushed += 1
        return index

    def _stamp(self) -> moq.Timestamp:
        now = self._broadcast_now()
        if now.scale is None:
            raise ValueError("the broadcast clock has no timescale")
        ticks = now.value * _TIMESCALE // now.scale
        if self._stamped is not None and ticks <= self._stamped:
            ticks = self._stamped + 1
        self._stamped = ticks
        return moq.Timestamp(ticks, _TIMESCALE)

    def _on(self, track: str) -> dict[str, Any]:
        return {"track": track, "timescale": self._timescales[track]}

    def _boundary(self) -> None:
        """Close the exchange so far, keeping only each side's latest statement."""
        self._window.cut()
        starts = [s for s in (self._user_start, self._agent_start) if s is not None]
        if not starts or min(starts) <= self._popped:
            return
        count = min(starts) - self._popped
        self._window.pop(count, self._stamp())
        self._popped += count
        while self._arrivals and self._arrivals[0][0] < self._popped:
            self._arrivals.popleft()

    def _validate_time(self, track: str, value: int) -> None:
        if not isinstance(track, str) or track not in self._timescales:
            raise ValueError(f"voice track {track!r} has no registered timescale")
        if type(value) is not int or value < 0:
            raise ValueError("voice media times must be nonnegative integers")

    def _validate_span(self, track: str, text: str, start_ticks: int, end_ticks: int) -> None:
        self._validate_time(track, start_ticks)
        self._validate_time(track, end_ticks)
        if not isinstance(text, str) or not text or end_ticks <= start_ticks:
            raise ValueError("invalid voice word span")

    @staticmethod
    def _validate_at(at_ns: int) -> None:
        if type(at_ns) is not int or at_ns < 0:
            raise ValueError("voice agent times must be nonnegative integers")


def _legacy_timestamp_us(payload: bytes) -> int | None:
    """The legacy container's media timestamp, or None for a timestamp-only frame."""
    if not payload:
        raise ValueError("voice request frame has no legacy timestamp")
    size = 1 << (payload[0] >> 6)
    if len(payload) < size:
        raise ValueError("voice request frame has a truncated legacy timestamp")
    timestamp_us = int.from_bytes(payload[:size], "big") & ((1 << (8 * size - 2)) - 1)
    return None if len(payload) == size else timestamp_us


@dataclass(frozen=True)
class _Chunk:
    offset: int
    samples: int
    rate: int
    track: str
    timestamp_us: int


@dataclass
class _Context:
    chunks: list[_Chunk] = field(default_factory=list)
    samples: int = 0
    rate: int = 0
    words: deque[tuple[str, float, float | None]] = field(default_factory=deque)


class AgentWords:
    """Place TTS word timings on the bot audio track their audio was published to."""

    def __init__(self, timeline: VoiceTimeline) -> None:
        self._timeline = timeline
        self._published: dict[int, tuple[str, int]] = {}
        self._contexts: dict[str, _Context] = {}
        self._current: _Context | None = None

    def published(self, frame: OutputAudioRawFrame, track: str, timestamp_us: int) -> None:
        self._timeline.track(track, OPUS_SAMPLE_RATE)
        self._published[frame.id] = (track, timestamp_us)

    def words(self, context_id: str | None, words: list[tuple[str, float, float | None]]) -> None:
        if context_id is None:
            return
        context = self._contexts.setdefault(context_id, _Context())
        context.words.extend(words)
        self._place(context)

    def pushed(self, frame: Frame) -> None:
        """Follow one frame the output pushed downstream, in output order."""
        if isinstance(frame, TTSStartedFrame):
            context_id = frame.context_id
            if context_id is None:
                self._current = None
                self._contexts = {}
            else:
                self._current = self._contexts.get(context_id, _Context())
                self._contexts = {context_id: self._current}
        elif isinstance(frame, OutputAudioRawFrame):
            published = self._published.pop(frame.id, None)
            context = self._current
            if context is None:
                return
            samples = len(frame.audio) // (2 * frame.num_channels)
            if published is not None:
                track, timestamp_us = published
                context.chunks.append(_Chunk(context.samples, samples, frame.sample_rate, track, timestamp_us))
            context.samples += samples
            context.rate = frame.sample_rate
            self._place(context)
        elif isinstance(frame, TTSStoppedFrame):
            self._current = None
        elif isinstance(frame, InterruptionFrame):
            self._contexts = {k: c for k, c in self._contexts.items() if c.samples == 0}
            self._current = None

    def _place(self, context: _Context) -> None:
        while context.words:
            text, start_s, end_s = context.words[0]
            if end_s is None:
                context.words.popleft()
                continue
            start = self._locate(context, start_s, end=False)
            end = self._locate(context, end_s, end=True)
            pending = not context.rate or end_s * context.rate > context.samples
            if end is None and pending:
                return
            context.words.popleft()
            if end is None:
                continue
            if start is None or start[0] != end[0]:
                continue
            track, start_us = start
            _, end_us = end
            start_ticks = math.floor(start_us * OPUS_SAMPLE_RATE / 1_000_000)
            end_ticks = math.ceil(end_us * OPUS_SAMPLE_RATE / 1_000_000)
            if text and end_ticks > start_ticks:
                self._timeline.word("agent", track, text, start_ticks, end_ticks)

    @staticmethod
    def _locate(context: _Context, seconds: float, *, end: bool) -> tuple[str, float] | None:
        for chunk in context.chunks:
            into = seconds * chunk.rate - chunk.offset
            if (0 < into <= chunk.samples) if end else (0 <= into < chunk.samples):
                return chunk.track, chunk.timestamp_us + into * 1_000_000 / chunk.rate
        return None


class UserTrack:
    """Place the user's side on the request track's ticks."""

    def __init__(self, timeline: VoiceTimeline) -> None:
        self._timeline = timeline
        self._track: tuple[str, int] | None = None
        self._pending: list[Callable[[str, int], None]] = []

    def track(self, track: str, timescale: int) -> None:
        self._timeline.track(track, timescale)
        self._track = (track, timescale)
        pending, self._pending = self._pending, []
        for place in pending:
            place(track, timescale)

    def words(self, words: list[tuple[str, int | None, int | None]], *, final: bool) -> None:
        at_ns = self._timeline.now_ns()

        def place(track: str, timescale: int) -> None:
            for text, start_ns, end_ns in words:
                if start_ns is None or end_ns is None or not text:
                    continue
                start_ticks = start_ns * timescale // 1_000_000_000
                end_ticks = -(-end_ns * timescale // 1_000_000_000)
                if end_ticks <= start_ticks:
                    continue
                if final:
                    self._timeline.word("user", track, text, start_ticks, end_ticks, at_ns)
                else:
                    self._timeline.interim(track, text, start_ticks, end_ticks, at_ns)

        self._later(place)

    def vad(self, speaking: bool, heard_ns: int, confirm_s: float, at_ns: int) -> None:
        def place(track: str, timescale: int) -> None:
            media_ticks = heard_ns * timescale // 1_000_000_000
            confirm_ticks = round(confirm_s * timescale)
            self._timeline.vad(track, speaking, media_ticks, confirm_ticks, at_ns)

        self._later(place)

    def turn(self, speaking: bool, heard_ns: int, at_ns: int) -> None:
        def place(track: str, timescale: int) -> None:
            media_ticks = heard_ns * timescale // 1_000_000_000
            self._timeline.turn(track, speaking, media_ticks, at_ns)

        self._later(place)

    def _later(self, place: Callable[[str, int], None]) -> None:
        if self._track is None:
            self._pending.append(place)
        else:
            place(*self._track)


class _PipelineObserver(BaseObserver):
    """Record what the pipeline's processors decide at the moment they push it."""

    def __init__(
        self,
        timeline: VoiceTimeline,
        user: UserTrack,
        agent: AgentWords,
        *,
        user_aggregator: Any,
        llm: Any,
        tts: Any,
        output: Any,
    ) -> None:
        super().__init__()
        self._timeline = timeline
        self._user = user
        self._agent = agent
        self._user_aggregator = user_aggregator
        self._llm = llm
        self._tts = tts
        self._output = output
        self._heard_ns: int | None = None
        self._llm_text = False
        self._tts_audio = False

    async def on_process_frame(self, data: FrameProcessed) -> None:
        frame = data.frame
        if data.processor is self._user_aggregator and isinstance(frame, InputAudioRawFrame) and frame.pts is not None:
            samples = len(frame.audio) // (2 * frame.num_channels)
            self._heard_ns = frame.pts + samples * 1_000_000_000 // frame.sample_rate

    async def on_push_frame(self, data: FramePushed) -> None:
        if data.direction != FrameDirection.DOWNSTREAM:
            return
        source, frame = data.source, data.frame
        if source is self._output:
            self._agent.pushed(frame)
        elif source is self._user_aggregator:
            self._user_decision(frame, data)
        elif source is self._llm:
            if isinstance(frame, LLMFullResponseStartFrame):
                self._llm_text = False
                self._timeline.llm("request", self._at(data))
            elif isinstance(frame, LLMTextFrame) and not self._llm_text:
                self._llm_text = True
                self._timeline.llm("first_text", self._at(data))
            elif isinstance(frame, LLMFullResponseEndFrame):
                self._timeline.llm("end", self._at(data))
        elif source is self._tts:
            if isinstance(frame, TTSStartedFrame):
                self._tts_audio = False
            elif isinstance(frame, TTSAudioRawFrame) and not self._tts_audio:
                self._tts_audio = True
                self._timeline.tts("first_audio", frame.context_id, self._at(data))
            elif isinstance(frame, TTSStoppedFrame):
                self._timeline.tts("end", frame.context_id, self._at(data))

    def _user_decision(self, frame: Frame, data: FramePushed) -> None:
        if isinstance(frame, (VADUserStartedSpeakingFrame, VADUserStoppedSpeakingFrame)):
            if isinstance(frame, VADUserStartedSpeakingFrame):
                speaking, confirm_s = True, frame.start_secs
            else:
                speaking, confirm_s = False, frame.stop_secs
            if self._heard_ns is not None:
                self._user.vad(speaking, self._heard_ns, confirm_s, self._at(data))
        elif isinstance(frame, (UserStartedSpeakingFrame, UserStoppedSpeakingFrame)):
            if self._heard_ns is not None:
                speaking = isinstance(frame, UserStartedSpeakingFrame)
                self._user.turn(speaking, self._heard_ns, self._at(data))

    def _at(self, data: FramePushed) -> int:
        return self._timeline.ago_ns(data.source.get_clock().get_time() - data.timestamp)


class VoiceRecorder:
    """Fill one demo session's voice.json from its pipeline."""

    def __init__(
        self,
        transport: MOQTransport,
        stt: Any,
        user_aggregator: Any,
        llm: Any,
        tts: Any,
        *,
        relay_url: str,
        request_path: str,
        tls_verify: bool,
    ) -> None:
        self.timeline = VoiceTimeline.publish(transport._client._publish_broadcast)
        self._agent = AgentWords(self.timeline)
        self._user = UserTrack(self.timeline)
        self.observer = _PipelineObserver(
            self.timeline,
            self._user,
            self._agent,
            user_aggregator=user_aggregator,
            llm=llm,
            tts=tts,
            output=transport.output(),
        )
        self._relay_url = relay_url
        self._request_path = request_path
        self._tls_verify = tls_verify
        self._arrivals: asyncio.Task[None] | None = None

        @transport.event_handler("on_audio_published")
        async def _on_audio_published(_transport, frame, track, timestamp_us):
            at_ns = self.timeline.now_ns()
            self._agent.published(frame, track, timestamp_us)
            samples = len(frame.audio) // (2 * frame.num_channels)
            start_ticks = timestamp_us * OPUS_SAMPLE_RATE // 1_000_000
            end_ticks = -(
                -(timestamp_us * frame.sample_rate + samples * 1_000_000)
                * OPUS_SAMPLE_RATE
                // (frame.sample_rate * 1_000_000)
            )
            self.timeline.published(track, start_ticks, end_ticks, at_ns)

        @transport.event_handler("on_audio_track_retired")
        async def _on_audio_track_retired(_transport, track, unplayed_us):
            unplayed_ticks = unplayed_us * OPUS_SAMPLE_RATE // 1_000_000
            self.timeline.retire(track, unplayed_ticks, self.timeline.now_ns())

        @transport.event_handler("on_track_subscribed")
        async def _on_track_subscribed(_transport, track: MOQTrack):
            if track.track_type is MOQTrackType.AUDIO and self._arrivals is None:
                self._arrivals = asyncio.create_task(self._observe(track.name))
                self._arrivals.add_done_callback(_log_failure)

        @tts.event_handler("on_word_timestamps")
        async def _on_agent_words(_tts, context_id, words):
            self._agent.words(context_id, words)

        @tts.event_handler("on_tts_request")
        async def _on_tts_request(_tts, context_id, _text):
            self.timeline.tts("request", context_id, self.timeline.now_ns())

        @stt.event_handler("on_word_timestamps")
        async def _on_user_words(_stt, words):
            self._user.words(words, final=True)

        @stt.event_handler("on_interim_word_timestamps")
        async def _on_user_interim_words(_stt, words):
            self._user.words(words, final=False)

    async def _observe(self, track: str) -> None:
        async with moq.Client(self._relay_url, tls=moq.ClientTls(insecure=not self._tls_verify), once=True) as client:
            broadcast = await client.follow(self._request_path).available()
            if broadcast is None:
                raise RuntimeError("the first change is an instance")
            async with await moq.media.CatalogConsumer.subscribe(broadcast) as catalogs:
                async for catalog in catalogs:
                    audio = catalog.audio.get(track)
                    if audio is not None:
                        break
                else:
                    raise RuntimeError(f"request catalog ended before audio track {track!r}")
            self._user.track(track, audio.sample_rate)
            raw = await broadcast.subscribe_track(track, raw_subscription())
            await self.timeline.arrivals(track, audio, raw)

    async def close(self) -> None:
        if self._arrivals is not None:
            self._arrivals.cancel()
            await asyncio.gather(self._arrivals, return_exceptions=True)
        try:
            self.timeline.finish()
        except Exception as e:
            logger.debug(f"finishing voice.json raised: {e}")


def _log_failure(task: asyncio.Task[None]) -> None:
    # Arrivals are telemetry and end with the caller, so any end is worth only a debug line.
    if not task.cancelled() and (error := task.exception()) is not None:
        logger.debug(f"voice timeline arrivals ended: {error}")
