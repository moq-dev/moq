"""Native audio encoding, publication, and decoding."""

from __future__ import annotations

from dataclasses import dataclass
from datetime import timedelta

from moq_ffi import MoqAudioCodec as Codec
from moq_ffi import (
    MoqAudioConsumer,
    MoqAudioDecoderOutput,
    MoqAudioEncoder,
    MoqAudioEncoderFinished,
    MoqAudioEncoderOutput,
    MoqAudioFrame,
    MoqAudioPacket,
    MoqAudioProducer,
    MoqAudioProducerOptions,
    MoqAudioRead,
    MoqAudioTrackConfig,
)
from moq_ffi import MoqAudioEncoderInput as EncoderInput
from moq_ffi import MoqAudioSampleFormat as SampleFormat

from ._read import End, Gap, Unknown, _end, _gap
from ._records import Delay, Timestamp
from ._stream import _Stream
from .media import Audio, AudioInit, CatalogProducer, DecodeStart
from .publish import TrackDemand, TrackRequest
from .session import Allocator, Reservation
from .subscribe import BroadcastConsumer

Packet = MoqAudioPacket
"""One encoded payload from an :class:`Encoder`."""

EncoderFinish = MoqAudioEncoderFinished
"""The packets :meth:`Encoder.finish` drains and the padded samples to discard."""


@dataclass(frozen=True)
class Frame:
    """Interleaved PCM with its presentation timestamp."""

    timestamp: Timestamp
    data: bytes

    def _ffi(self) -> MoqAudioFrame:
        return MoqAudioFrame(timestamp=self.timestamp._ffi(), data=self.data)

    @staticmethod
    def _from_ffi(value: MoqAudioFrame) -> Frame:
        return Frame(timestamp=Timestamp._from_ffi(value.timestamp), data=value.data)


Read = Frame | Gap | End | Unknown
"""One item a :class:`Consumer` reads, in delivery order: decoded PCM, a break in it, or a read kind
this version cannot name."""


@dataclass(frozen=True)
class EncoderOutput:
    """Codec-side settings.

    ``frame_duration`` of ``None`` takes the codec's own frame: 20 ms for Opus,
    1024 samples for AAC. 10 ms Opus packets halve the packetization delay.
    """

    codec: Codec
    sample_rate: int | None = None
    channels: int | None = None
    bitrate: int | None = None
    frame_duration: timedelta | None = None

    def _ffi(self) -> MoqAudioEncoderOutput:
        return MoqAudioEncoderOutput(
            codec=self.codec,
            sample_rate=self.sample_rate,
            channels=self.channels,
            bitrate=self.bitrate,
            frame_duration=self.frame_duration,
        )


@dataclass(frozen=True)
class DecoderOutput:
    """The PCM layout a :class:`Consumer` delivers, how stale a group may get, and its playout delay.

    ``delay.min`` is the jitter buffer to hold ahead of the playhead, and where a
    cold join starts; with ``estimate`` (the default) it floors the delay measured
    from arrival timing instead. ``delay.max`` bounds how stale a group may
    get before it is skipped, and adds no buffering. ``min`` defaults to unstated, which the
    decoder starts as zero, or with ``estimate`` at the estimator's cold start, and ``max``
    to zero.
    ``start=None`` selects ``DecodeStart.OLDEST``, reaching back by ``delay.max`` plus audio warmup.
    To decode every cached group, pass ``delay=Delay(min=None, max=None)``.
    A live player passes ``DecodeStart.LATEST``, which skips the
    cached backlog but reaches back by the playout delay plus the warmup, as far as the
    max delay and the track's max age keep groups, so a player switching renditions trims
    at the last media it played.
    """

    format: SampleFormat
    sample_rate: int | None = None
    channels: int | None = None
    delay: Delay = Delay()
    estimate: bool = True
    start: DecodeStart | None = None

    def _ffi(self) -> MoqAudioDecoderOutput:
        return MoqAudioDecoderOutput(
            format=self.format,
            sample_rate=self.sample_rate,
            channels=self.channels,
            delay=self.delay._ffi(),
            estimate=self.estimate,
            start=self.start,
        )


class Producer:
    """Publish raw PCM, encoded on the way out. Construct it from the broadcast's catalog.

    The PCM layout, codec, bitrate, and frame duration are fixed at
    construction; each :meth:`write` passes only samples and a timestamp.
    """

    def __init__(
        self,
        catalog: CatalogProducer,
        input: EncoderInput,
        output: EncoderOutput,
        *,
        track: str | None = None,
        bandwidth: Allocator | None = None,
    ) -> None:
        """Open an audio track on the catalog's broadcast and register its rendition."""
        self._inner = MoqAudioProducer(
            catalog._inner,
            MoqAudioProducerOptions(
                input=input,
                output=output._ffi(),
                track=track,
                bandwidth=None if bandwidth is None else bandwidth._inner,
            ),
        )

    @classmethod
    def requested(
        cls,
        catalog: CatalogProducer,
        request: TrackRequest,
        input: EncoderInput,
        output: EncoderOutput,
        *,
        bandwidth: Allocator | None = None,
    ) -> Producer:
        """Open an audio track on the track a subscriber's ``request`` asks for, which names it.

        This is how an on-demand publisher serves a track asked for again after its producer was
        released while read: pass the settings it was first published with. Settings that change
        the track info its readers hold end the track with ``MalformedTrack`` and raise here; nothing
        checks the codec settings, which its readers decode with, so keep those too. The request
        must belong to the catalog's broadcast, and a config that can't be encoded rejects it
        with ``NotFound``.
        """
        producer = cls.__new__(cls)
        producer._inner = MoqAudioProducer.requested(
            catalog._inner,
            request._inner,
            MoqAudioProducerOptions(
                input=input,
                output=output._ffi(),
                track=None,
                bandwidth=None if bandwidth is None else bandwidth._inner,
            ),
        )
        return producer

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this audio track has subscribers."""
        return TrackDemand(self._inner.demand())

    def reanchor(self) -> None:
        """Re-anchor the timeline to the next frame after an idle gap."""
        self._inner.reanchor()

    def write(self, frame: Frame) -> None:
        """Push one frame of PCM in the configured input format."""
        self._inner.write(frame._ffi())

    def reservation(self) -> Reservation | None:
        """This encoder's bandwidth reservation, if published against a session allocator."""
        value = self._inner.reservation()
        return None if value is None else Reservation(value)

    def finish(self) -> None:
        """Flush any pending samples and finalize the track."""
        self._inner.finish()

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


class Consumer(_Stream[Read]):
    """Async iterator of decoded PCM :class:`Frame` reads, and the :class:`Gap` and
    :class:`End` breaks between them. Construct with :meth:`subscribe`.

    Each frame's ``data`` uses the requested :attr:`DecoderOutput.format` at the
    resolved :attr:`sample_rate` and :attr:`channels`. The channel count alone
    cannot identify native speaker positions. Restart playback after a gap
    or an end, since what follows does not continue what came before.
    """

    @classmethod
    async def subscribe(
        cls, broadcast: BroadcastConsumer, id: str, rendition: Audio, output: DecoderOutput
    ) -> Consumer:
        """Subscribe to the catalog audio rendition ``id`` and decode it."""
        config = MoqAudioTrackConfig(id=id, rendition=rendition, output=output._ffi())
        return cls(await MoqAudioConsumer.subscribe(broadcast._inner, config))

    def __init__(self, inner: MoqAudioConsumer) -> None:
        self._inner = inner

    async def _next(self) -> Read | None:
        value = await self._inner.next()
        if value is None:
            return None
        if isinstance(value, MoqAudioRead.FRAME):
            return Frame._from_ffi(value.frame)
        if isinstance(value, MoqAudioRead.GAP):
            return _gap(value.timestamp, value.duration)
        if isinstance(value, MoqAudioRead.END):
            return _end(value.end)
        if isinstance(value, MoqAudioRead.UNKNOWN):
            return Unknown()
        raise TypeError(f"unknown audio read: {value!r}")

    @property
    def sample_rate(self) -> int:
        """Delivered PCM sample rate in Hz after resampling."""
        return self._inner.sample_rate()

    @property
    def channels(self) -> int:
        """Delivered PCM channel count after remixing."""
        return self._inner.channels()

    @property
    def delay(self) -> timedelta:
        """The playout delay to hold ahead of the playhead: the fixed one, or the estimate so far.

        The estimate measures when each frame is read, so read the next frame as
        soon as the previous one is handled rather than pacing reads to the speaker.
        """
        return self._inner.delay()

    def cancel(self) -> None:
        """Cancel the subscription and stop delivering audio frames."""
        self._inner.cancel()


class Encoder:
    """Encode codec-sized interleaved f32 PCM without publishing it. Construct it with :meth:`open`.

    Submit PCM with :meth:`encode` and pop packets with :meth:`receive` until it returns ``None``.
    At the end of input, :meth:`finish` drains the rest and closes it.

    AAC starts with the encoder's priming, which the AudioSpecificConfig cannot declare: 2112
    samples on AudioToolbox (macOS and iOS), none on Media Foundation (Windows), and 1024 from
    the software encoder elsewhere. Stamp packet ``n`` at ``origin + n * 1024 - priming`` samples, as
    :class:`Producer` does, or the audio decodes that much late. :class:`Producer` picks an
    origin at least the priming past zero and past the previous stream's end, so no packet
    stamps negative or overlaps it.
    """

    def __init__(self, inner: MoqAudioEncoder) -> None:
        self._inner = inner

    @classmethod
    async def open(cls, output: EncoderOutput) -> Encoder:
        """Open an encoder for PCM encoded per ``output``."""
        return cls(await MoqAudioEncoder.open(output._ffi()))

    @property
    def frame_size(self) -> int:
        """Samples per channel required by each encode call."""
        return self._inner.frame_size()

    def track_init(self) -> AudioInit:
        """The OpusHead or AudioSpecificConfig that publishes these packets via :meth:`TrackProducer.audio`."""
        return self._inner.track_init()

    async def set_bitrate(self, bitrate: int) -> None:
        """Retune the live encoder in bits per second."""
        await self._inner.set_bitrate(bitrate)

    async def encode(self, pcm: list[float]) -> None:
        """Submit one full PCM frame, whose packet ``receive`` returns."""
        await self._inner.encode(pcm)

    def receive(self) -> Packet | None:
        """Pop the oldest ready packet, or ``None`` while the codec holds the rest; call until ``None``."""
        return self._inner.receive()

    async def flush(self) -> None:
        """Mark the end of input, so ``receive`` returns every packet the codec still holds.

        Nothing is padded, so the input the codec's lookahead still holds never comes out: AAC
        drops its priming's worth, the last 2112 samples on AudioToolbox (44 ms at 48 kHz) or 1024
        from the software encoder, and primes again from the next frame. Media Foundation's AAC,
        Opus, and PCM drop nothing. End a stream with :meth:`finish` instead.
        """
        await self._inner.flush()

    async def finish(self, pcm: list[float] | None = None) -> EncoderFinish:
        """Pad an optional partial frame and drain the codec, closing the encoder."""
        return await self._inner.finish(pcm or [])

    def close(self) -> None:
        """Release the codec now, dropping any packet not yet received.

        A call in flight finishes first. Later calls raise ``moq.Error.Closed``; closing again
        is a no-op.
        """
        self._inner.close()


__all__ = [
    "Consumer",
    "DecoderOutput",
    "Encoder",
    "EncoderInput",
    "EncoderFinish",
    "EncoderOutput",
    "End",
    "Frame",
    "Gap",
    "Codec",
    "Packet",
    "Producer",
    "Read",
    "SampleFormat",
    "Unknown",
]
