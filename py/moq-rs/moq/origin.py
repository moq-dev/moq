"""Origin wrappers for announcements and broadcast discovery."""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING

from moq_ffi import (
    MoqAnnounce,
    MoqAnnounceConfig,
    MoqAnnounceConsumer,
    MoqAnnounceEvent,
    MoqBroadcastRequest,
    MoqClaim,
    MoqFollowing,
    MoqOriginConfig,
    MoqOriginConsumer,
    MoqOriginProducer,
    MoqRoute,
    MoqRouteOptions,
)

from ._stream import _Stream
from .publish import BroadcastProducer
from .subscribe import BroadcastConsumer
from .types import Identity

if TYPE_CHECKING:
    from .session import Credential

Announce = MoqAnnounce
"""A route over a prefix: the origin-relative ``prefix`` and the ``route`` serving it.

It carries no broadcast. Resolve a specific path with
:meth:`OriginConsumer.request`. By convention a publisher announces
each broadcast's exact path, so subscribers can enumerate broadcasts from routes.
"""

AnnounceEvent = MoqAnnounceEvent
"""What :class:`AnnounceConsumer` yields: :data:`AnnounceEventPresent` or
:data:`AnnounceEventAbsent`, each carrying an :data:`Announce` as ``announce``.

Another publisher identity taking a path over keeps it present; hold
:meth:`OriginConsumer.follow` to see the broadcast change.
"""

AnnounceEventPresent = MoqAnnounceEvent.PRESENT
"""A route now covers the path, which was absent; it may arrive unavailable."""

AnnounceEventAbsent = MoqAnnounceEvent.ABSENT
"""No route covers the path any more, whether its origin withdrew it or this side
let go of it; carries its last route."""


class AnnounceConsumer(_Stream[MoqAnnounceEvent]):
    """Async-iterable stream of :data:`AnnounceEvent` as they arrive.

    Usable as an async context manager; iterate with ``async for`` and it keeps
    yielding events until cancelled.
    """

    def __init__(self, inner: MoqAnnounceConsumer) -> None:
        self._inner = inner

    async def _next(self) -> MoqAnnounceEvent | None:
        return await self._inner.next()

    def cancel(self) -> None:
        """Stop iterating and release the underlying announcement stream."""
        self._inner.cancel()


class Following:
    """Follows a specific path across the publisher identities that serve it.

    ``await`` it (or call :meth:`available`) to get the :class:`BroadcastConsumer`
    once the broadcast becomes available, again for each identity that takes over,
    and ``None`` while the path is offline. Usable as an async context manager.
    """

    def __init__(self, inner: MoqFollowing) -> None:
        self._inner = inner

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc) -> None:
        self.cancel()

    async def available(self) -> BroadcastConsumer | None:
        """Await the next change to the publisher identity serving the path.

        The first call resolves the identity serving the path once one is announced, and
        never returns ``None``. Each later call returns another identity taking over (a
        restarted publisher, or a replacement session), or ``None`` once the path goes
        offline (or, when following an ``identity``, another one takes it over), then
        whatever serves it next. Drop what was read from the previous identity then: its
        tracks end when its session does.
        """
        broadcast = await self._inner.available()
        return BroadcastConsumer(broadcast) if broadcast is not None else None

    def __await__(self):
        return self.available().__await__()

    def cancel(self) -> None:
        """Stop waiting for the broadcast and release the underlying handle."""
        self._inner.cancel()


def _options(*, hidden: bool, cost: int, identity: Identity | None, epoch: int) -> MoqRouteOptions:
    return MoqRouteOptions(hidden=hidden, cost=cost, identity=identity, epoch=epoch)


class BroadcastRequest:
    """A requested broadcast that has not been answered yet."""

    def __init__(self, inner: MoqBroadcastRequest) -> None:
        self._inner = inner

    @property
    def path(self) -> str:
        """The requested broadcast path."""
        return self._inner.path()

    def route(self, *, hidden: bool = False, cost: int = 0, identity: Identity | None = None, epoch: int = 0) -> Route:
        """Answer with the path's own exact :class:`Route`, owning a new broadcast.

        Unless ``identity`` names one, the route takes the identity its claim lends when it
        first announces or :attr:`Route.identity` first reads it, so readers that resolved the
        path through the claim continue on it; its end then moves the claim to a fresh
        identity, so a job that restarts is a new stream. A claim that names its identity lends
        none, and the route mints its own. Created visible, it announces now and answers the
        waiting requesters; created ``hidden``, they wait until :meth:`Route.announce`, so the
        job can fill its catalog first, and cancelling the route before then refuses them.
        Ending the route withdraws only this path.
        """
        return Route(self._inner.route(_options(hidden=hidden, cost=cost, identity=identity, epoch=epoch)))

    def serve(self, broadcast: BroadcastConsumer) -> None:
        """Serve held content under the claim's continuous start space, without an exact route."""
        self._inner.serve(broadcast._inner)

    def reject(self, error_code: int) -> None:
        """Reject the request with an application error code."""
        self._inner.reject(error_code)


class Route:
    """An exact route on an origin, owning one broadcast.

    Hold it for as long as the route should stay advertised: dropping or cancelling it
    retracts it, as does closing its broadcast. A broadcast handle alone does not keep it
    announced. Usable as an async context manager that cancels the route on exit.
    """

    def __init__(self, inner: MoqRoute) -> None:
        self._inner = inner
        self._broadcast = BroadcastProducer._from_inner(inner.broadcast())

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc) -> None:
        self.cancel()

    @property
    def broadcast(self) -> BroadcastProducer:
        """The broadcast this route owns, to fill with tracks."""
        return self._broadcast

    @property
    def identity(self) -> Identity | None:
        """The stream this route serves now.

        A named identity never changes. A job's route takes its claim's current one when it
        first announces or when this first reads it. Read first, the job announces under it,
        and :meth:`announce` fails with ``Unroutable`` once the claim has moved past it, so a
        signer built from it stays valid. Withdrawing and announcing keep it. Once cancelled,
        it is the last one read or announced, or ``None`` for a hidden route that did neither."""
        return self._inner.identity()

    def announce(self) -> None:
        """Make the route visible, or keep it so.

        A route from :meth:`BroadcastRequest.route` also answers the requesters waiting on
        its path. Raises ``moq.Error.Closed`` once its broadcast closed.
        """
        self._inner.announce()

    def withdraw(self) -> None:
        """Hide the route from everyone, keeping its broadcast and identity.

        :meth:`announce` brings the same stream back; tracks already in flight carry on.
        """
        self._inner.withdraw()

    def set_cost(self, cost: int) -> None:
        """Re-price the route in place: lower wins among routes covering the same prefix.

        A hidden route keeps the price for when it next announces. Raises
        ``moq.Error.Closed`` once its broadcast closed.
        """
        self._inner.set_cost(cost)

    def set_auth(self, credential: Credential | None) -> None:
        """Swap the credential the route's announcing request carries, renewing it in place,
        or ``None`` to announce under the session's scope.

        Only the session it was minted on carries it. Raises ``moq.Error.Closed`` once its
        broadcast closed, keeping the credential it had, and ``moq.Error.Cancelled`` for a
        cancelled credential.
        """
        self._inner.set_auth(None if credential is None else credential._inner)

    def cancel(self) -> None:
        """Retract the route and release it now. Its broadcast lives on until
        :meth:`BroadcastProducer.close`."""
        self._inner.cancel()


class Claim(_Stream[BroadcastRequest]):
    """A prefix route on an origin: a claim that every path beneath a prefix can be served,
    yielding each request as it arrives.

    Hold it for as long as the claim should stay advertised: dropping or cancelling it
    retracts it and rejects the requests still waiting. Iterate it with ``async for`` for its
    :class:`BroadcastRequest` values: a ``break`` leaves the claim advertised, and cancelling the
    iterating task while it waits retracts it. Usable as an async context manager that cancels
    the claim on exit.
    """

    def __init__(self, inner: MoqClaim) -> None:
        self._inner = inner

    @property
    def identity(self) -> Identity:
        """The stream this claim serves now.

        A named identity never changes. Unnamed, the claim moves to a fresh one each time a
        job holding its current one ends. Withdrawing and announcing keep it."""
        return self._inner.identity()

    def announce(self) -> None:
        """Make the claim visible, or keep it so."""
        self._inner.announce()

    def withdraw(self) -> None:
        """Hide the claim from everyone, keeping its identity: :meth:`announce` brings it back.

        Requests beneath it are rejected meanwhile.
        """
        self._inner.withdraw()

    def set_cost(self, cost: int) -> None:
        """Re-price the claim in place: lower wins among routes covering the same prefix.

        A hidden claim keeps the price for when it next announces.
        """
        self._inner.set_cost(cost)

    def set_auth(self, credential: Credential | None) -> None:
        """Swap the credential the claim's announcing request carries, renewing it in place,
        or ``None`` to announce under the session's scope.

        Only the session it was minted on carries it. Raises ``moq.Error.Cancelled`` for a
        cancelled credential.
        """
        self._inner.set_auth(None if credential is None else credential._inner)

    async def _next(self) -> BroadcastRequest | None:
        # Breaking out of `async for` leaves the claim advertised; cancelling the task while it
        # waits retracts it, as in every binding.
        try:
            return await self.requested()
        except asyncio.CancelledError:
            self.cancel()
            raise

    async def requested(self) -> BroadcastRequest | None:
        """Await the next broadcast a consumer requests beneath this claim.

        Serve, route, or reject it; the requester stays pending until then. Returns
        ``None`` once the claim is retracted or the origin closes.
        """
        request = await self._inner.requested()
        return None if request is None else BroadcastRequest(request)

    def cancel(self) -> None:
        """Retract the claim and release it now, rejecting the requests still waiting."""
        self._inner.cancel()


class OriginConsumer:
    """The discovery side of an origin: find and subscribe to broadcasts.

    Iterate :meth:`announced` to watch broadcasts appear, :meth:`follow` a
    specific path across its publisher identities, or :meth:`request` one
    identity as soon as it can be served.
    """

    def __init__(self, inner: MoqOriginConsumer) -> None:
        self._inner = inner

    def announced(self, prefix: str = "", *, hidden: bool = False) -> AnnounceConsumer:
        """Iterate routes at or beneath ``prefix``, which holds no ``*``; empty lists every path.

        Paths with a segment starting with ``.`` below ``prefix`` are hidden unless ``hidden``.
        """
        return AnnounceConsumer(self._inner.announced(MoqAnnounceConfig(prefix=prefix, hidden=hidden)))

    def follow(self, path: str, *, identity: Identity | None = None) -> Following:
        """Follow the broadcast at ``path``, resolving each publisher identity that serves it.

        A broadcast created on this origin resolves once it is announced, like a
        remote one. Pass an ``identity`` to follow only that stream: another one
        taking over reads as ``None`` and is never handed out, and the stream is
        handed out again if it returns.
        """
        return Following(self._inner.follow(path, identity))

    async def request(self, path: str, *, identity: Identity | None = None) -> BroadcastConsumer:
        """Request the broadcast at ``path``, resolving one publisher identity as soon as it can be served.

        Resolves through the best announced route covering the path: an
        announced broadcast on this origin, a route a session announced (served
        on demand by that session), or a dynamic handler on the origin. An
        unannounced broadcast is unroutable. Unlike :meth:`follow`, this
        answers for what is reachable now and raises if nothing can serve the
        path. Pass an ``identity`` to refuse any other stream.
        """
        return BroadcastConsumer(await self._inner.request(path, identity))


class OriginProducer:
    """The publishing side of an origin: route broadcasts for consumers to discover.

    Call :meth:`route` to publish a broadcast at a path, :meth:`claim` to
    serve on-demand requests beneath a prefix, or :meth:`consume` for a matching
    :class:`OriginConsumer`.
    """

    def __init__(self, *, cache_capacity_bytes: int | None = None, standby: bool = False) -> None:
        self._inner = MoqOriginProducer(MoqOriginConfig(cache_capacity_bytes=cache_capacity_bytes, standby=standby))

    @classmethod
    def _from_inner(cls, inner: MoqOriginProducer) -> OriginProducer:
        """Wrap an existing FFI producer (e.g. the one a `Session` owns)."""
        self = cls.__new__(cls)
        self._inner = inner
        return self

    def consume(self) -> OriginConsumer:
        """Create a consumer that discovers the broadcasts this origin publishes."""
        return OriginConsumer(self._inner.consume())

    def route(
        self, path: str, *, hidden: bool = False, cost: int = 0, identity: Identity | None = None, epoch: int = 0
    ) -> Route:
        """Create a :class:`Route` at exactly ``path``, owning a new broadcast to fill.

        Visible at once unless ``hidden``: a hidden route is invisible and unroutable, for
        this origin's consumers and peers alike, until :meth:`Route.announce`, so create it
        hidden to fill the catalog first. ``cost`` prices it: lower wins. The route serves a
        fresh identity unless ``identity`` names a stable one, whose runs raise ``epoch``.
        Hold the route: dropping or cancelling it retracts it, and
        :meth:`BroadcastProducer.close` ends both.
        """
        return Route(self._inner.route(path, _options(hidden=hidden, cost=cost, identity=identity, epoch=epoch)))

    def claim(
        self, prefix: str, *, hidden: bool = False, cost: int = 0, identity: Identity | None = None, epoch: int = 0
    ) -> Claim:
        """Claim ``prefix`` and yield the requests beneath it as a :class:`Claim`.

        A claim covers ``prefix`` and every path beneath it (``""`` claims every
        path). A service that only serves some of them rejects the rest as they
        are requested. Hold the claim while it should stay advertised.
        """
        return Claim(self._inner.claim(prefix, _options(hidden=hidden, cost=cost, identity=identity, epoch=epoch)))
