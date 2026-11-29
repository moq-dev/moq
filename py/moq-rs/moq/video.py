"""Native video encoding, publication, and decoding."""

from __future__ import annotations

from dataclasses import dataclass

from moq_ffi import (
    MoqVideoConsumer,
    MoqVideoDecoderOutput,
    MoqVideoEncoder,
    MoqVideoFrame,
    MoqVideoPacket,
    MoqVideoProducer,
    MoqVideoProducerOptions,
    MoqVideoRead,
)
from moq_ffi import MoqVideoFrameRate as FrameRate

from ._read import End, Gap, _end, _gap
from ._records import Delay, Timestamp, VideoDecodedFrame
from ._stream import _Stream
from .media import CatalogProducer, DecodeStart, Dimensions, Video
from .publish import TrackDemand, TrackRequest
from .session import Allocator, Reservation
from .subscribe import BroadcastConsumer
from .types import VideoCodec as Codec
from .types import VideoEncoderBackend as EncoderBackend
from .types import VideoEncoderInput as EncoderInput
from .types import VideoEncoderOutput as EncoderOutput
from .types import VideoPixelFormat as PixelFormat

Read = VideoDecodedFrame | Gap | End
"""One item a :class:`Consumer` reads, in delivery order: a decoded picture, or a break between them."""


@dataclass(frozen=True)
class Frame:
    """One raw picture in the configured input layout, with its presentation timestamp."""

    timestamp: Timestamp
    data: bytes

    def _ffi(self) -> MoqVideoFrame:
        return MoqVideoFrame(timestamp=self.timestamp._ffi(), data=self.data)


@dataclass(frozen=True)
class Packet:
    """One encoded access unit from an :class:`Encoder`."""

    timestamp: Timestamp
    data: bytes
    keyframe: bool

    @staticmethod
    def _from_ffi(value: MoqVideoPacket) -> Packet:
        return Packet(timestamp=Timestamp._from_ffi(value.timestamp), data=value.data, keyframe=value.keyframe)


@dataclass(frozen=True)
class DecoderOutput:
    """What a :class:`Consumer` delivers: an optional resize, a delay, and the decoder's surface (macOS only).

    ``delay.min`` is the playout delay, where a cold join starts; ``delay.max`` is how
    far behind the live edge a stalled group may fall before it is skipped. ``min`` defaults
    to unstated, which the decoder starts as zero, and ``max`` to zero. ``start`` picks where
    to begin on a track that already holds groups,
    ``None`` for the oldest: a live player passes ``DecodeStart.LATEST`` so a reopened
    decoder skips the cached backlog.
    """

    resize: Dimensions | None = None
    delay: Delay = Delay()
    surface: bool = False
    start: DecodeStart | None = None

    def _ffi(self) -> MoqVideoDecoderOutput:
        return MoqVideoDecoderOutput(
            resize=self.resize,
            delay=self.delay._ffi(),
            surface=self.surface,
            start=self.start,
        )


class Producer:
    """Publish raw pictures, encoded on the way out. Construct it from the broadcast's catalog.

    Pixel format, resolution, and framerate are fixed at construction; each
    :meth:`write` passes only pixels and a presentation timestamp.
    """

    def __init__(
        self,
        catalog: CatalogProducer,
        input: EncoderInput,
        output: EncoderOutput,
        *,
        track: str | None = None,
        bandwidth: Allocator | None = None,
        lower: Producer | None = None,
    ) -> None:
        """Open a video track on the catalog's broadcast and register its rendition.

        Pass ``lower``, the next rendition down a simulcast ladder, to disable this
        one while the bandwidth grant cannot fund it; it resumes once the grant
        recovers. Needs ``bandwidth`` and a bitrate above the lower rendition's.
        """
        self._inner = MoqVideoProducer(
            catalog._inner,
            MoqVideoProducerOptions(
                input=input,
                output=output,
                track=track,
                bandwidth=None if bandwidth is None else bandwidth._inner,
                lower=None if lower is None else lower._inner,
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
        lower: Producer | None = None,
    ) -> Producer:
        """Open a video track on the track a subscriber's ``request`` asks for, which names it.

        This is how an on-demand publisher serves a track asked for again after its producer was
        released while read: pass the settings it was first published with. Settings that change
        the track info its readers hold end the track with ``MalformedTrack`` and raise here; nothing
        checks the codec settings, which its readers decode with, so keep those too. The request
        must belong to the catalog's broadcast, and a config that can't be encoded rejects it
        with ``NotFound``.
        """
        producer = cls.__new__(cls)
        producer._inner = MoqVideoProducer.requested(
            catalog._inner,
            request._inner,
            MoqVideoProducerOptions(
                input=input,
                output=output,
                track=None,
                bandwidth=None if bandwidth is None else bandwidth._inner,
                lower=None if lower is None else lower._inner,
            ),
        )
        return producer

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this video track has subscribers."""
        return TrackDemand(self._inner.demand())

    def write(self, frame: Frame) -> None:
        """Encode and publish one picture in the configured input format.

        A hardware encoder pipelines, so a call that puts nothing on the wire
        is normal rather than an error.
        """
        self._inner.write(frame._ffi())

    def cut(self) -> None:
        """Start a new group at the next written frame.

        Optional: the encoder starts groups on its own per ``output.join``. Raises
        if the selected encoder cannot force a keyframe; groups keep their interval.
        """
        self._inner.cut()

    def set_bitrate(self, bitrate: int) -> None:
        """Retune the live encoder, in bits per second, without forcing a keyframe.

        Raises if this backend cannot retune while running; the encoder keeps its rate.
        """
        self._inner.set_bitrate(bitrate)

    def reservation(self) -> Reservation | None:
        """This encoder's bandwidth reservation, if published against a session allocator."""
        value = self._inner.reservation()
        return None if value is None else Reservation(value)

    def finish(self) -> None:
        """Flush any frames the codec is holding and finalize the track."""
        self._inner.finish()


class Consumer(_Stream[Read]):
    """Async iterator of decoded frames, and the :class:`Gap` and :class:`End` breaks
    between them. Construct with :meth:`subscribe`.

    Each frame owns its decoded picture until it is garbage collected;
    ``frame.pixels(format)`` converts it to tightly packed CPU pixels.
    ``output.resize`` is best effort, so read each frame's ``width()`` and ``height()``.
    """

    @classmethod
    async def subscribe(
        cls, broadcast: BroadcastConsumer, id: str, rendition: Video, output: DecoderOutput | None = None
    ) -> Consumer:
        """Subscribe to the catalog video rendition ``id`` and decode it."""
        selected = output or DecoderOutput()
        return cls(await MoqVideoConsumer.subscribe(broadcast._inner, id, rendition, selected._ffi()))

    def __init__(self, inner: MoqVideoConsumer) -> None:
        self._inner = inner

    async def _next(self) -> Read | None:
        value = await self._inner.next()
        if value is None:
            return None
        if isinstance(value, MoqVideoRead.FRAME):
            return VideoDecodedFrame(value.frame)
        if isinstance(value, MoqVideoRead.GAP):
            return _gap(value.timestamp, value.duration)
        if isinstance(value, MoqVideoRead.END):
            return _end(value.end)
        raise TypeError(f"unknown video read: {value!r}")

    def cancel(self) -> None:
        """Cancel the subscription and stop delivering video frames."""
        self._inner.cancel()


class Encoder:
    """Encode raw pictures without publishing them."""

    def __init__(self, input: EncoderInput, output: EncoderOutput) -> None:
        self._inner = MoqVideoEncoder(input, output)

    def encode(self, frame: Frame) -> None:
        """Submit one picture, whose access units ``receive`` returns."""
        self._inner.encode(frame._ffi())

    def receive(self) -> Packet | None:
        """Pop the oldest ready access unit, or ``None`` while the codec holds the rest; call until ``None``."""
        value = self._inner.receive()
        return None if value is None else Packet._from_ffi(value)

    def cut(self) -> None:
        """Start a group at the next encoded picture."""
        self._inner.cut()

    def set_bitrate(self, bitrate: int) -> None:
        """Retune the live encoder in bits per second."""
        self._inner.set_bitrate(bitrate)

    def flush(self) -> None:
        """Mark the end of input, so ``receive`` returns every access unit the codec still holds."""
        self._inner.flush()


__all__ = [
    "Codec",
    "Consumer",
    "DecoderOutput",
    "Encoder",
    "EncoderInput",
    "EncoderBackend",
    "EncoderOutput",
    "End",
    "Frame",
    "Gap",
    "Packet",
    "PixelFormat",
    "Producer",
    "Read",
    "FrameRate",
]
