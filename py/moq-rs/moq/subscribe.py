"""Consumer wrappers for broadcasts, catalogs, and media tracks."""

from __future__ import annotations

from collections.abc import AsyncIterator
from typing import TYPE_CHECKING

from moq_ffi import (
    MoqBroadcastConsumer,
    MoqFrame,
    MoqGroupConsumer,
    MoqMetaConsumer,
    MoqMetaGroup,
    MoqOrderedTrackConsumer,
    MoqTrackConsumer,
)

from ._records import _subscription
from ._stream import _Stream
from .types import (
    FetchGroupOptions,
    Frame,
    FrameHeader,
    Subscription,
    TrackInfo,
)

if TYPE_CHECKING:
    from .datagram import DatagramConsumer
    from .media import Audio, Video


def _frame(frame: MoqFrame | None) -> Frame | None:
    return None if frame is None else Frame._from_ffi(frame)


class GroupConsumer(_Stream[Frame]):
    """Async iterator of raw frames within a single group."""

    def __init__(self, inner: MoqGroupConsumer) -> None:
        self._inner = inner

    @property
    def start(self) -> int:
        """The start of this group within the track."""
        return self._inner.start()

    async def _next(self) -> Frame | None:
        return await self.read_frame()

    async def read_frame(self) -> Frame | None:
        """Read the next raw frame. Returns `None` when the group ends."""
        return _frame(await self._inner.read_frame())

    def cancel(self) -> None:
        """Cancel reading this group and stop delivering frames."""
        self._inner.cancel()


class TrackConsumer(_Stream[GroupConsumer]):
    """Async iterator of groups from a track in arrival order."""

    def __init__(self, inner: MoqTrackConsumer) -> None:
        self._inner = inner

    async def _next(self) -> GroupConsumer | None:
        return await self.recv_group()

    async def groups(self) -> AsyncIterator[GroupConsumer]:
        """Iterate groups in arrival order until the track ends."""
        while True:
            group = await self.recv_group()
            if group is None:
                return
            yield group

    async def groups_as_arrived(self) -> AsyncIterator[GroupConsumer]:
        """Compatibility alias for :meth:`groups`."""
        async for group in self.groups():
            yield group

    async def recv_group(self) -> GroupConsumer | None:
        """Return the next group in arrival order, or `None` when the track ends."""
        group = await self._inner.recv_group()
        return None if group is None else GroupConsumer(group)

    def info(self) -> TrackInfo:
        return TrackInfo._from_ffi(self._inner.info())

    def update(self, subscription: Subscription) -> None:
        self._inner.update(subscription._ffi())

    async def refresh(self) -> None:
        await self._inner.refresh()

    def cancel(self) -> None:
        self._inner.cancel()


class OrderedTrackConsumer(_Stream[GroupConsumer]):
    """Async iterator of groups from a track in start order."""

    def __init__(self, inner: MoqOrderedTrackConsumer) -> None:
        self._inner = inner

    async def _next(self) -> GroupConsumer | None:
        return await self.next_group()

    async def next_group(self) -> GroupConsumer | None:
        """Return the next group in start order, or `None` when the track ends."""
        group = await self._inner.next_group()
        return None if group is None else GroupConsumer(group)

    async def groups(self) -> AsyncIterator[GroupConsumer]:
        """Iterate groups in start order until the track ends."""
        while True:
            group = await self.next_group()
            if group is None:
                return
            yield group

    async def read_frame(self) -> Frame | None:
        """Read the first frame of the next group, or `None` when the track ends."""
        return _frame(await self._inner.read_frame())

    def info(self) -> TrackInfo:
        return TrackInfo._from_ffi(self._inner.info())

    def update(self, subscription: Subscription) -> None:
        self._inner.update(subscription._ffi())

    async def refresh(self) -> None:
        await self._inner.refresh()

    def cancel(self) -> None:
        self._inner.cancel()


class MetaGroup(_Stream[FrameHeader]):
    """Async iterator of frame headers within a single group of a metadata subscription."""

    def __init__(self, inner: MoqMetaGroup) -> None:
        self._inner = inner

    @property
    def start(self) -> int:
        """The start of this group within the track."""
        return self._inner.start()

    async def _next(self) -> FrameHeader | None:
        return await self.next_header()

    async def next_header(self) -> FrameHeader | None:
        """Read the next frame's header, without its payload. Returns `None` when the group ends."""
        header = await self._inner.next_header()
        return None if header is None else FrameHeader._from_ffi(header)

    def cancel(self) -> None:
        """Cancel reading this group and stop delivering headers."""
        self._inner.cancel()


class MetaConsumer(_Stream[MetaGroup]):
    """Async iterator of a metadata subscription's groups, in arrival order.

    Each group is itself an async iterator of frame headers: each frame's declared size and
    timestamp, without its payload.
    """

    def __init__(self, inner: MoqMetaConsumer) -> None:
        self._inner = inner

    async def _next(self) -> MetaGroup | None:
        return await self.recv_group()

    async def recv_group(self) -> MetaGroup | None:
        """Return the next group in arrival order, as :meth:`TrackConsumer.recv_group` does.

        Returns `None` when the track ends.
        """
        group = await self._inner.recv_group()
        if group is None:
            return None
        return MetaGroup(group)

    def info(self) -> TrackInfo:
        """Return the publisher-side track properties."""
        return TrackInfo._from_ffi(self._inner.info())

    def update(self, subscription: Subscription) -> None:
        """Change this subscriber's delivery preferences, as :meth:`TrackConsumer.update` does."""
        self._inner.update(subscription._ffi())

    def cancel(self) -> None:
        """Cancel the subscription and stop delivering groups."""
        self._inner.cancel()


class BroadcastConsumer:
    """The consume side of one broadcast: subscribe to its tracks, catalog, and media.

    Built by resolving a request. Use the ``subscribe_*`` / :meth:`fetch_group`
    methods to pull tracks and media.
    """

    def __init__(self, inner: MoqBroadcastConsumer) -> None:
        self._inner = inner

    def datagrams(self, name: str) -> DatagramConsumer:
        """Subscribe to a live datagram track from now on, without a stream subscription."""
        from .datagram import DatagramConsumer

        return DatagramConsumer(self._inner.datagrams(name))

    async def closed(self) -> None:
        """Wait until the broadcast ends: its publisher closed it, or every producer left."""
        await self._inner.closed()

    async def subscribe_track(self, name: str, subscription: Subscription | None = None) -> TrackConsumer:
        """Subscribe to a track and receive arbitrary byte payloads.

        ``subscription`` tunes delivery priority, group range, and staleness; omit for defaults.
        """
        return TrackConsumer(await self._inner.subscribe_track(name, _subscription(subscription)))

    async def subscribe_track_ordered(
        self, name: str, subscription: Subscription | None = None
    ) -> OrderedTrackConsumer:
        """Subscribe to a track and read groups in start order."""
        return OrderedTrackConsumer(await self._inner.subscribe_track_ordered(name, _subscription(subscription)))

    async def subscribe_meta(self, name: str, subscription: Subscription | None = None) -> MetaConsumer:
        """Subscribe to a track's metadata: its groups and each frame's header, without the payload.

        A subscription of its own beside any :meth:`subscribe_track` of the same track. To read
        the payload after all, subscribe to the track from the group reached.
        ``subscription`` works as in :meth:`subscribe_track`.
        """
        return MetaConsumer(await self._inner.subscribe_meta(name, _subscription(subscription)))

    async def fetch_group(
        self,
        name: str,
        start: int,
        options: FetchGroupOptions | None = None,
    ) -> GroupConsumer:
        """Fetch one complete group by track name and group start.

        This does not hold a live subscription. The returned group may still be
        receiving frames, so iterate it until completion.
        """
        return GroupConsumer(await self._inner.fetch_group(name, start, options))

    async def resolve(self, id: str, rendition: Video | Audio) -> "BroadcastConsumer":
        """Resolve the catalog rendition ``id`` to the broadcast serving its track.

        The rendition's ``broadcast`` reference, ``None`` or empty, names this
        broadcast; anything else names a sibling relative to it (e.g. ``./source``).
        Call it on a rendition that carries a reference before :meth:`subscribe_track` or
        :meth:`fetch_group`, which take a track name rather than a rendition: the
        rendition's ``track``, or ``id`` when unset. The rendition-based consumers in
        the media, audio, and video namespaces resolve it themselves.

        Raises if this broadcast came from a local producer rather than an origin,
        since a standalone broadcast has no sibling to name.
        """
        from .media import _rendition

        return BroadcastConsumer(await self._inner.resolve(_rendition(id, rendition)))
