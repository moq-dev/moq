"""Native video encoding, publication, and decoding."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import timedelta

from moq_ffi import MoqVideoApplied as Applied
from moq_ffi import MoqVideoBackend as Backend
from moq_ffi import MoqVideoCodec as Codec
from moq_ffi import MoqVideoColor as Color
from moq_ffi import (
    MoqVideoConsumer,
    MoqVideoDecodedFrame,
    MoqVideoDecoderOutput,
    MoqVideoEncoder,
    MoqVideoFrame,
    MoqVideoPacket,
    MoqVideoProducer,
    MoqVideoProducerOptions,
    MoqVideoRead,
    MoqVideoTrackConfig,
)
from moq_ffi import MoqVideoEncoderInput as EncoderInput
from moq_ffi import MoqVideoEncoderOutput as EncoderOutput
from moq_ffi import MoqVideoFrameDrops as FrameDrops
from moq_ffi import MoqVideoFrameRate as FrameRate
from moq_ffi import MoqVideoMatrix as Matrix
from moq_ffi import MoqVideoPixelFormat as PixelFormat
from moq_ffi import MoqVideoPreset as Preset
from moq_ffi import MoqVideoPrimaries as Primaries
from moq_ffi import MoqVideoRange as Range
from moq_ffi import MoqVideoSurface as Surface
from moq_ffi import MoqVideoTransfer as Transfer

from ._read import End, Gap, Unknown, _end, _gap
from ._records import Delay, Timestamp
from ._stream import _Stream
from .media import CatalogProducer, DecodeStart, Dimensions, Video
from .publish import TrackDemand, TrackRequest
from .session import Allocator, Reservation
from .subscribe import BroadcastConsumer


class DecodedFrame:
    """One decoded picture. It owns the decoder's buffer until :meth:`close` or garbage collection,
    so close it once used: a consumer holding many stalls decoding once the pool runs dry."""

    def __init__(self, inner: MoqVideoDecodedFrame) -> None:
        self._inner = inner

    def timestamp(self) -> Timestamp:
        """The presentation timestamp, at the track's timescale."""
        return Timestamp._from_ffi(self._inner.timestamp())

    def width(self) -> int:
        """The picture's width in pixels."""
        return self._inner.width()

    def height(self) -> int:
        """The picture's height in pixels."""
        return self._inner.height()

    def pixels(self, format: PixelFormat) -> bytes:
        """The picture converted to tightly packed CPU pixels in ``format``.

        Raises ``moq.Error.Closed`` after :meth:`close`.
        """
        return self._inner.pixels(format)

    def surface(self) -> Surface | None:
        """The decoder's platform surface, when the decoder output asked for one: a
        ``Surface.PIXEL_BUFFER`` on macOS and iOS, or ``Surface.UNKNOWN`` for a kind
        this version cannot name yet. Raises ``moq.Error.Closed`` after :meth:`close`."""
        return self._inner.surface()

    def close(self) -> None:
        """Release the picture to the decoder's pool now, invalidating every :meth:`surface`.

        Closing again does nothing.
        """
        self._inner.close()


Read = DecodedFrame | Gap | End | Unknown
"""One item a :class:`Consumer` reads, in delivery order: a decoded picture, a break between them,
or a read kind this version cannot name."""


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
    """Selects the decoder and configures what a :class:`Consumer` delivers.

    ``delay.min`` is the playout delay, where a cold join starts; ``delay.max`` is how
    far behind the live edge a stalled group may fall before it is skipped. ``min`` defaults
    to unstated, which the decoder starts as zero, and ``max`` to zero. ``start=None``
    selects ``DecodeStart.OLDEST``, reaching back by ``delay.max``.
    To decode every cached group, pass ``delay=Delay(min=None, max=None)``.
    A live player passes ``DecodeStart.LATEST``, which skips the
    cached backlog but reaches back by the playout delay, as far as the max delay and the
    track's max age keep groups, so a player switching renditions drops what it already showed.
    ``estimate`` measures the playout delay from arrival timing, never below ``delay.min``.
    Set it to ``False`` to hold exactly ``delay.min``.
    ``backend=None`` prefers a platform hardware decoder, falling back to software, and
    may pick the higher-latency V4L2 decoder on a Raspberry Pi 4. Use ``Backend.SOFTWARE()`` to choose
    kodecs-h264 for H.264.
    """

    resize: Dimensions | None = None
    delay: Delay = Delay()
    estimate: bool = True
    surface: bool = False
    start: DecodeStart | None = None
    backend: Backend | None = field(default=None, kw_only=True)

    def _ffi(self) -> MoqVideoDecoderOutput:
        return MoqVideoDecoderOutput(
            resize=self.resize,
            delay=self.delay._ffi(),
            estimate=self.estimate,
            surface=self.surface,
            start=self.start,
            backend=self.backend,
        )


class Producer:
    """Publish raw pictures, encoded on the way out. Construct it with :meth:`open` from the
    broadcast's catalog.

    Pixel format, resolution, and framerate are fixed at construction; each
    :meth:`write` passes only pixels and a presentation timestamp.

    Await each call before making the next: one made while another is in flight raises
    ``moq.Error.Busy``. A capture source that outruns the encoder should drop frames rather
    than queue them.
    """

    def __init__(self, inner: MoqVideoProducer) -> None:
        self._inner = inner

    @classmethod
    async def open(
        cls,
        catalog: CatalogProducer,
        input: EncoderInput,
        output: EncoderOutput,
        *,
        track: str | None = None,
        bandwidth: Allocator | None = None,
        lower: Producer | None = None,
    ) -> Producer:
        """Open a video track on the catalog's broadcast and register its rendition.

        Pass ``lower``, the next rendition down a simulcast ladder, to disable this
        one while the bandwidth grant cannot fund it; it resumes once the grant
        recovers. Needs ``bandwidth`` and a bitrate above the lower rendition's.
        """
        inner = await MoqVideoProducer.open(
            catalog._inner,
            MoqVideoProducerOptions(
                input=input,
                output=output,
                track=track,
                bandwidth=None if bandwidth is None else bandwidth._inner,
                lower=None if lower is None else lower._inner,
            ),
        )
        return cls(inner)

    @classmethod
    async def requested(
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
        inner = await MoqVideoProducer.requested(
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
        return cls(inner)

    def name(self) -> str | None:
        """Current encoder backend, or ``None`` while the encoder is idle or disabled."""
        return self._inner.name()

    def applied(self) -> Applied | None:
        """Current encoder settings, or ``None`` until a write reopens the encoder."""
        return self._inner.applied()

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this video track has subscribers."""
        return TrackDemand(self._inner.demand())

    async def write(self, frame: Frame) -> None:
        """Encode and publish one picture in the configured input format.

        A hardware encoder pipelines, so a call that puts nothing on the wire
        is normal rather than an error.
        """
        await self._inner.write(frame._ffi())

    async def cut(self) -> None:
        """Start a new group at the next written frame.

        Optional: the encoder starts groups on its own per ``output.join``. Raises
        if the selected encoder cannot force a keyframe; groups keep their interval.
        """
        await self._inner.cut()

    async def set_bitrate(self, bitrate: int) -> None:
        """Retune the live encoder, in bits per second, without forcing a keyframe.

        Raises if this backend cannot retune while running; the encoder keeps its rate.
        """
        await self._inner.set_bitrate(bitrate)

    def reservation(self) -> Reservation | None:
        """This encoder's bandwidth reservation, if published against a session allocator."""
        value = self._inner.reservation()
        return None if value is None else Reservation(value)

    async def finish(self, end: Timestamp | None = None) -> None:
        """Flush any frames the codec is holding and finalize the track.

        ``end`` is where the video stops, exclusive, later than every frame written. The track
        then stays until catalog eviction (max age or 64 finished tracks). Without it the end is
        unknown, as none is guessed from the framerate, and the broadcast keeps the track until
        close. An ``end`` a frame reaches raises ``Error.Invalid`` and drops the track unfinished.
        """
        await self._inner.finish(None if end is None else end._ffi())

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        A call in flight raises ``moq.Error.Closed``, as later calls do; closing again is a
        no-op.
        """
        self._inner.close()


class Consumer(_Stream[Read]):
    """Async iterator of decoded frames, and the :class:`Gap` and :class:`End` breaks
    between them. Construct with :meth:`subscribe`.

    Each frame owns its decoded picture until it is closed or garbage collected;
    ``frame.pixels(format)`` converts it to tightly packed CPU pixels.
    ``output.resize`` is best effort, so read each frame's ``width()`` and ``height()``.
    """

    @classmethod
    async def subscribe(
        cls, broadcast: BroadcastConsumer, id: str, rendition: Video, output: DecoderOutput | None = None
    ) -> Consumer:
        """Subscribe to the catalog video rendition ``id`` and decode it."""
        config = MoqVideoTrackConfig(id=id, rendition=rendition, output=(output or DecoderOutput())._ffi())
        return cls(await MoqVideoConsumer.subscribe(broadcast._inner, config))

    def __init__(self, inner: MoqVideoConsumer) -> None:
        self._inner = inner

    async def _next(self) -> Read | None:
        value = await self._inner.next()
        if value is None:
            return None
        if isinstance(value, MoqVideoRead.FRAME):
            return DecodedFrame(value.frame)
        if isinstance(value, MoqVideoRead.GAP):
            return _gap(value.timestamp, value.duration)
        if isinstance(value, MoqVideoRead.END):
            return _end(value.end)
        if isinstance(value, MoqVideoRead.UNKNOWN):
            return Unknown()
        raise TypeError(f"unknown video read: {value!r}")

    def cancel(self) -> None:
        """Cancel the subscription and stop delivering video frames."""
        self._inner.cancel()

    @property
    def delay(self) -> timedelta:
        """The playout delay to hold ahead of the playhead: the fixed one, or the estimate so far.

        The estimate measures when each frame is read, so read the next frame as
        soon as the previous one is handled rather than pacing reads to the display.
        """
        return self._inner.delay()


class Encoder:
    """Encode raw pictures without publishing them. Construct it with :meth:`open`.

    Await each call before making the next: one made while another is in flight raises
    ``moq.Error.Busy``.
    """

    def __init__(self, inner: MoqVideoEncoder) -> None:
        self._inner = inner

    @classmethod
    async def open(cls, input: EncoderInput, output: EncoderOutput) -> Encoder:
        """Open an encoder for pictures in ``input``'s layout, encoded per ``output``."""
        return cls(await MoqVideoEncoder.open(input, output))

    def name(self) -> str:
        """The encoder backend in use, such as ``openh264``."""
        return self._inner.name()

    def applied(self) -> Applied:
        """The settings the backend applied, which can differ from the requested preset."""
        return self._inner.applied()

    async def encode(self, frame: Frame) -> None:
        """Submit one picture, whose access units ``receive`` returns."""
        await self._inner.encode(frame._ffi())

    def receive(self) -> Packet | None:
        """Pop the oldest ready access unit, or ``None`` while the codec holds the rest; call until ``None``."""
        value = self._inner.receive()
        return None if value is None else Packet._from_ffi(value)

    async def cut(self) -> None:
        """Start a group at the next encoded picture."""
        await self._inner.cut()

    async def set_bitrate(self, bitrate: int) -> None:
        """Retune the live encoder in bits per second."""
        await self._inner.set_bitrate(bitrate)

    async def flush(self) -> None:
        """Mark the end of input, so ``receive`` returns every access unit the codec still holds."""
        await self._inner.flush()

    def close(self) -> None:
        """Release the codec now, dropping any access unit not yet received.

        A call in flight finishes first. Later calls raise ``moq.Error.Closed``; closing again
        is a no-op.
        """
        self._inner.close()


__all__ = [
    "Applied",
    "Backend",
    "Codec",
    "Color",
    "Consumer",
    "DecodedFrame",
    "DecoderOutput",
    "Encoder",
    "EncoderInput",
    "EncoderOutput",
    "End",
    "Frame",
    "FrameDrops",
    "FrameRate",
    "Gap",
    "Matrix",
    "Packet",
    "PixelFormat",
    "Preset",
    "Primaries",
    "Producer",
    "Range",
    "Read",
    "Surface",
    "Transfer",
    "Unknown",
]
