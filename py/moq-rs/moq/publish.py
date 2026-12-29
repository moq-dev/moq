"""Producer wrappers: publish broadcasts and media tracks."""

from __future__ import annotations

from typing import TYPE_CHECKING

from moq_ffi import (
    MoqBroadcastProducer,
    MoqBroadcastRequests,
    MoqFill,
    MoqGroupProducer,
    MoqOrder,
    MoqTrackDemand,
    MoqTrackProducer,
    MoqTrackRequest,
    MoqTrackRequests,
)

from ._records import _subscription, _track_info
from ._stream import _Stream
from .types import (
    DatagramInfo,
    Frame,
    Position,
    Subscription,
    Timestamp,
    TrackInfo,
)

if TYPE_CHECKING:
    from .datagram import DatagramProducer, DatagramRequests
    from .subscribe import BroadcastConsumer, GroupConsumer, OrderedTrackConsumer, TrackConsumer


class GroupProducer:
    """Writes frames into a single group on a track."""

    def __init__(self, inner: MoqGroupProducer) -> None:
        self._inner = inner

    @property
    def start(self) -> int:
        """The start of this group within the track."""
        return self._inner.start()

    def consume(self) -> GroupConsumer:
        """Create a consumer that reads frames from this group."""
        from .subscribe import GroupConsumer

        return GroupConsumer(self._inner.consume())

    async def ready(self, size: int) -> None:
        """Wait until a frame of ``size`` bytes fits a window ahead of the fastest reader.

        Await it before each :meth:`write_frame` so that reader paces the writer,
        as TCP backpressure does, instead of the group shedding frames it has not
        taken, which fails it with ``moq.Error.Evicted``; slower readers are not
        waited on. It also
        waits until a reader holds the group, and resolves once the group is closed
        so the next write raises why. Raises ``moq.Error.Closed`` after :meth:`abort`.
        """
        await self._inner.ready(size)

    def write_frame(self, payload: bytes, timestamp: Timestamp) -> None:
        """Write a frame with its presentation timestamp.

        On a scale-less track the timestamp is ``Timestamp.unscaled(self.start)``.

        Never blocks: without :meth:`ready`, a writer that outpaces its readers
        sheds the front of the group instead.
        """
        self._inner.write_frame(Frame(payload, timestamp)._ffi())

    def finish(self) -> None:
        """Close this group cleanly, marking it complete for subscribers.

        The handle remains so :meth:`abort` can still run.

        .. deprecated:: 0.22
           Use :meth:`finish_at`, which declares where the group ends: its key plus one on a
           scale-less track, else the next group's start, or its last frame's timestamp if it is the
           track's last group. Closing an earlier group there makes later time seeks pass it by.
        """
        self._inner.finish()

    def finish_at(self, end: int) -> None:
        """Close this group cleanly with its exclusive ``end`` in the track's timescale.

        No other group may start before ``end``. The handle remains so :meth:`abort` can still
        run.
        """
        self._inner.finish_at(end)

    def abort(self) -> None:
        """Give up this copy of the group for now.

        Its readers end with a cancel, and a reader still owed it asks the track's requests for it
        again. A finished group only releases this handle. Use :meth:`skip` for a group that will
        never exist.
        """
        self._inner.abort()

    def skip(self) -> None:
        """Give up this group for good: it will never be produced.

        Its readers end with a skip, and creating it again fails while fresh Max Age and the bounded
        retired skip history retain the verdict. Once both indexes forget it, an old group may be
        admitted again. Keep a sufficiently long history handler authoritative for retired read
        verdicts and preserve skipped keys across replay. Raises ``moq.Error.Closed`` once the group
        finished, since it was produced after all.
        """
        self._inner.skip()


class TrackDemand:
    """A watch-only handle to whether a published track has subscribers, and when they ask for a new group.

    Returned by a producer's ``demand()``. Weak: holding it neither keeps the
    track open nor locks the producer, so a wait can park here while the
    producer keeps publishing. Waits raise ``moq.Error.Closed`` once the track
    is released.
    """

    def __init__(self, inner: MoqTrackDemand) -> None:
        self._inner = inner

    @property
    def name(self) -> str:
        """The name of the track this watches."""
        return self._inner.name()

    def wanted(self) -> bool:
        """Whether anyone consumes the track: a subscription, fetch, or a group one of them is still reading."""
        return self._inner.wanted()

    async def wanted_changed(self) -> bool:
        """Wait for ``wanted`` to change and return it. The first call returns at once.

        End a track nobody wants by dropping every reference to its producer (``del producer``)
        once this returns ``False``: a reader that joined since reads ``Dropped``, unless the
        producer served a track request and a request handler is live, which the next request
        for the track then serves.
        """
        return await self._inner.wanted_changed()

    async def refresh(self) -> None:
        """Wait until a subscriber asks for a new group.

        That is the first group of a track with none, or a join judged by the track's
        :class:`TrackRefresh` once its interval passed. Returns at once while the request is
        pending, and the next group written answers it, so loop: wait here, then write a group
        that starts with a keyframe or a snapshot.
        """
        await self._inner.refresh()

    def cancel(self) -> None:
        """Cancel all current and future :meth:`wanted_changed` and :meth:`refresh` calls. Terminal."""
        self._inner.cancel()


class TrackProducer:
    """Track producer: write arbitrary byte payloads with no codec required.

    Same pattern as moq-boy's status/command tracks.
    """

    def __init__(self, inner: MoqTrackProducer) -> None:
        self._inner = inner

    def demand(self) -> TrackDemand:
        """A watch-only handle to this track's name and whether it has subscribers."""
        return TrackDemand(self._inner.demand())

    def requests(self) -> TrackRequests:
        """Serve fetches for groups that are not currently cached."""
        return TrackRequests(self._inner.requests())

    def append_group(self, payload: bytes, timestamp: Timestamp) -> GroupProducer:
        """Start the next group with its first frame; write more frames into it, then finish_at().

        The group starts at the frame's ``timestamp``, converted to the track's timescale; on a
        scale-less track it is :meth:`Timestamp.unscaled` at the group's key. A start at or
        before a group the track holds raises ``moq.Error.Invalid``, whose reason names the lowest
        start it still takes.
        """
        return GroupProducer(self._inner.append_group(Frame(payload, timestamp)._ffi()))

    def write_frame(self, payload: bytes, timestamp: Timestamp) -> None:
        """Write a single-frame group with its presentation timestamp.

        The group starts at the frame's time; on a scale-less track the timestamp is
        :meth:`Timestamp.unscaled` at the new group's key instead.

        .. deprecated:: 0.22
           Use :meth:`append_group` and :meth:`GroupProducer.finish_at`.
        """
        self._inner.write_frame(Frame(payload, timestamp)._ffi())

    def largest(self) -> Position | None:
        """The newest group written, at its newest frame; ``None`` before any."""
        return self._inner.largest()

    def consume(self, subscription: Subscription | None = None) -> TrackConsumer:
        """Create a consumer that reads directly from this producer's track.

        ``subscription`` tunes delivery priority, group range, and staleness; omit for defaults.
        """
        from .subscribe import TrackConsumer

        return TrackConsumer(self._inner.consume(_subscription(subscription)))

    def consume_ordered(self, subscription: Subscription | None = None) -> OrderedTrackConsumer:
        """Create a start-order consumer that reads directly from this producer's track."""
        from .subscribe import OrderedTrackConsumer

        return OrderedTrackConsumer(self._inner.consume_ordered(_subscription(subscription)))

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        A track nobody wants ends cleanly, and a reader that still does reads ``Dropped`` unless
        this track served a request, which the broadcast's next request for it then serves while a
        request handler is live. A finished track lives on in its broadcast. Later calls raise
        ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()

    def finish(self) -> None:
        """Finish publishing and flush a clean end to subscribers.

        The end lands past the highest group ``requests().drop_groups`` gave up above the
        newest one. The handle remains for groups below the end until :meth:`close`.
        """
        self._inner.finish()

    def finish_at(self, final_start: int) -> None:
        """Declare the exclusive final group start ahead of the live edge.

        Fails at or below a group ``requests().drop_groups`` gave up.
        """
        self._inner.finish_at(final_start)


class TrackRequest:
    """A subscriber-requested track that hasn't been accepted yet.

    Accept it for raw writes, hand it to :class:`~moq.media.Requested` for :meth:`~moq.media.TrackProducer.audio`
    or :meth:`~moq.media.TrackProducer.video` to publish media (the importer
    accepts it), or reject it to fail the subscriber.
    """

    def __init__(self, inner: MoqTrackRequest) -> None:
        self._inner = inner

    @property
    def name(self) -> str:
        """The requested track name."""
        return self._inner.name()

    def accept(self, info: TrackInfo | None = None) -> TrackProducer:
        """Accept the request as a raw track.

        ``info`` fixes the track's timescale, priority, and cache; omit for defaults. A track asked
        for again, because its producer was released while read, must be accepted with the info it
        was published with: another ends the track, and the producer's writes raise.
        """
        return TrackProducer(self._inner.accept(_track_info(info)))

    def demand(self) -> TrackDemand:
        """Watch this track's subscribers, including after accepting it."""
        return TrackDemand(self._inner.demand())

    def requests(self) -> TrackRequests:
        """Create a fetch handler before accepting this requested track."""
        return TrackRequests(self._inner.requests())

    def reject(self, error_code: int) -> None:
        """Reject the request with an application error code."""
        self._inner.reject(error_code)


class Fill:
    """A run of groups readers miss, for a :class:`TrackRequests` to serve.

    Call :meth:`accept` for each group you have and :meth:`drop_groups` for the rest, one
    group at a time as :meth:`wanted_changed` yields them; :meth:`wanted` names what is still
    owed, in the fill's order. Dropping or cancelling the fill names
    whatever is left as dropped while a reader still wants it; once nobody does, it is
    withdrawn, so stop serving it once :meth:`wanted` is ``None``. Stop serving a single group
    when :meth:`unwanted` returns for it, and move on to :meth:`wanted`. Serve the fills you
    take concurrently: each waits on its own readers.
    """

    def __init__(self, inner: MoqFill) -> None:
        self._inner = inner

    @property
    def start(self) -> Position:
        """The first group to fill, and the frame within it to start from."""
        return self._inner.start()

    @property
    def floor(self) -> int:
        """The oldest group the first group may start at.

        :attr:`start`'s group, unless that is a reader's time start no cached group places: then
        the first group is the one containing the time, the newest starting at or before it, from
        the floor up. A handler with an index may :meth:`accept` that group, or drop the start's
        key when none from the floor does; one knowing groups only by key serves the start as
        any other. A drop starts the reader at the group just below the floor, at its end once
        that group ended whole at or before the time, or past the time when the floor is 0.
        Readers still want the start's key, not the group answering it, so watch
        :meth:`is_wanted` and :meth:`unwanted` on the start's key while serving that group.
        """
        return self._inner.floor()

    @property
    def end(self) -> int:
        """The exclusive end group."""
        return self._inner.end()

    @property
    def priority(self) -> int:
        """The most urgent delivery priority among the readers waiting on it.

        Raises ``moq.Error.Cancelled`` after :meth:`cancel`.
        """
        return self._inner.priority()

    @property
    def order(self) -> MoqOrder:
        """Which end to fill first now; raises ``Error.Cancelled`` after :meth:`cancel`."""
        return self._inner.order()

    def wanted(self) -> int | None:
        """The next group still owed in the fill's order.

        ``None`` once every group is answered, no reader waits on the fill, or it was cancelled.
        It does not wait for the readers; :meth:`wanted_changed` does.
        """
        return self._inner.wanted()

    async def wanted_changed(self) -> int | None:
        """The next group to serve, once every group this fill accepted reached a reader.

        Returns ``wanted`` once it changed and a reader picked up what was served, as it next
        reads. ``None``, once the fill is done, never waits; the first call returns at once
        unless an accepted group has yet to reach a reader.
        """
        return await self._inner.wanted_changed()

    def accept(self, start: int) -> GroupProducer:
        """Insert group ``start`` and return a producer for it.

        The first group starts at :attr:`start`'s frame, so its frames keep their indices.
        On a timed track, frame 0 must be stamped at ``start``, the group's name, or its
        write fails.
        """
        return GroupProducer(self._inner.accept(start))

    def drop_groups(self, start: int, end: int) -> None:
        """Name groups ``start`` up to the exclusive ``end`` as never to be delivered."""
        self._inner.drop_groups(start, end)

    def is_wanted(self, start: int) -> bool:
        """Whether a reader still waits for group ``start`` from this fill.

        False once every reader took it or narrowed past it, nobody waits on the fill, or it
        was cancelled.
        """
        return self._inner.is_wanted(start)

    async def unwanted(self, start: int) -> None:
        """Wait until no reader waits for group ``start`` from this fill, so stop serving it."""
        await self._inner.unwanted(start)

    def cancel(self) -> None:
        """Release the fill now rather than when this handle is collected. Terminal.

        Whatever is left is named dropped while a reader still wants it. Current and future
        waits raise ``moq.Error.Cancelled``; groups already accepted keep filling.
        """
        self._inner.cancel()


class TrackRequests(_Stream[Fill]):
    """Async source of the fills readers of one track need: runs of groups the cache lacks.

    Usable as an async context manager that cancels on exit.
    """

    def __init__(self, inner: MoqTrackRequests) -> None:
        self._inner = inner

    async def _next(self) -> Fill | None:
        return await self.requested_fill()

    async def requested_fill(self) -> Fill | None:
        """Wait for the next fill.

        Returns ``None`` when the broadcast closes, or when a reader still on the track renews it,
        whose next producer's own handler serves it. Raises the track's error on abort and
        ``Error.Cancelled`` on explicit :meth:`cancel`. This handler doesn't keep the track live:
        once the track closes, finished or not, it goes on serving the groups below where the
        track ended until then.
        """
        fill = await self._inner.requested_fill()
        return None if fill is None else Fill(fill)

    def create_group(self, payload: bytes, timestamp: Timestamp) -> GroupProducer:
        """Create a group at its first frame's ``timestamp``, below the newest group or not.

        For out-of-order or replayed tracks. A group below it the track never produced stays
        owed while this handle (or another) lives, so a reader waits on it; once the last one is
        cancelled or released, those groups are skipped. A group already skipped is refused.
        """
        return GroupProducer(self._inner.create_group(Frame(payload, timestamp)._ffi()))

    def skip_groups(self, start: int, end: int) -> None:
        """Declare that groups ``start`` up to the exclusive ``end`` will never be produced.

        Below the newest group or not: readers move past them. A fresh skip is protected through
        the publisher's finite Max Age, then up to 1,024 retired skip runs are retained. Once both
        indexes forget it, creating a group there may succeed again. A group already finished
        keeps what it is and one still being written ends skipped. Keep a sufficiently long
        history handler authoritative for retired read verdicts and preserve skipped keys across
        replay.
        """
        self._inner.skip_groups(start, end)

    def drop_groups(self, start: int, end: int) -> None:
        """Declare that groups ``start`` up to the exclusive ``end`` will not be produced.

        Below the newest group or not: each drops as not found, so readers move past it. Unlike a
        skip it says nothing of whether a group ever existed, and a drop is not final:
        :meth:`create_group` may create one again, though a reader the drop already moved past
        never sees it. A group already written keeps what it is. Once the track's end is
        declared, naming a group at or past it raises and records nothing.
        """
        self._inner.drop_groups(start, end)

    def cancel(self) -> None:
        """Cancel current and future fill waits."""
        self._inner.cancel()


class BroadcastRequests(_Stream[TrackRequest]):
    """Async source of tracks requested by subscribers.

    Hold this object while subscriptions to unknown tracks should be accepted.
    Usable as an async context manager that cancels on exit.
    """

    def __init__(self, inner: MoqBroadcastRequests) -> None:
        self._inner = inner

    async def _next(self) -> TrackRequest | None:
        return await self.requested_track()

    async def requested_track(self) -> TrackRequest | None:
        """Await the next track a subscriber requested but that isn't published yet,
        or ``None`` once the broadcast closes."""
        request = await self._inner.requested_track()
        return None if request is None else TrackRequest(request)

    def datagrams(self) -> DatagramRequests:
        """Serve on-demand datagram tracks through their own request queue."""
        from .datagram import DatagramRequests

        return DatagramRequests(self._inner.datagrams())

    def cancel(self) -> None:
        """Stop accepting track requests and release the underlying handle."""
        self._inner.cancel()


class BroadcastProducer:
    """Wraps MoqBroadcastProducer with a cleaner interface.

    It fills tracks; announcing belongs to the :class:`moq.Route` that
    :meth:`moq.OriginProducer.route` returns, the way to publish at a path.
    Constructing one directly creates a standalone broadcast for local pub/sub.
    """

    def __init__(self) -> None:
        self._inner = MoqBroadcastProducer()

    @classmethod
    def _from_inner(cls, inner: MoqBroadcastProducer) -> BroadcastProducer:
        """Wrap an existing FFI producer (e.g. one created from an origin)."""
        self = cls.__new__(cls)
        self._inner = inner
        return self

    def requests(self) -> BroadcastRequests:
        """Accept subscriptions to tracks that are not published yet."""
        return BroadcastRequests(self._inner.requests())

    def create_datagrams(self, name: str, info: DatagramInfo | None = None) -> DatagramProducer:
        """Create a live datagram track, independent of stream tracks with the same name."""
        from .datagram import DatagramProducer

        return DatagramProducer(self._inner.create_datagrams(name, info))

    def publish_track(self, name: str, info: TrackInfo | None = None) -> TrackProducer:
        """Create a track. Send any bytes, no codec validation. ``info`` sets track
        properties (priority, cache, timescale); omit for defaults. Raises
        ``moq.Error.Duplicate`` while a live track holds the name."""
        return TrackProducer(self._inner.publish_track(name, _track_info(info)))

    def consume(self) -> BroadcastConsumer:
        """Create a consumer that reads from this broadcast's tracks."""
        from .subscribe import BroadcastConsumer

        return BroadcastConsumer(self._inner.consume())

    def close(self) -> None:
        """End the broadcast for good: retract it and serve no new tracks.

        Tracks still open on it end with ``Unroutable`` (``Internal`` to a moq-transport reader),
        and their later calls raise ``moq.Error.Closed``; finish a track first to end it cleanly.
        Closing again is a no-op.
        """
        self._inner.close()
