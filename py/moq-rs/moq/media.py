"""Catalogs, media importers, and container consumers for a broadcast."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from datetime import timedelta
from typing import Any, cast

from moq_ffi import MoqAudio as Audio
from moq_ffi import MoqAudioFormat as AudioFormat
from moq_ffi import (
    MoqAudioInit as AudioInit,
)
from moq_ffi import (
    MoqCatalog,
    MoqContainerInit,
    MoqError,
    MoqMediaCatalogConsumer,
    MoqMediaCatalogProducer,
    MoqMediaContainerProducer,
    MoqMediaFrame,
    MoqMediaGroupConfig,
    MoqMediaGroupConsumer,
    MoqMediaProducer,
    MoqMediaRead,
    MoqMediaTarget,
    MoqMediaTimebase,
    MoqMediaTrackConfig,
    MoqMediaTrackConsumer,
    MoqMediaTrackProducer,
    MoqMediaTrackStreamProducer,
    MoqRendition,
    MoqVideoInit,
)
from moq_ffi import (
    MoqContainer as Container,
)
from moq_ffi import (
    MoqContainerFormat as ContainerFormat,
)
from moq_ffi import MoqDecodeStart as DecodeStart
from moq_ffi import MoqDimensions as Dimensions
from moq_ffi import MoqVideo as Video
from moq_ffi import MoqVideoFormat as VideoFormat
from moq_ffi import MoqVideoHint as VideoHint
from moq_ffi import (
    MoqVideoProperties as VideoProperties,
)

from . import subscribe as _subscribe
from ._read import End, Gap, Unknown, _end, _gap
from ._records import Frame, Subscription, Timestamp, _subscription
from ._stream import _Stream
from .publish import BroadcastProducer, TrackDemand, TrackRequest
from .subscribe import BroadcastConsumer
from .types import FetchGroupOptions


class Timebase:
    """Share one source's timestamp offset without keeping its broadcast open."""

    def __init__(self, broadcast: BroadcastProducer) -> None:
        self._inner = MoqMediaTimebase(broadcast._inner)

    def close(self) -> None:
        """Release the timebase now; existing imports keep their offset.

        A later import naming it raises ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


@dataclass(frozen=True)
class ContainerInit:
    """A container format, its leading bytes, and an optional shared source timebase."""

    format: ContainerFormat
    data: bytes
    timebase: Timebase | None = field(default=None, kw_only=True)

    def _ffi(self) -> MoqContainerInit:
        return MoqContainerInit(
            format=self.format, data=self.data, timebase=self.timebase._inner if self.timebase else None
        )


@dataclass(frozen=True)
class VideoInit:
    """A video codec, its initialization bytes, a label, and hints.

    ``data`` may be empty for a format that resolves in band. ``lower`` is the next lower
    rendition of the same source, of either producer kind: this track then sits one priority
    below it, so a bandwidth allocator funds that one first.
    """

    format: VideoFormat
    data: bytes
    label: str | None = None
    hint: VideoHint | None = None
    lower: TrackProducer | TrackStreamProducer | None = None

    def _ffi(self) -> MoqVideoInit:
        lower: MoqMediaProducer | None = None
        if isinstance(self.lower, TrackProducer):
            lower = cast(MoqMediaProducer, MoqMediaProducer.TRACK(producer=self.lower._inner))
        elif isinstance(self.lower, TrackStreamProducer):
            lower = cast(MoqMediaProducer, MoqMediaProducer.STREAM(producer=self.lower._inner))
        return MoqVideoInit(format=self.format, data=self.data, label=self.label, hint=self.hint, lower=lower)


@dataclass(frozen=True)
class Named:
    """Publish a new track with a chosen name, or a format-derived unique name."""

    name: str | None = None

    def _ffi(self) -> MoqMediaTarget:
        return cast(MoqMediaTarget, MoqMediaTarget.NAMED(name=self.name))


@dataclass(frozen=True)
class Requested:
    """Publish the track named by a subscriber's pending request."""

    request: TrackRequest

    def _ffi(self) -> MoqMediaTarget:
        return cast(MoqMediaTarget, MoqMediaTarget.REQUESTED(request=self.request._inner))


Target = Named | Requested
"""The named or requested track an importer publishes."""


@dataclass(frozen=True)
class MediaFrame:
    """A container-decoded payload, presentation timestamp, and keyframe flag."""

    payload: bytes
    timestamp: Timestamp
    keyframe: bool

    @staticmethod
    def _from_ffi(frame: MoqMediaFrame) -> MediaFrame:
        return MediaFrame(frame.payload, Timestamp._from_ffi(frame.timestamp), frame.keyframe)


Read = MediaFrame | Gap | End | Unknown
"""One encoded frame, a lost span, or an encoder end, in delivery order, or a read kind this version cannot name."""


@dataclass(frozen=True)
class Catalog:
    """A catalog snapshot describing the broadcast's media renditions.

    ``video`` and ``audio`` map catalog IDs to renditions. ``display``, ``rotation`` (clockwise
    degrees), and ``flip`` (horizontal, after rotation) are ``None`` when unspecified.
    ``sections`` holds application extensions as JSON strings. ``standard_sections`` holds
    non-empty standard sections such as ``sync`` and ``json`` as read-only JSON strings.
    ``timestamp`` is when the catalog takes effect on the media timeline. On a scale-less catalog
    track it is the :meth:`Timestamp.unscaled` group key, and the catalog applies on arrival.
    """

    video: dict[str, Video]
    audio: dict[str, Audio]
    display: Dimensions | None
    rotation: float | None
    flip: bool | None
    sections: dict[str, str]
    standard_sections: dict[str, str]
    timestamp: Timestamp

    @staticmethod
    def _from_ffi(catalog: MoqCatalog) -> Catalog:
        return Catalog(
            video=catalog.video,
            audio=catalog.audio,
            display=catalog.display,
            rotation=catalog.rotation,
            flip=catalog.flip,
            sections=catalog.sections,
            standard_sections=catalog.standard_sections,
            timestamp=Timestamp._from_ffi(catalog.timestamp),
        )


class CatalogProducer:
    """Update a broadcast's catalog, keeping the broadcast live while held as a track producer does."""

    def __init__(self, broadcast: BroadcastProducer) -> None:
        self._inner = MoqMediaCatalogProducer(broadcast._inner)

    def now(self) -> Timestamp:
        """Read the broadcast clock, fixing it for subsequent media producers."""
        return Timestamp._from_ffi(self._inner.now())

    def set_video_properties(self, properties: VideoProperties) -> None:
        """Replace the video properties shared by every rendition."""
        self._inner.set_video_properties(properties)

    def set_section(self, name: str, value: Any) -> None:
        """Set an application extension from a JSON-serializable value.

        Republish entries from ``catalog.sections`` with ``set_section(name, json.loads(value))``.
        Names in ``catalog.standard_sections`` are reserved for their dedicated producers.
        """
        self._inner.set_section(name, json.dumps(value))

    def remove_section(self, name: str) -> None:
        """Remove an application catalog section if present."""
        self._inner.remove_section(name)

    def finish(self) -> None:
        """Finish the catalog, which ends the broadcast's content.

        Finish every track first. The broadcast stays announced and serves the tracks
        that remain in its final catalog until you close it.
        """
        self._inner.finish()


class TrackProducer:
    """Publish encoded media frames on a single track, one payload at a time.

    Construct with :meth:`audio` or :meth:`video`. Push each encoded frame with
    :meth:`write_frame`, then :meth:`finish` when the stream ends.
    """

    @classmethod
    def audio(cls, broadcast: BroadcastProducer, init: AudioInit, *, target: Target = Named()) -> TrackProducer:
        """Import complete encoded audio frames on a named or requested track."""
        return cls(MoqMediaTrackProducer.audio(broadcast._inner, target._ffi(), init))

    @classmethod
    def video(cls, broadcast: BroadcastProducer, init: VideoInit, *, target: Target = Named()) -> TrackProducer:
        """Import complete encoded video frames on a named or requested track."""
        return cls(MoqMediaTrackProducer.video(broadcast._inner, target._ffi(), init._ffi()))

    def __init__(self, inner: MoqMediaTrackProducer) -> None:
        self._inner = inner

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this media track has subscribers."""
        return TrackDemand(self._inner.demand())

    def write_frame(self, payload: bytes, timestamp: Timestamp) -> None:
        """Write one encoded frame with a presentation timestamp."""
        self._inner.write_frame(Frame(payload, timestamp)._ffi())

    def discontinuity(self) -> None:
        """Mark a timeline break, preserving the advertised jitter and delay."""
        self._inner.discontinuity()

    def set_enabled(self, enabled: bool) -> None:
        """Advertise whether this video rendition is being produced, as its catalog ``enabled``.

        Disable it when its sender stops for lack of bandwidth and mark a
        :meth:`discontinuity`; enable it again just before the keyframe that
        resumes it. An audio track refuses.
        """
        self._inner.set_enabled(enabled)

    def cut(self, end: Timestamp | None = None) -> None:
        """Draw a group boundary here.

        Audio closes a group (one QUIC stream) on its own once it holds about
        100 ms, and video at its keyframes, so this only closes one early,
        such as at a segment boundary.

        ``end`` is where the group's media stops, exclusive, when known. One
        before a frame already written raises ``Error.Invalid``.
        """
        self._inner.cut(None if end is None else end._ffi())

    def finish(self, end: Timestamp | None = None) -> None:
        """Finish publishing and flush a clean end to subscribers.

        Tracks with a known end stay until catalog eviction (max age or 64 finished tracks).
        The broadcast keeps tracks with an unknown end until close.

        ``end`` is where the media stops, exclusive. Pass it for video, whose frames state no
        duration: none is guessed from a framerate. It has to be later than every frame's
        timestamp, or at least its end when it has a duration, as Opus does. Otherwise this
        raises ``Error.Invalid`` and drops the track unfinished.
        """
        self._inner.finish(None if end is None else end._ffi())

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


class ContainerProducer:
    """Publish a container, which demuxes and publishes its own tracks.

    Unlike :class:`TrackProducer` there is no per-frame timestamp: a container
    carries its tracks' timing itself.
    """

    def __init__(self, broadcast: BroadcastProducer, init: ContainerInit) -> None:
        self._inner = MoqMediaContainerProducer(broadcast._inner, init._ffi())

    def write(self, payload: bytes) -> None:
        """Write container bytes; the container recovers its own framing, so chunks may split anywhere."""
        self._inner.write(payload)

    def cut(self) -> None:
        """Declare that the next chunk starts a new segment, rolling a group on every track.

        An fMP4 source carrying ``styp`` atoms declares its own segments, so
        this is only needed when it doesn't. Formats with no segment concept
        (MKV, TS, FLV) ignore it.
        """
        self._inner.cut()

    def finish(self) -> None:
        """Finish each track with the same retention rules as :meth:`TrackProducer.finish`."""
        self._inner.finish()


class TrackStreamProducer:
    """Wraps MoqMediaTrackStreamProducer: feed a raw byte stream (e.g. Annex-B
    H.264) and let the importer infer frame boundaries.

    Construct with :meth:`video`. Unlike
    :class:`TrackProducer`, no per-frame timestamps are needed; just push
    encoder bytes as they arrive.
    """

    @classmethod
    def video(cls, broadcast: BroadcastProducer, init: VideoInit, *, target: Target = Named()) -> TrackStreamProducer:
        """Import a video byte stream, inferring frame boundaries."""
        return cls(MoqMediaTrackStreamProducer.video(broadcast._inner, target._ffi(), init._ffi()))

    def __init__(self, inner: MoqMediaTrackStreamProducer) -> None:
        self._inner = inner

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this media track has subscribers."""
        return TrackDemand(self._inner.demand())

    def write(self, payload: bytes) -> None:
        """Push raw stream bytes; whole frames are emitted as they complete."""
        self._inner.write(payload)

    def set_enabled(self, enabled: bool) -> None:
        """Stop or resume publishing this rendition, advertised as its catalog ``enabled``.

        Disable it when its sender stops for lack of bandwidth: this marks a
        discontinuity and drops everything written until it is enabled again, so
        the stream may keep flowing. Enabled again, it resumes, and advertises
        itself enabled, at the next keyframe in the stream.
        """
        self._inner.set_enabled(enabled)

    def finish(self) -> None:
        """Finish publishing and flush a clean end to subscribers.

        Raw untimed streams have no caller timestamp that can establish an exclusive end, so the
        track remains parked until the broadcast closes.
        """
        self._inner.finish()

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


def _rendition(id: str, rendition: Video | Audio) -> MoqRendition:
    if isinstance(rendition, Video):
        return cast(MoqRendition, MoqRendition.VIDEO(id=id, config=rendition))
    if isinstance(rendition, Audio):
        return cast(MoqRendition, MoqRendition.AUDIO(id=id, config=rendition))
    raise TypeError(f"expected a catalog Video or Audio rendition, got {type(rendition).__name__}")


class TrackConsumer(_Stream[Read]):
    """Async-iterable encoded frames and the :class:`Gap` and :class:`End` breaks between them.

    Construct with :meth:`subscribe`. Iterate with ``async for``;
    usable as an async context manager that cancels on exit.
    """

    @classmethod
    async def subscribe(
        cls,
        broadcast: BroadcastConsumer,
        id: str,
        rendition: Video | Audio,
        *,
        subscription: Subscription | None = None,
    ) -> TrackConsumer:
        """Subscribe to the catalog rendition ``id`` and decode its container, following its broadcast and track."""
        config = MoqMediaTrackConfig(rendition=_rendition(id, rendition), subscription=_subscription(subscription))
        return cls(await MoqMediaTrackConsumer.subscribe(broadcast._inner, config))

    def __init__(self, inner: MoqMediaTrackConsumer) -> None:
        self._inner = inner

    async def _next(self) -> Read | None:
        value = await self._inner.next()
        if value is None:
            return None
        if isinstance(value, MoqMediaRead.FRAME):
            return MediaFrame._from_ffi(value.frame)
        if isinstance(value, MoqMediaRead.GAP):
            return _gap(value.timestamp, value.duration)
        if isinstance(value, MoqMediaRead.END):
            return _end(value.end)
        if isinstance(value, MoqMediaRead.UNKNOWN):
            return Unknown()
        raise TypeError(f"unknown media read: {value!r}")

    def cancel(self) -> None:
        """Cancel the subscription and stop delivering frames."""
        self._inner.cancel()


class GroupConsumer(_Stream[MediaFrame]):
    """Async iterator of decoded :class:`MediaFrame` within a single group.

    Construct with :meth:`fetch`, or decode a raw :class:`~moq.GroupConsumer`,
    such as one from :meth:`~moq.TrackConsumer.recv_group` for arrival-order
    reads. Finite: iteration ends after the group's last frame. Usable as an
    async context manager that cancels on exit.
    """

    def __init__(self, group: _subscribe.GroupConsumer, id: str, rendition: Video | Audio) -> None:
        """Decode ``group`` with the catalog rendition ``id``'s container and media role, as each frame lands.

        Only the rendition's role and container are used, since ``group`` is
        already the track's; the role tells an endpoint marker from a frame.
        Frame timestamps are container media time, not the transport's. Which
        groups arrive, and how long a stalled one stays readable, is the
        subscription's ``delay.max``. Takes over ``group``, whose handle is
        closed afterward; raises ``Error.AlreadyCommitted`` if it has already
        read a frame.
        """
        self._inner = MoqMediaGroupConsumer(group._inner, _rendition(id, rendition))

    @classmethod
    def _from_inner(cls, inner: MoqMediaGroupConsumer) -> GroupConsumer:
        self = cls.__new__(cls)
        self._inner = inner
        return self

    @classmethod
    async def fetch(
        cls,
        broadcast: BroadcastConsumer,
        id: str,
        rendition: Video | Audio,
        start: int,
        *,
        options: FetchGroupOptions | None = None,
    ) -> GroupConsumer:
        """Fetch and decode one group of the catalog rendition ``id``, following its broadcast and track."""
        config = MoqMediaGroupConfig(rendition=_rendition(id, rendition), start=start, options=options)
        return cls._from_inner(await MoqMediaGroupConsumer.fetch(broadcast._inner, config))

    @property
    def start(self) -> int:
        """The start of this group within the track."""
        return self._inner.start()

    async def _next(self) -> MediaFrame | None:
        frame = await self._inner.next()
        return None if frame is None else MediaFrame._from_ffi(frame)

    def cancel(self) -> None:
        """Cancel reading this group and stop delivering frames."""
        self._inner.cancel()


class CatalogConsumer(_Stream[Catalog]):
    """Async-iterable stream of :class:`Catalog` updates as the broadcast changes.

    Construct with :meth:`subscribe`. Each item describes the broadcast's tracks from its
    ``timestamp`` on the media timeline: hold one read before the media reaches it, and apply one
    read late, or the first one read, at once. Usable as an async context manager.
    """

    @classmethod
    async def subscribe(cls, broadcast: BroadcastConsumer, *, delay: timedelta = timedelta(0)) -> CatalogConsumer:
        """Subscribe to the broadcast's catalog updates, for a reader playing ``delay`` behind the live edge.

        A zero ``delay`` reads only the newest catalog, for a reader that applies each on arrival. A
        reader that holds each update until its media reaches the update's ``timestamp`` passes its
        playout delay instead, and reads in order every update it may still need: one stays
        deliverable until it falls ``delay`` behind the live edge.
        """
        return cls(await MoqMediaCatalogConsumer.subscribe(broadcast._inner, delay))

    def __init__(self, inner: MoqMediaCatalogConsumer) -> None:
        self._inner = inner

    async def _next(self) -> Catalog | None:
        catalog = await self._inner.next()
        return None if catalog is None else Catalog._from_ffi(catalog)

    def cancel(self) -> None:
        """Cancel the catalog subscription and stop delivering updates."""
        self._inner.cancel()


async def catalog(broadcast: BroadcastConsumer) -> Catalog:
    """Read the first catalog snapshot, then release the subscription."""
    consumer = await CatalogConsumer.subscribe(broadcast)
    try:
        return await anext(consumer)
    except StopAsyncIteration:
        raise MoqError.Closed() from None
    finally:
        consumer.cancel()


__all__ = [
    "Named",
    "Requested",
    "Target",
    "MediaFrame",
    "Read",
    "Gap",
    "End",
    "Unknown",
    "CatalogProducer",
    "CatalogConsumer",
    "TrackProducer",
    "TrackStreamProducer",
    "ContainerProducer",
    "TrackConsumer",
    "GroupConsumer",
    "Audio",
    "Video",
    "Catalog",
    "Container",
    "Dimensions",
    "DecodeStart",
    "AudioFormat",
    "VideoFormat",
    "ContainerFormat",
    "VideoHint",
    "VideoProperties",
    "AudioInit",
    "VideoInit",
    "ContainerInit",
    "Timebase",
    "catalog",
]
