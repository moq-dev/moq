"""Session wrapper for a MoQ connection, including its initial native dial."""

from __future__ import annotations

from collections.abc import Sequence

from moq_ffi import (
    MoqAllocator,
    MoqBandwidthConsumer,
    MoqCredential,
    MoqGrantConsumer,
    MoqRateControl,
    MoqRatePolicy,
    MoqReservation,
    MoqSession,
    MoqTokens,
    MoqTokenWatch,
    MoqViewer,
    MoqViewers,
)
from moq_ffi import MoqTransport as Transport

from ._records import _strs
from ._stream import _Stream
from .errors import is_shutdown
from .origin import OriginConsumer, OriginProducer
from .publish import TrackDemand
from .subscribe import BroadcastConsumer
from .types import ConnectionState, ConnectionStats, Grant, RateTarget, TokenStatus


class Session:
    """A MoQ connection, returned by `Client` and `Request.accept()`.

    Hold the session to keep the connection alive; dropping it closes the
    connection. As an async context manager it drains on a clean exit and
    cancels on an error::

        session = await request.accept()
        async with session:
            await session.closed()
    """

    def __init__(self, inner: MoqSession) -> None:
        self._inner = inner

    async def __aenter__(self) -> Session:
        return self

    async def __aexit__(self, *exc) -> None:
        # A body error is the failure worth reporting. Draining behind it would wait
        # out the deadline and replace it with a delivery timeout.
        if exc[0] is None:
            self.shutdown()
            await self.closed()
        else:
            self.cancel(0)

    async def closed(self) -> None:
        """Wait until the session is over.

        A client session resolves when its connection stops for good: it raises the
        terminal error when the connection gave up, and returns normally after a local
        :meth:`cancel`. After :meth:`shutdown`, it waits for the drain and raises
        delivery failures, or raises the cancel's error if :meth:`cancel` came first.
        Transient drops the reconnect loop rides out do not resolve this; watch
        :meth:`state_changed` for those. A server-accepted session reports a requested
        drain's result, otherwise raises the session's close reason."""
        await self._inner.closed()

    def state(self) -> ConnectionState:
        """Read the lifecycle phase, connect count, failure, version, and revision together."""
        return self._inner.state()

    @property
    def transport(self) -> Transport | None:
        """The negotiated transport, or ``None`` while disconnected or after the session closes.

        A client may use a different transport after reconnecting.
        """
        return self._inner.transport()

    async def state_changed(self, after: int) -> ConnectionState:
        """Wait for a revision different from ``after`` without sharing a watcher cursor.

        Pass the revision from this session's last snapshot. Changes between the read
        and wait return immediately. The final snapshot reports ``CLOSED``; waiting
        again at that revision raises the close reason.
        """
        return await self._inner.state_changed(after)

    def cancel(self, code: int) -> None:
        """Close the session with the given error code."""
        self._inner.cancel(code)

    def shutdown(self) -> None:
        """Request a draining close now; await :meth:`closed` for its result.

        After :meth:`cancel` there is nothing to drain, and :meth:`closed` raises the
        cancel's error (``Error.Closed`` for code 0, a clean close).

        ``moq-lite-05`` and newer wait for the peer to receive finished tails; older
        Lite versions and IETF wait only for transport ACKs.
        """
        self._inner.shutdown()

    def publish(self) -> OriginProducer:
        """The publish-side origin: where local broadcasts are advertised to
        the remote. Either the origin wired before connect/accept, or one
        auto-created if none was set."""
        return OriginProducer._from_inner(self._inner.publish())

    def consume(self) -> OriginConsumer:
        """The subscribe-side origin: a read handle for announcements pushed by
        the remote."""
        return OriginConsumer(self._inner.consume())

    def consume_broadcast(self, path: str) -> BroadcastConsumer:
        """Consume a named broadcast directly over this session without waiting for
        prior announcements or discovery."""
        return BroadcastConsumer(self._inner.consume_broadcast(path))

    def stats(self) -> ConnectionStats:
        """Snapshot the current connection statistics (RTT, bandwidth estimates,
        byte/packet counters). Cheap to call; intended for periodic polling.

        Individual fields are ``None`` when the transport backend doesn't report them."""
        return ConnectionStats._from_ffi(self._inner.stats())

    def grants(self) -> GrantConsumer:
        """Follow the grant the peer gave this session.

        Each call returns an independent consumer. A client session's grant follows
        each reconnect, reading ``None`` while offline."""
        return GrantConsumer(self._inner.grants())

    def credential(self, token: str) -> Credential:
        """Present a request token on this session, for a route or claim to carry with
        :meth:`Route.set_auth` or :meth:`Claim.set_auth`.

        On moq-transport it rides each naming route's announcing request; on moq-lite it
        needs AUTH, where it earns a grant. A client session presents it again on every
        reconnect, and with no session live it waits for the next one. Raises
        ``moq.Error.Config`` for an empty token."""
        return Credential(self._inner.credential(token))

    def tokens(self) -> Tokens | None:
        """The credentials a native client session presents, to replace while it runs.

        ``None`` for a server-accepted session, which presents none."""
        inner = self._inner.tokens()
        return None if inner is None else Tokens(inner)

    def recv_bandwidth(self) -> BandwidthConsumer | None:
        """Hold an owned receive-estimate consumer; releasing the last one stops PROBE."""
        inner = self._inner.recv_bandwidth()
        return None if inner is None else BandwidthConsumer(inner)

    def allocator(self) -> Allocator:
        """The session's bandwidth allocator.

        Every call returns a handle to the same registry, so reservations made
        through one are visible to the others. A client handle survives
        reconnects: the grant is ``None`` while disconnected and resumes on the
        next connection.
        """
        return Allocator(self._inner.allocator())

    def viewers(self) -> Viewers:
        """The session's viewers, dividing the receive estimate among watched broadcasts.

        Every call returns a handle to the same registry, and the session sends
        what its viewers' ceilings add up to as its PROBE target. A client handle
        survives reconnects: a viewer reads ``None`` while disconnected and
        resumes on the next connection.
        """
        return Viewers(self._inner.viewers())


class GrantConsumer:
    """Follows the grant a session's peer gave it, returned by :meth:`Session.grants`.

    AUTH is only on ``moq-lite-07``; elsewhere the grant stays ``None``. Iterate
    it for the current grant and then each change, until the session ends::

        async for grant in session.grants():
            print(grant)
    """

    def __init__(self, inner: MoqGrantConsumer) -> None:
        self._inner = inner
        self._started = False

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc) -> None:
        self.cancel()

    def __aiter__(self):
        return self

    async def __anext__(self) -> Grant | None:
        if not self._started:
            self._started = True
            return Grant._from_ffi(self._inner.read())
        try:
            return await self.changed()
        except Exception as err:
            if is_shutdown(err):
                raise StopAsyncIteration from None
            raise

    def grant(self) -> Grant | None:
        """The grant now, or ``None`` until the peer first answers a token.

        A client session reads ``None`` while it reconnects."""
        return Grant._from_ffi(self._inner.grant())

    async def changed(self) -> Grant | None:
        """Wait for the grant to differ from the one this last returned, or held when
        it was made, returning it.

        Raises once nothing will change it again: a client's connection or a server's
        session ended, or :meth:`cancel`. A reconnect is not an end."""
        self._started = True
        return Grant._from_ffi(await self._inner.changed())

    def cancel(self) -> None:
        """Cancel all current and future :meth:`changed` calls."""
        self._inner.cancel()


class Credential:
    """A request token a session presents, returned by :meth:`Session.credential`.

    It stays presented until :meth:`cancel`, or until it is dropped and no route or claim
    names it, answered or not. Usable as an async context manager that cancels it on exit.
    """

    def __init__(self, inner: MoqCredential) -> None:
        self._inner = inner

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc) -> None:
        self.cancel()

    async def answered(self) -> None:
        """Wait for the peer's first verdict on the token.

        Returns once a peer accepts it, at once on moq-transport, where only the requests
        that name it carry the token. Raises the peer's refusal carrying its code,
        ``moq.Error.Unsupported`` when nothing can carry a token (moq-lite without AUTH), and
        ``moq.Error.Cancelled`` once :meth:`cancel` ran."""
        await self._inner.answered()

    def cancel(self) -> None:
        """Release the credential now: withdrawn at once unless a route or claim still
        names it, and every :meth:`answered` call raises ``moq.Error.Cancelled``."""
        self._inner.cancel()


class TokenWatch(_Stream[TokenStatus]):
    """Iterate over one token's current status and changes until shutdown.

    Use as an async context manager to cancel the watch on exit.
    """

    def __init__(self, inner: MoqTokenWatch) -> None:
        self._inner = inner
        self._started = False

    def status(self) -> TokenStatus:
        """Read the current status without consuming a change, even after cancellation."""
        return TokenStatus._from_ffi(self._inner.status())

    async def changed(self) -> TokenStatus:
        """Wait for the status to differ from the one this last returned, or held when it was made."""
        self._started = True
        return TokenStatus._from_ffi(await self._inner.changed())

    async def _next(self) -> TokenStatus | None:
        try:
            if not self._started:
                self._started = True
                return TokenStatus._from_ffi(self._inner.read())
            return TokenStatus._from_ffi(await self._inner.changed())
        except Exception as err:
            if is_shutdown(err):
                return None
            raise

    def cancel(self) -> None:
        """End current and future waits without withdrawing the token."""
        self._inner.cancel()


class Tokens:
    """The credentials a native client session presents, returned by :meth:`Session.tokens`."""

    def __init__(self, inner: MoqTokens) -> None:
        self._inner = inner

    def set(self, tokens: Sequence[str]) -> None:
        """Replace the credentials every dial presents, such as before the current ones expire.

        A caller-configured URL carrying ``?jwt=`` cannot be combined with a non-empty list.
        This does not check that: the next dial of such a URL ends the session with
        ``MoqError.Config``. The first token is the connection credential, and each other one
        widens the grant over in-band AUTH. A peer-supplied GOAWAY redirect's own non-empty
        ``?jwt=`` is the connection credential instead, and then every token rides AUTH. The
        next dial presents them,
        and a live session with in-band AUTH presents them at once, withdrawing each
        replaced token once its replacements are answered, even when one is refused.
        """
        self._inner.set(_strs(tokens, "tokens"))

    def watch(self, token: str) -> TokenWatch:
        """Follow one token without presenting it. An empty token raises ``moq.Error.Config``."""
        return TokenWatch(self._inner.watch(token))

    async def answered(self) -> None:
        """Wait for the peer's first verdict on the tokens the last ``set`` newly presented.

        Returns once each is granted, in band or as a later dial's connection credential.
        On moq-transport a request can use the old grant, so a replacement primary may
        wait until the next dial.
        A token the set kept counts only once refused, and nothing is re-checked after the
        answer. Raises the peer's refusal carrying its code, ``moq.Error.Unsupported`` when
        the session cannot carry an in-band token, or the connection's close reason."""
        await self._inner.answered()


class BandwidthConsumer:
    """An owned bandwidth estimate, in bits per second, returned by :meth:`Session.recv_bandwidth`."""

    def __init__(self, inner: MoqBandwidthConsumer) -> None:
        self._inner = inner

    def rate(self) -> int | None:
        """The current estimate, or None while unavailable."""
        return self._inner.rate()

    async def rate_changed(self) -> int | None:
        """Wait for the estimate to change and return the new rate, raising when its producer closes."""
        return await self._inner.rate_changed()

    def cancel(self) -> None:
        """Release this consumer's demand, including a pending wait."""
        self._inner.cancel()


class Allocator:
    """Divides one connection's send estimate among the tracks sharing it.

    Minted by :meth:`Session.allocator`. Clones share one reservation registry.
    """

    def __init__(self, inner: MoqAllocator) -> None:
        self._inner = inner

    def reserve(self, demand: TrackDemand, max_bps: int) -> Reservation:
        """Reserve up to ``max_bps`` for the track ``demand`` watches.

        Every track producer hands out its ``demand()``. ``max_bps`` is a
        ceiling, not a measurement: reserve the most the track can ever send.
        Drop or cancel the reservation to hand the room back.
        """
        return Reservation(self._inner.reserve(demand._inner, max_bps))


class Reservation:
    """One track's standing claim on an :class:`Allocator`.

    :meth:`rate` is a snapshot: ``None`` means no estimate, so hold the
    current rate, and ``0`` is a real zero rate. While nothing subscribes (on
    a session's allocator, nothing through its own connection) it is the
    share the track would get.
    """

    def __init__(self, inner: MoqReservation) -> None:
        self._inner = inner

    def rate(self) -> int | None:
        """This reservation's slice right now, in bits per second."""
        return self._inner.rate()

    def update(self, max_bps: int) -> None:
        """Change the ceiling, keeping the same claim. Does nothing after :meth:`cancel`."""
        self._inner.update(max_bps)

    def cancel(self) -> None:
        """Let go of the claim now rather than when this handle is collected. Terminal.

        One from :meth:`Allocator.reserve` returns its slice to the other reservations; a
        producer's own claim stays the producer's, and only this view of it ends. :meth:`rate`
        is ``None`` afterward.
        """
        self._inner.cancel()


class Viewers:
    """Divides one connection's receive estimate among the broadcasts watched over it.

    Minted by :meth:`Session.viewers`. Handles from one session share a registry.
    """

    def __init__(self, inner: MoqViewers) -> None:
        self._inner = inner

    def watch(self, max_bps: int) -> Viewer:
        """Watch a broadcast receiving at most ``max_bps``, returning its viewer.

        ``max_bps`` is a ceiling: what the largest rendition the player would
        switch to needs, not what it is receiving. Drop the viewer once the
        broadcast stops being watched, or cancel it. Holding one requests the receive
        estimate, like :meth:`Session.recv_bandwidth`. Raises
        ``moq.Error.OutOfRange``, watching nothing, when the ceilings would sum
        above ``2**53 - 1``.
        """
        return Viewer(self._inner.watch(max_bps))

    def set_target(self, target_bps: int | None) -> None:
        """Send ``target_bps`` as the PROBE target instead of the viewers' sum.

        ``None`` follows the viewers again, and ``0`` sends no target. Raises
        ``moq.Error.OutOfRange``, keeping the previous override, above ``2**53 - 1``.
        """
        self._inner.set_target(target_bps)


class Viewer:
    """One watched broadcast's standing claim on :class:`Viewers`.

    :meth:`rate` is a snapshot: ``None`` means no receive estimate, so hold the
    current selection, and ``0`` is a real zero rate.
    """

    def __init__(self, inner: MoqViewer) -> None:
        self._inner = inner

    def rate(self) -> int | None:
        """This viewer's slice of the receive estimate right now, in bits per second."""
        return self._inner.rate()

    def update(self, max_bps: int) -> None:
        """Change the ceiling, keeping the same claim.

        Raises ``moq.Error.OutOfRange``, keeping the previous ceiling, when the
        ceilings would sum above ``2**53 - 1``, and ``moq.Error.Cancelled`` after :meth:`cancel`.
        """
        self._inner.update(max_bps)

    def cancel(self) -> None:
        """Stop watching now rather than when this handle is collected, returning its slice of
        the receive estimate to the other viewers. :meth:`rate` is ``None`` afterward. Terminal.
        """
        self._inner.cancel()


class RateControl:
    """Turns a :class:`Reservation`'s grant into a sender's :data:`RateTarget`.

    The same policy moq's own encoders follow: drops apply at once, raises climb
    at most 25% per second, and moves under 5% are ignored. For a sender that
    encodes on its own, such as a pre-encoded track: call :meth:`update` on every
    frame and apply what it returns.

    Pass ``lower_bps``, the next lower rendition's ``max_bps``, for a rendition
    encoded beside lower ones of the same source: a grant below
    ``(max_bps + 2 * lower_bps) / 3`` then disables it while a session probes for
    the reservation.
    """

    def __init__(self, max_bps: int, *, lower_bps: int | None = None) -> None:
        self._inner = MoqRateControl(MoqRatePolicy(max_bps=max_bps, lower_bps=lower_bps))

    def target(self) -> RateTarget:
        """What the sender should currently be doing."""
        return self._inner.target()

    def update(self, reservation: Reservation) -> RateTarget | None:
        """Feed ``reservation``'s grant, returning a new target worth applying, or ``None``."""
        return self._inner.update(reservation._inner)
