"""Lightweight stand-ins for runtime-only modules used during offline unit tests."""

from __future__ import annotations

import asyncio
import contextlib
import sys
from types import ModuleType, SimpleNamespace


def _install_moq_stub() -> None:
    if "moq" in sys.modules:
        return

    class MoqError(Exception):
        pass

    class AnnounceEvent:
        def __init__(self, announce: SimpleNamespace) -> None:
            self.announce = announce

    class AnnounceEventPresent(AnnounceEvent):
        pass

    class AnnounceEventAbsent(AnnounceEvent):
        pass

    class SnapshotProducer:
        def __init__(self, broadcast: object, track: SimpleNamespace) -> None:
            self.track = track
            self.values: list[tuple[object, object]] = []
            self.finished = False

        def update(self, value: object, timestamp: object) -> None:
            self.values.append((value, timestamp))

        def finish(self) -> None:
            self.finished = True

    class WindowProducer:
        def __init__(self, track: object) -> None:
            self.track = track

        def push(self, value: object, timestamp: object) -> None:
            pass

        def cut(self) -> None:
            pass

        def pop(self, count: int, timestamp: object) -> None:
            pass

        def finish(self) -> None:
            pass

    class CatalogProducer:
        def __init__(self, broadcast: object) -> None:
            pass

        def now(self) -> SimpleNamespace:
            return SimpleNamespace(value=0, scale=1_000)

    class BroadcastProducer:
        def __init__(self) -> None:
            self.tracks: dict[str, SimpleNamespace] = {}

        def publish_track(self, name: str, info: object) -> SimpleNamespace:
            track = SimpleNamespace(name=name, info=info)
            self.tracks[name] = track
            return track

    moq = ModuleType("moq")
    moq.Error = MoqError  # type: ignore[attr-defined]
    moq.Subscription = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
    moq.Delay = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
    moq.Compression = SimpleNamespace(deflate=lambda: "deflate")  # type: ignore[attr-defined]
    moq.AnnounceEventPresent = AnnounceEventPresent  # type: ignore[attr-defined]
    moq.AnnounceEventAbsent = AnnounceEventAbsent  # type: ignore[attr-defined]
    moq.Timestamp = lambda value, scale: SimpleNamespace(value=value, scale=scale)  # type: ignore[attr-defined]
    moq.TrackInfo = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
    moq.TrackRefresh = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
    moq.ClientTls = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
    moq.BroadcastProducer = BroadcastProducer  # type: ignore[attr-defined]
    moq.Client = lambda *args, **kwargs: SimpleNamespace()  # type: ignore[attr-defined]

    moq_json = ModuleType("moq.json")
    moq_json.SnapshotProducer = SnapshotProducer  # type: ignore[attr-defined]
    moq_json.WindowProducer = WindowProducer  # type: ignore[attr-defined]
    moq.json = moq_json  # type: ignore[attr-defined]

    moq_media = ModuleType("moq.media")
    moq_media.CatalogProducer = CatalogProducer  # type: ignore[attr-defined]
    moq_media.CatalogConsumer = SimpleNamespace()  # type: ignore[attr-defined]
    moq_media.Audio = SimpleNamespace  # type: ignore[attr-defined]
    moq.media = moq_media  # type: ignore[attr-defined]

    moq_publish = ModuleType("moq.publish")
    moq_publish.BroadcastProducer = BroadcastProducer  # type: ignore[attr-defined]
    moq.publish = moq_publish  # type: ignore[attr-defined]

    moq_subscribe = ModuleType("moq.subscribe")
    moq_subscribe.GroupConsumer = SimpleNamespace  # type: ignore[attr-defined]
    moq_subscribe.TrackConsumer = SimpleNamespace  # type: ignore[attr-defined]
    moq.subscribe = moq_subscribe  # type: ignore[attr-defined]

    moq_types = ModuleType("moq.types")
    moq_types.Subscription = moq.Subscription  # type: ignore[attr-defined]
    moq.types = moq_types  # type: ignore[attr-defined]

    for name, mod in (
        ("moq", moq),
        ("moq.json", moq_json),
        ("moq.media", moq_media),
        ("moq.publish", moq_publish),
        ("moq.subscribe", moq_subscribe),
        ("moq.types", moq_types),
    ):
        sys.modules[name] = mod


def _install_pipecat_and_runtime_stubs() -> None:
    if "loguru" not in sys.modules:
        loguru = ModuleType("loguru")

        def noop(*_a, **_kw):
            return None

        loguru.logger = SimpleNamespace(  # type: ignore[attr-defined]
            info=noop,
            debug=noop,
            warning=noop,
            error=noop,
            exception=noop,
            remove=noop,
            add=noop,
            opt=lambda **_kw: SimpleNamespace(error=noop),
        )
        sys.modules["loguru"] = loguru

    if "aiohttp" not in sys.modules:
        aiohttp = ModuleType("aiohttp")
        aiohttp.ClientTimeout = lambda **kwargs: SimpleNamespace(**kwargs)  # type: ignore[attr-defined]
        aiohttp.ClientSession = SimpleNamespace  # type: ignore[attr-defined]
        sys.modules["aiohttp"] = aiohttp

    if "pydantic" not in sys.modules:
        pydantic = ModuleType("pydantic")

        class BaseModel:
            def __init__(self, **kwargs):
                for key, value in kwargs.items():
                    setattr(self, key, value)

            @classmethod
            def model_validate(cls, data):
                return cls(**data)

        pydantic.BaseModel = BaseModel  # type: ignore[attr-defined]
        pydantic.Field = lambda **kwargs: None  # type: ignore[attr-defined]
        pydantic.HttpUrl = str  # type: ignore[attr-defined]
        pydantic.field_validator = lambda *_a, **_kw: lambda fn: fn  # type: ignore[attr-defined]
        sys.modules["pydantic"] = pydantic

    if "openai" not in sys.modules:
        openai = ModuleType("openai")
        openai.AsyncOpenAI = SimpleNamespace  # type: ignore[attr-defined]
        sys.modules["openai"] = openai

    if "pipecat" in sys.modules:
        return

    class Frame:
        def __init__(self, **kwargs):
            for k, v in kwargs.items():
                setattr(self, k, v)

    class InputAudioRawFrame(Frame):
        pass

    class OutputAudioRawFrame(Frame):
        pass

    class InterruptionFrame(Frame):
        pass

    class LLMFullResponseStartFrame(Frame):
        pass

    class LLMFullResponseEndFrame(Frame):
        pass

    class LLMTextFrame(Frame):
        def __init__(self, text: str):
            super().__init__(text=text)

    class LLMContextFrame(Frame):
        pass

    class LLMRunFrame(Frame):
        pass

    class ErrorFrame(Frame):
        pass

    class TranscriptionFrame(Frame):
        def __init__(self, text: str = "", user_id: str = "", timestamp: str = "", **kwargs):
            super().__init__(text=text, user_id=user_id, timestamp=timestamp, **kwargs)

    class TTSAudioRawFrame(OutputAudioRawFrame):
        pass

    class TTSStartedFrame(Frame):
        pass

    class TTSStoppedFrame(Frame):
        pass

    class UserStartedSpeakingFrame(Frame):
        pass

    class UserStoppedSpeakingFrame(Frame):
        pass

    class VADUserStartedSpeakingFrame(Frame):
        pass

    class VADUserStoppedSpeakingFrame(Frame):
        pass

    class BaseObserver:
        pass

    class FrameDirection:
        DOWNSTREAM = "downstream"
        UPSTREAM = "upstream"

    class FrameProcessor:
        def __init__(self, *args, **kwargs):
            pass

        create_task = staticmethod(asyncio.create_task)

        async def cancel_task(self, task: asyncio.Task) -> None:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task

        async def cleanup(self) -> None:
            pass

        async def process_frame(self, frame: Frame, direction: str) -> None:
            pass

        async def push_frame(self, frame: Frame, direction: str = FrameDirection.DOWNSTREAM) -> None:
            pass

    class STTService(FrameProcessor):
        pass

    class TTSService(FrameProcessor):
        pass

    modules: dict[str, dict[str, object]] = {
        "pipecat": {},
        "pipecat.audio": {},
        "pipecat.audio.vad": {},
        "pipecat.audio.vad.silero": {"SileroVADAnalyzer": SimpleNamespace},
        "pipecat.frames": {},
        "pipecat.frames.frames": {
            "Frame": Frame,
            "ErrorFrame": ErrorFrame,
            "InputAudioRawFrame": InputAudioRawFrame,
            "InterruptionFrame": InterruptionFrame,
            "LLMContextFrame": LLMContextFrame,
            "LLMFullResponseEndFrame": LLMFullResponseEndFrame,
            "LLMFullResponseStartFrame": LLMFullResponseStartFrame,
            "LLMRunFrame": LLMRunFrame,
            "LLMTextFrame": LLMTextFrame,
            "OutputAudioRawFrame": OutputAudioRawFrame,
            "TranscriptionFrame": TranscriptionFrame,
            "TTSAudioRawFrame": TTSAudioRawFrame,
            "TTSStartedFrame": TTSStartedFrame,
            "TTSStoppedFrame": TTSStoppedFrame,
            "UserStartedSpeakingFrame": UserStartedSpeakingFrame,
            "UserStoppedSpeakingFrame": UserStoppedSpeakingFrame,
            "VADUserStartedSpeakingFrame": VADUserStartedSpeakingFrame,
            "VADUserStoppedSpeakingFrame": VADUserStoppedSpeakingFrame,
        },
        "pipecat.observers": {},
        "pipecat.observers.base_observer": {
            "BaseObserver": BaseObserver,
            "FrameProcessed": SimpleNamespace,
            "FramePushed": SimpleNamespace,
        },
        "pipecat.pipeline": {},
        "pipecat.pipeline.pipeline": {"Pipeline": SimpleNamespace},
        "pipecat.pipeline.worker": {
            "PipelineParams": SimpleNamespace,
            "PipelineWorker": SimpleNamespace,
            "ProcessorUnusablePolicy": SimpleNamespace(CANCEL="cancel"),
        },
        "pipecat.processors": {},
        "pipecat.processors.aggregators": {},
        "pipecat.processors.aggregators.llm_context": {"LLMContext": SimpleNamespace},
        "pipecat.processors.aggregators.llm_response_universal": {
            "LLMContextAggregatorPair": SimpleNamespace,
            "LLMUserAggregatorParams": SimpleNamespace,
        },
        "pipecat.processors.frame_processor": {
            "FrameDirection": FrameDirection,
            "FrameProcessor": FrameProcessor,
        },
        "pipecat.services": {},
        "pipecat.services.settings": {"STTSettings": SimpleNamespace, "TTSSettings": SimpleNamespace},
        "pipecat.services.stt_service": {"STTService": STTService},
        "pipecat.services.tts_service": {"TTSService": TTSService},
        "pipecat.transports": {},
        "pipecat.transports.moq": {},
        "pipecat.transports.moq.transport": {
            "OPUS_SAMPLE_RATE": 48_000,
            "MOQParams": SimpleNamespace,
            "MOQTrack": SimpleNamespace,
            "MOQTrackType": SimpleNamespace(AUDIO="audio"),
            "MOQTransport": SimpleNamespace,
        },
        "pipecat.workers": {},
        "pipecat.workers.runner": {"WorkerRunner": SimpleNamespace},
    }

    for name, attrs in modules.items():
        mod = ModuleType(name)
        for key, value in attrs.items():
            setattr(mod, key, value)
        sys.modules[name] = mod


_install_moq_stub()
_install_pipecat_and_runtime_stubs()
