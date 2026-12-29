"""JSON tracks, mirroring the ``moq-json`` crate.

A producer takes over a :class:`~moq.TrackProducer`; the snapshot and
stream producers also advertise it in their broadcast's catalog (``json.tracks.<name>``) for as
long as they live, while the catalog has no window mode. A produced track can come from a request
as well as by name. A consumer takes a :class:`~moq.BroadcastConsumer` and a track's name, and
subscribes itself. Values are any JSON-serializable Python object.

Compression is the track's: publish it with ``TrackInfo(compression=Compression.deflate())``, which JSON benefits from,
and a consumer reads it with no option of its own.

Every write (a snapshot update, a stream append, a window push or pop) takes a timestamp on the
broadcast clock, the epoch every track in the broadcast shares: read it with
:meth:`moq.media.CatalogProducer.now`. The track needs a timescale (``TrackInfo(timescale=1000)``);
one without is refused.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from typing import Any

from moq_ffi import (
    MoqJsonSnapshotConfig,
    MoqJsonSnapshotConsumer,
    MoqJsonSnapshotProducer,
    MoqJsonStreamConsumer,
    MoqJsonStreamProducer,
    MoqJsonValue,
    MoqJsonWindowConfig,
    MoqJsonWindowConsumer,
    MoqJsonWindowEvent,
    MoqJsonWindowProducer,
    MoqJsonWindowTimed,
)

from . import publish, subscribe
from ._records import Subscription, Timestamp, _subscription
from ._stream import _Stream
from .publish import BroadcastProducer, TrackDemand

__all__ = [
    "SnapshotConsumer",
    "SnapshotProducer",
    "StreamConsumer",
    "StreamProducer",
    "Timed",
    "WindowConsumer",
    "WindowEvent",
    "WindowEventPop",
    "WindowEventPush",
    "WindowEventSkip",
    "WindowEventUnknown",
    "WindowProducer",
]


@dataclass(frozen=True)
class Timed:
    """A parsed JSON value and the timestamp of the frame that carried it.

    ``timestamp`` is on the broadcast clock, or :meth:`moq.Timestamp.unscaled` at the
    frame's group key on a scale-less track.
    """

    value: Any
    timestamp: Timestamp

    @staticmethod
    def _from_ffi(value: MoqJsonValue | None) -> Timed | None:
        if value is None:
            return None
        return Timed(value=json.loads(value.value), timestamp=Timestamp._from_ffi(value.timestamp))


class SnapshotProducer:
    """Publish a JSON value that consumers see as a single latest state (lossy).

    Each :meth:`update` supersedes the last; a late joiner only sees the newest value, encoded as
    snapshots and merge-patch deltas automatically. Set ``deltas=False`` to publish every update
    as a full snapshot in its own group. With deltas on, give the track a :class:`moq.TrackRefresh` ``ratio`` so a
    join after more than that many snapshots' worth of deltas asks for the value restated in a
    fresh group. A name the catalog already carries is refused.
    """

    def __init__(
        self,
        broadcast: BroadcastProducer,
        track: publish.TrackProducer,
        *,
        deltas: bool = True,
    ) -> None:
        config = MoqJsonSnapshotConfig(deltas=deltas)
        self._inner = MoqJsonSnapshotProducer(broadcast._inner, track._inner, config)

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this track has subscribers."""
        return TrackDemand(self._inner.demand())

    def update(self, value: Any, timestamp: Timestamp) -> None:
        """Publish a new value at ``timestamp`` on the broadcast clock.

        A no-op if unchanged from the previous update.
        """
        self._inner.update(json.dumps(value), timestamp._ffi())

    def finish(self) -> None:
        """Finish the track, closing any open group."""
        self._inner.finish()

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


class StreamProducer:
    """Publish an ordered log of JSON records (lossless).

    Every :meth:`append` is preserved and delivered in order. A name the catalog already carries is
    refused. Released unfinished, it ends its track cleanly while nobody reads it. A log has a single
    incarnation, so don't release and recreate one a reader may still want under the same name: keep
    it while idle, or use a fresh name or broadcast.
    """

    def __init__(self, broadcast: BroadcastProducer, track: publish.TrackProducer) -> None:
        self._inner = MoqJsonStreamProducer(broadcast._inner, track._inner)

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this track has subscribers."""
        return TrackDemand(self._inner.demand())

    def append(self, value: Any, timestamp: Timestamp) -> None:
        """Append one record to the log at ``timestamp`` on the broadcast clock."""
        self._inner.append(json.dumps(value), timestamp._ffi())

    def finish(self) -> None:
        """Finish the track, closing the group."""
        self._inner.finish()

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


class SnapshotConsumer(_Stream[Timed]):
    """Async iterator over a JSON snapshot track, yielding each state in order (lossy).

    Each item is a :class:`Timed`. Every group a newer one supersedes is skipped; :meth:`latest`
    skips to the newest state instead. The consumer subscribes to the track ``name`` on
    ``broadcast`` itself, asking for ``subscription`` (moq-net's defaults when ``None``); a read
    waits for that subscription and raises if it fails. A stated ``Delay.min`` raises
    ``moq.Error.Unsupported``. Usable as an async context manager that cancels on exit.

    A zero ``Delay.max`` skips a snapshot the moment a newer one arrives. A reader that holds each
    snapshot until media reaches its timestamp sets it to its playout delay, so a superseded
    snapshot it may still need stays deliverable that long and iteration yields it.
    """

    def __init__(
        self,
        broadcast: subscribe.BroadcastConsumer,
        name: str,
        subscription: Subscription | None = None,
    ) -> None:
        self._inner = MoqJsonSnapshotConsumer(broadcast._inner, name, _subscription(subscription))

    async def _next(self) -> Timed | None:
        return Timed._from_ffi(await self._inner.next())

    async def latest(self) -> Timed | None:
        """Skip to the newest state, or wait for one. ``None`` once the track ends.

        Skipped states are gone; iteration continues after this one.
        """
        return Timed._from_ffi(await self._inner.latest())

    def cancel(self) -> None:
        """Cancel all current and future reads."""
        self._inner.cancel()


class StreamConsumer(_Stream[Timed]):
    """Async iterator over a JSON stream track, yielding every record in order (lossless).

    Each item is a :class:`Timed`. The consumer subscribes to the track ``name`` on ``broadcast``
    itself, asking for ``subscription`` (moq-net's defaults when ``None``) oldest first; a read
    waits for that subscription and raises if it fails. A stated ``Delay.min`` raises
    ``moq.Error.Unsupported``. Usable as an async context manager that cancels on exit.
    """

    def __init__(
        self,
        broadcast: subscribe.BroadcastConsumer,
        name: str,
        subscription: Subscription | None = None,
    ) -> None:
        self._inner = MoqJsonStreamConsumer(broadcast._inner, name, _subscription(subscription))

    async def _next(self) -> Timed | None:
        return Timed._from_ffi(await self._inner.next())

    def cancel(self) -> None:
        """Cancel all current and future next() calls."""
        self._inner.cancel()


class WindowProducer:
    """Publish a sliding window of JSON records: pushed at the back, popped from the front.

    Unlike a stream, which keeps every record in one group forever, a window rolls to new groups
    that restate the records it retains, so a reader can join at any point. Bound what it retains
    by popping, or with ``checkpoint_records`` for a window that is never popped: a reader that
    keeps up still sees every record, while one joining later is told the older ones were skipped.
    Give the track a :class:`moq.TrackRefresh` ``ratio`` so a join past it gets the window restated in a fresh group.

    Not advertised in the broadcast's catalog, which has no window mode; a reader names the track.
    Released unfinished, it ends its track cleanly while nobody reads it. A window has a single
    incarnation, so don't release and recreate one a reader may still want under the same name: keep
    it while idle, or use a fresh name or broadcast.
    """

    def __init__(
        self,
        track: publish.TrackProducer,
        *,
        checkpoint_records: int | None = None,
    ) -> None:
        config = MoqJsonWindowConfig(checkpoint_records=checkpoint_records)
        self._inner = MoqJsonWindowProducer(track._inner, config)

    def demand(self) -> TrackDemand:
        """A watch-only handle to whether this track has subscribers."""
        return TrackDemand(self._inner.demand())

    def push(self, value: Any, timestamp: Timestamp) -> None:
        """Append one record to the back of the window at ``timestamp`` on the broadcast clock."""
        self._inner.push(json.dumps(value), timestamp._ffi())

    def pop(self, count: int, timestamp: Timestamp) -> None:
        """Drop ``count`` records from the front of the window at ``timestamp``, clamped to what it holds."""
        self._inner.pop(count, timestamp._ffi())

    def cut(self) -> None:
        """Close the open group, so the next edit opens one restating the retained window.

        A no-op when no group is open. Cut at a natural boundary, such as the end of an utterance,
        so every edit so far sits in a group no later frame extends.
        """
        self._inner.cut()

    def finish(self) -> None:
        """Finish the track, closing any open group."""
        self._inner.finish()

    def close(self) -> None:
        """Release the track without finishing it, without waiting for garbage collection.

        Later calls raise ``moq.Error.Closed``; closing again is a no-op.
        """
        self._inner.close()


@dataclass(frozen=True)
class WindowEventPush:
    """A record joined the window at absolute ``index``."""

    index: int
    value: Any


@dataclass(frozen=True)
class WindowEventPop:
    """The records at these absolute indices left the window."""

    range: range


@dataclass(frozen=True)
class WindowEventSkip:
    """The records at these absolute indices will never be delivered.

    They were pushed and dropped while this reader was behind, or fell outside the producer's
    checkpoint when it joined.
    """

    range: range


@dataclass(frozen=True)
class WindowEventUnknown:
    """An event this version cannot name yet: read past it."""


WindowEvent = WindowEventPush | WindowEventPop | WindowEventSkip | WindowEventUnknown
"""One change to a window, as a :class:`WindowConsumer` sees it."""


def _window_event(timed: MoqJsonWindowTimed | None) -> Timed | None:
    if timed is None:
        return None
    event = timed.event
    value: WindowEvent
    if isinstance(event, MoqJsonWindowEvent.PUSH):
        value = WindowEventPush(index=event.index, value=json.loads(event.value))
    elif isinstance(event, MoqJsonWindowEvent.POP):
        value = WindowEventPop(range(event.start, event.end))
    elif isinstance(event, MoqJsonWindowEvent.SKIP):
        value = WindowEventSkip(range(event.start, event.end))
    elif isinstance(event, MoqJsonWindowEvent.UNKNOWN):
        value = WindowEventUnknown()
    else:
        raise TypeError(f"unknown window event: {event!r}")
    return Timed(value=value, timestamp=Timestamp._from_ffi(timed.timestamp))


class WindowConsumer(_Stream[Timed]):
    """Async iterator over a JSON window track, yielding each change in order.

    Each item is a :class:`Timed` whose ``value`` is a :class:`WindowEventPush`,
    :class:`WindowEventPop`, :class:`WindowEventSkip`, or :class:`WindowEventUnknown`.
    Group rolls never surface: a restated record this reader already has yields nothing. A record
    first learned of from a restatement (after a join, or while behind) carries that frame's
    timestamp, not its original push time.

    The consumer subscribes to the track ``name`` on ``broadcast`` itself, asking for
    ``subscription`` (moq-net's defaults when ``None``), and again when its newest group is lost,
    never repeating a change; a read waits for that subscription and raises if it fails. A stated
    ``Delay.min`` raises ``moq.Error.Unsupported``. Usable as an async context manager that cancels
    on exit.
    """

    def __init__(
        self,
        broadcast: subscribe.BroadcastConsumer,
        name: str,
        subscription: Subscription | None = None,
    ) -> None:
        self._inner = MoqJsonWindowConsumer(broadcast._inner, name, _subscription(subscription))

    async def _next(self) -> Timed | None:
        return _window_event(await self._inner.next())

    def cancel(self) -> None:
        """Cancel all current and future next() calls."""
        self._inner.cancel()
