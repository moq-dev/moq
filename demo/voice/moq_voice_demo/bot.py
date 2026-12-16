"""Build and run one Pipecat voice conversation over MoQ."""

from __future__ import annotations

import asyncio
import contextlib
import math
from dataclasses import dataclass
from datetime import UTC, datetime
from typing import Any

from loguru import logger
from pipecat.audio.vad.silero import SileroVADAnalyzer
from pipecat.frames.frames import (
    ErrorFrame,
    Frame,
    InputAudioRawFrame,
    LLMContextFrame,
    LLMFullResponseEndFrame,
    LLMFullResponseStartFrame,
    LLMRunFrame,
    LLMTextFrame,
    TranscriptionFrame,
    TTSAudioRawFrame,
    UserStartedSpeakingFrame,
)
from pipecat.pipeline.pipeline import Pipeline
from pipecat.pipeline.worker import (
    PipelineParams,
    PipelineWorker,
    ProcessorUnusablePolicy,
)
from pipecat.processors.aggregators.llm_context import LLMContext
from pipecat.processors.aggregators.llm_response_universal import (
    LLMContextAggregatorPair,
    LLMUserAggregatorParams,
)
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor
from pipecat.services.settings import STTSettings, TTSSettings
from pipecat.services.stt_service import STTService
from pipecat.services.tts_service import TTSService
from pipecat.transports.moq.transport import MOQParams, MOQTransport
from pipecat.workers.runner import WorkerRunner

from .config import ProviderKeys
from .voice import VoiceRecorder

# Offline fake provider parameters for `just voice` (no paid API keys needed).
_FAKE_WORDS = 40
_FAKE_SENTENCE = 8
_FAKE_WORD_S = 0.3
_FAKE_TONE_S = 0.24
_FAKE_SPEEDUP = 5
_FAKE_TTFB_S = 0.3
_FAKE_GAP_S = 5.0


@dataclass(frozen=True)
class SessionSpec:
    """Everything needed to run a single caller's Pipecat pipeline."""

    session_id: str
    relay_url: str
    request_path: str
    response_path: str
    system_prompt: str
    greeting: str
    duration_secs: int
    providers: ProviderKeys | None


def _fake_reply(n: int) -> str:
    words = [f"r{n}w{i}" for i in range(_FAKE_WORDS)]
    return " ".join(" ".join(words[i : i + _FAKE_SENTENCE]) + "." for i in range(0, _FAKE_WORDS, _FAKE_SENTENCE))


class _FakeSTT(STTService):
    def __init__(self) -> None:
        super().__init__(settings=STTSettings(model=None, language=None))
        self._first_ns: int | None = None
        self._heard_ns: int | None = None

    async def run_stt(self, audio: bytes):
        yield None

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if (
            isinstance(frame, InputAudioRawFrame)
            and frame.pts is not None
            and frame.sample_rate > 0
            and frame.num_channels > 0
        ):
            samples = len(frame.audio) // (2 * frame.num_channels)
            if samples > 0:
                end_ns = frame.pts + samples * 1_000_000_000 // frame.sample_rate
                if self._first_ns is None or frame.pts < self._first_ns:
                    self._first_ns = frame.pts
                if self._heard_ns is None or end_ns > self._heard_ns:
                    self._heard_ns = end_ns
        elif isinstance(frame, UserStartedSpeakingFrame):
            text = "tell me more"
            if self._first_ns is not None and self._heard_ns is not None and self._heard_ns > self._first_ns:
                words = text.split()
                span_start = max(self._first_ns, self._heard_ns - len(words) * int(_FAKE_WORD_S * 1_000_000_000))
                step = (self._heard_ns - span_start) // len(words)
                if step > 0:
                    await self._call_event_handler(
                        "on_word_timestamps",
                        [(word, span_start + i * step, span_start + (i + 1) * step) for i, word in enumerate(words)],
                    )
            await self.push_frame(TranscriptionFrame(text, "caller", datetime.now(UTC).isoformat(), finalized=True))


class _FakeLLM(FrameProcessor):
    def __init__(self) -> None:
        super().__init__()
        self._replies = 0
        self._follow_up_task: asyncio.Task[None] | None = None

    async def cleanup(self) -> None:
        await super().cleanup()
        if self._follow_up_task is not None:
            await self.cancel_task(self._follow_up_task)
            self._follow_up_task = None

    async def _speak(self) -> None:
        self._replies += 1
        await self.push_frame(LLMFullResponseStartFrame())
        await self.push_frame(LLMTextFrame(_fake_reply(self._replies)))
        await self.push_frame(LLMFullResponseEndFrame())

    async def _follow_up(self) -> None:
        await asyncio.sleep(_FAKE_WORDS * _FAKE_WORD_S + _FAKE_GAP_S)
        await self._speak()

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if not isinstance(frame, LLMContextFrame):
            await self.push_frame(frame, direction)
            return
        await self._speak()
        if self._replies == 1:
            self._follow_up_task = self.create_task(self._follow_up())


class _FakeTTS(TTSService):
    def __init__(self) -> None:
        super().__init__(
            push_start_frame=True,
            push_stop_frames=True,
            push_text_frames=False,
            settings=TTSSettings(model=None, voice=None, language=None),
        )
        self._words = 0
        self._context: str | None = None
        self._context_s = 0.0

    def can_generate_metrics(self) -> bool:
        return False

    async def run_tts(self, text: str, context_id: str):
        rate = self.sample_rate
        chunk = rate // 50 * 2  # 20 ms of 16-bit mono PCM
        await asyncio.sleep(_FAKE_TTFB_S)
        words = text.split()
        if context_id != self._context:
            self._context, self._context_s = context_id, 0.0
        starts = [self._context_s + i * _FAKE_WORD_S for i in range(len(words))]
        await self.add_word_timestamps(
            list(zip(words, starts)),
            context_id,
            word_ends=[start + _FAKE_TONE_S for start in starts],
        )
        self._context_s += len(words) * _FAKE_WORD_S
        for _ in words:
            freq = 300 + (self._words % 12) * 40
            self._words += 1
            pcm = bytearray()
            total = int(rate * _FAKE_WORD_S)
            tone = int(rate * _FAKE_TONE_S)
            for i in range(total):
                sample = int(8_000 * math.sin(2 * math.pi * freq * i / rate)) if i < tone else 0
                pcm.extend(sample.to_bytes(2, "little", signed=True))
            for offset in range(0, len(pcm), chunk):
                yield TTSAudioRawFrame(
                    audio=bytes(pcm[offset : offset + chunk]),
                    sample_rate=rate,
                    num_channels=1,
                    context_id=context_id,
                )
                await asyncio.sleep(0.02 / _FAKE_SPEEDUP)


def _build_providers(providers: ProviderKeys | None, system_prompt: str) -> tuple[Any, Any, Any]:
    if providers is None:
        return _FakeSTT(), _FakeLLM(), _FakeTTS()

    from pipecat.services.cartesia.tts import CartesiaTTSService
    from pipecat.services.deepgram.stt import DeepgramSTTService
    from pipecat.services.openai.llm import OpenAILLMService

    stt = DeepgramSTTService(
        api_key=providers.deepgram_api_key,
        settings=DeepgramSTTService.Settings.from_mapping({"model": "nova-3-general"}),
        mip_opt_out=True,
    )
    llm = OpenAILLMService(
        api_key=providers.openai_api_key,
        settings=OpenAILLMService.Settings(
            model=providers.llm_model,
            system_instruction=system_prompt,
            extra={"reasoning_effort": "none"},
        ),
    )
    tts = CartesiaTTSService(
        api_key=providers.cartesia_api_key,
        settings=CartesiaTTSService.Settings(
            model="sonic-3.5",
            voice=providers.cartesia_voice_id,
        ),
    )
    return stt, llm, tts


async def run_session(spec: SessionSpec) -> None:
    """Run one voice conversation until the peer leaves, an error occurs, or duration expires."""
    params = MOQParams(
        audio_in_enabled=True,
        audio_out_enabled=True,
        relay_url=spec.relay_url,
        response_path=spec.response_path,
        request_path=spec.request_path,
    )
    transport = MOQTransport(params=params)
    stt, llm, tts = _build_providers(spec.providers, spec.system_prompt)

    context = LLMContext()
    user_aggregator, assistant_aggregator = LLMContextAggregatorPair(
        context,
        user_params=LLMUserAggregatorParams(vad_analyzer=SileroVADAnalyzer()),
    )
    recorder = VoiceRecorder(
        transport,
        stt,
        user_aggregator,
        llm,
        tts,
        relay_url=spec.relay_url,
        request_path=spec.request_path,
        tls_verify=params.verify_ssl,
    )

    pipeline = Pipeline(
        [
            transport.input(),
            stt,
            user_aggregator,
            llm,
            tts,
            transport.output(),
            assistant_aggregator,
        ]
    )

    worker = PipelineWorker(
        pipeline,
        params=PipelineParams(enable_metrics=True, enable_usage_metrics=True),
        processor_unusable_policy=ProcessorUnusablePolicy.CANCEL,
        observers=[recorder.observer],
    )

    @worker.event_handler("on_pipeline_error")
    async def _on_pipeline_error(_worker, frame: ErrorFrame):
        # Never log frame.error text, which may carry provider request data.
        logger.warning(f"[{spec.session_id}] pipeline error category={frame.category}")
        if frame.processor is not None and not frame.processor.is_usable:
            await worker.cancel()

    @transport.event_handler("on_client_connected")
    async def _on_client_connected(_transport):
        logger.info(f"[{spec.session_id}] peer connected at {spec.request_path}")
        if spec.greeting:
            context.add_message({"role": "developer", "content": spec.greeting})
            await worker.queue_frames([LLMRunFrame()])

    @transport.event_handler("on_disconnected")
    async def _on_disconnected(_transport):
        logger.info(f"[{spec.session_id}] peer disconnected")
        await worker.cancel()

    @transport.event_handler("on_error")
    async def _on_error(_transport, message, _exception):
        logger.error(f"[{spec.session_id}] transport error: {message}")

    runner = WorkerRunner(handle_sigint=False)

    async def _enforce_deadline() -> None:
        await asyncio.sleep(spec.duration_secs)
        logger.info(f"[{spec.session_id}] duration limit ({spec.duration_secs}s) reached")
        await worker.cancel()

    deadline_task: asyncio.Task[None] | None = None
    try:
        await runner.add_workers(worker)
        deadline_task = asyncio.create_task(_enforce_deadline())
        await runner.run()
    finally:
        if deadline_task is not None:
            deadline_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await deadline_task
        await recorder.close()
        await transport.disconnect()
