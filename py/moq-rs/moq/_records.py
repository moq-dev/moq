"""Root records the wrapper owns, as frozen dataclasses with Python defaults.

Media timestamps cross as exact :class:`Timestamp` records; durations cross as
``timedelta``. ``ClientTls`` lives here with the rest of the client
config, so a bare string passed for a list is refused instead of splitting into
characters.
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass, field
from datetime import timedelta
from importlib import metadata
from typing import cast

from moq_ffi import (
    MoqBackoff,
    MoqBound,
    MoqClientTls,
    MoqClientTrust,
    MoqCompression,
    MoqCongestionControl,
    MoqConnectionStats,
    MoqDatagram,
    MoqDelay,
    MoqFrame,
    MoqFrameHeader,
    MoqGrant,
    MoqOrder,
    MoqQuicConfig,
    MoqRange,
    MoqServerTls,
    MoqSubscription,
    MoqTimestamp,
    MoqTlsKeyPair,
    MoqTokenStatus,
    MoqTokenVerdict,
    MoqTrackInfo,
    MoqTrackRefresh,
    MoqWebSocketConfig,
    moq_subscription_defaults,
)

_MICROSECOND = timedelta(microseconds=1)


class Bound:
    """Constructors for duration bounds used by client and reconnect settings."""

    @staticmethod
    def DEFAULT() -> MoqBound:
        return cast(MoqBound, MoqBound.DEFAULT())

    @staticmethod
    def DURATION(*, value: timedelta) -> MoqBound:
        return cast(MoqBound, MoqBound.DURATION(value=value))

    @staticmethod
    def UNLIMITED() -> MoqBound:
        return cast(MoqBound, MoqBound.UNLIMITED())


def _bound(value: timedelta | MoqBound | None) -> MoqBound:
    if value is None:
        return cast(MoqBound, MoqBound.DEFAULT())
    if isinstance(value, timedelta):
        return cast(MoqBound, MoqBound.DURATION(value=value))
    return value


def _implementation(prefix: str | None) -> str:
    """The caller's product tokens, if any, then this package's, which moq-ffi advertises ahead of its own."""
    try:
        own = f"moq-py/{metadata.version('moq-rs')}"
    except metadata.PackageNotFoundError:
        # Imported from a source tree rather than an installed distribution.
        own = "moq-py/dev"
    return own if prefix is None else f"{prefix} {own}"


def _strs(value: Sequence[str], name: str) -> list[str]:
    # A str is itself a Sequence[str], so list() would split it into characters.
    if isinstance(value, str):
        raise TypeError(f"{name} takes a sequence of strings, not a str: {value!r}")
    return list(value)


@dataclass(frozen=True)
class Timestamp:
    """An exact media timestamp: ``value`` units at ``scale`` units per second.

    ``value`` is at most ``2**61 - 1`` and ``scale`` is non-zero and at most ``2**62 - 1``;
    a write past either bound raises ``moq.Error.TimeOverflow``. A read carries the
    track's timescale, and a write at another scale is floored to it.

    A scale-less track has no time, so there ``scale`` is ``None`` and ``value`` is the
    frame's group key (a datagram's key); build one with :meth:`unscaled`.
    """

    value: int
    scale: int | None

    @staticmethod
    def unscaled(key: int) -> Timestamp:
        """The scale-less timestamp at group key (or datagram key) ``key``."""
        return Timestamp(key, None)

    @staticmethod
    def from_timedelta(duration: timedelta) -> Timestamp:
        """Exactly ``duration``, at microsecond scale since that is a ``timedelta``'s own unit."""
        if duration < timedelta(0):
            raise ValueError(f"timestamp must not be negative: {duration}")
        return Timestamp(duration // _MICROSECOND, 1_000_000)

    def to_timedelta(self) -> timedelta:
        """This timestamp as a ``timedelta``, rounded down to a whole microsecond.

        The timestamp itself is exact; keep it, not the ``timedelta``, to republish a tick such as 90 kHz.
        Raises ``ValueError`` on an :meth:`unscaled` timestamp, which has no time, or on a
        scale that is not positive.
        """
        if self.scale is None:
            raise ValueError(f"an unscaled timestamp (key {self.value}) has no time")
        if self.scale <= 0:
            raise ValueError(f"timestamp scale must be positive: {self.scale}")
        return timedelta(microseconds=self.value * 1_000_000 // self.scale)

    def _ffi(self) -> MoqTimestamp:
        return MoqTimestamp(value=self.value, scale=self.scale)

    @staticmethod
    def _from_ffi(value: MoqTimestamp) -> Timestamp:
        return Timestamp(value.value, value.scale)


@dataclass(frozen=True)
class Frame:
    """A raw track frame: a payload and its presentation timestamp.

    On a scale-less track ``timestamp`` is :meth:`Timestamp.unscaled` at the frame's
    group key, on both publish and receive.
    """

    payload: bytes
    timestamp: Timestamp

    def _ffi(self) -> MoqFrame:
        return MoqFrame(payload=self.payload, timestamp=self.timestamp._ffi())

    @staticmethod
    def _from_ffi(frame: MoqFrame) -> Frame:
        return Frame(payload=frame.payload, timestamp=Timestamp._from_ffi(frame.timestamp))


@dataclass(frozen=True)
class FrameHeader:
    """A frame's header without its payload, as a metadata subscription reads it.

    ``size`` is the declared payload size in bytes, 0 for an empty frame. On a scale-less
    track ``timestamp`` is :meth:`Timestamp.unscaled` at the frame's group key.
    """

    size: int
    timestamp: Timestamp

    @staticmethod
    def _from_ffi(header: MoqFrameHeader) -> FrameHeader:
        return FrameHeader(size=header.size, timestamp=Timestamp._from_ffi(header.timestamp))


@dataclass(frozen=True)
class Datagram:
    """A datagram payload keyed by its timestamp.

    On a scale-less track ``timestamp`` is a bare :meth:`Timestamp.unscaled` key.
    """

    timestamp: Timestamp
    payload: bytes

    def _ffi(self) -> MoqDatagram:
        return MoqDatagram(timestamp=self.timestamp._ffi(), payload=self.payload)

    @staticmethod
    def _from_ffi(datagram: MoqDatagram) -> Datagram:
        return Datagram(
            timestamp=Timestamp._from_ffi(datagram.timestamp),
            payload=datagram.payload,
        )


@dataclass(frozen=True)
class Range:
    """A span of a track to deliver, mirroring moq-net's ``track::Range``.

    It runs from the group containing ``start`` through the group containing ``end``. Both are
    :meth:`Timestamp.unscaled` in the track's timescale; a scaled one is refused, since the
    subscription can't check its scale against the track. Every start is the first frame of
    its group, and every end includes its whole group.

    ``start`` is ``None`` for no start, which the subscription's :class:`Delay` places: a stated
    ``min`` is a live join that far behind the live edge (zero is the latest group), and an
    unstated one reaches back as far as ``max`` allows. A range with a ``start`` is history:
    every group it covers is delivered, bounded only by the publisher's max age, since ``max``
    applies only to ranges with no start. ``end`` is ``None`` to keep following the live edge.

    ``priority`` is in ``-128..=127``, higher first, and defaults to 0, the midpoint. ``order`` is
    which of its groups comes first, as the publisher sends them and :meth:`recv_group` returns
    those held, ``None`` for newest first. Before moq-lite-07 the publisher sends every range at
    the highest priority any asks, newest first.
    """

    start: Timestamp | None = None
    end: Timestamp | None = None
    priority: int = 0
    order: MoqOrder | None = None

    def _ffi(self) -> MoqRange:
        return MoqRange(
            start=None if self.start is None else self.start._ffi(),
            end=None if self.end is None else self.end._ffi(),
            priority=self.priority,
            order=self.order,
        )


@dataclass(frozen=True)
class Delay:
    """How far behind the live edge a subscriber or decoder plays, mirroring moq-net's ``track::Delay``.

    ``min`` is the target latency: the playout or jitter-buffer delay held behind the
    live edge. Once stated, zero included, a :class:`Range` with no start is a live join that
    far behind the live edge. ``None`` leaves it unstated: such a range reaches back as far as
    ``max`` allows, and a decoder starts it as zero. A ``min`` past ``max`` starts a live join
    no further back than the group covering the point ``max`` behind the live edge.
    ``max`` is how far a non-latest group may fall behind before a read stops waiting for it, and
    how far newer media may run past a missing group before a decoder gives it up. One already
    here is still returned, though a decoder passes over it too. Zero never waits, and ``None``
    sets no subscriber limit and leaves the publisher's max age alone to bound it. It bounds
    only ranges with no start; a range with a start is history.

    A bare ``Delay()`` is moq-net's default: no ``min`` and a zero ``max``.

    .. deprecated:: 0.22
        ``min``, which no subscription carries: state only ``max``. ``Delivery``, a max delay and
        an order, replaces this class in 0.23.
    """

    min: timedelta | None = None
    max: timedelta | None = timedelta(0)

    @classmethod
    def _from_ffi(cls, delay: MoqDelay) -> Delay:
        return cls(min=delay.min, max=delay.max)

    def _ffi(self) -> MoqDelay:
        return MoqDelay(min=self.min, max=self.max)


@dataclass(frozen=True)
class Subscription:
    """Subscriber-side delivery preferences, mirroring moq-net's ``track::Subscription``.

    ``delay`` is where a range with no start begins and how far a non-latest group may fall
    behind before a read stops waiting for it. ``ranges`` are the spans of the track to deliver, each with its
    own priority and order, ``None`` for one :class:`Range` with no start. With ``None``,
    media readers request buffered or historical groups oldest first, including decoder
    warmup. Live-edge joins and ordinary track subscriptions default to newest first.

    A bare ``Subscription()`` has moq-net's defaults, as :meth:`default` does.
    """

    delay: Delay = Delay()
    ranges: Sequence[Range] | None = None

    @classmethod
    def default(cls) -> Subscription:
        """moq-net's defaults: no ``delay.min`` and a zero ``delay.max``, which start at the newest group.

        A ``None`` subscription means the same; ``dataclasses.replace`` this one to change
        a field.
        """
        defaults = moq_subscription_defaults()
        return cls(
            delay=Delay._from_ffi(defaults.delay),
            # The FFI defaults never restrict ranges, so there is no record to convert.
            ranges=None,
        )

    def _ffi(self) -> MoqSubscription:
        return MoqSubscription(
            delay=self.delay._ffi(),
            ranges=None if self.ranges is None else [r._ffi() for r in self.ranges],
        )


def _subscription(subscription: Subscription | None) -> MoqSubscription | None:
    return None if subscription is None else subscription._ffi()


@dataclass(frozen=True)
class TrackRefresh:
    """When a subscriber asks a track's publisher for a new group, mirroring moq-net's ``track::Refresh``.

    A track opting in starts each group with an independent frame (a keyframe or a snapshot),
    so a new group is something the publisher can make on request; it hears the request
    through :meth:`TrackDemand.refresh`. ``ratio`` is how many times its first frame a group's
    later bytes may grow before a joining subscriber asks; zero asks on any join once a frame
    follows the first, and ``None`` leaves joins to ``interval`` alone. ``interval`` is how long
    after the newest group arrived a request may ask for another, ``None`` for no wait; it caps
    how often the publisher makes groups however many subscribers ask.

    A bare ``TrackRefresh()`` asks for nothing.
    """

    ratio: int | None = None
    interval: timedelta | None = None

    @classmethod
    def _from_ffi(cls, refresh: MoqTrackRefresh) -> TrackRefresh:
        return cls(ratio=refresh.ratio, interval=refresh.interval)

    def _ffi(self) -> MoqTrackRefresh:
        return MoqTrackRefresh(ratio=self.ratio, interval=self.interval)


@dataclass(frozen=True)
class TrackInfo:
    """Publisher-side track properties, mirroring moq-net's ``track::Info``.

    ``priority`` is in ``-128..=127``, higher first, and defaults to 0, the midpoint. It breaks
    ties between subscriptions of equal subscriber priority. ``max_age`` is how long a
    superseded group stays fresh: the default zero serves only the live edge, and
    ``None`` sets no publisher limit, leaving only the cache to bound it. ``refresh`` is
    when a subscriber asks for a new group, never by default. ``timescale`` is ticks per second:
    ``None`` means the track is untimed, on both publish and receive.
    ``compression`` compresses each group on the wire to peers that support it, ``None``
    sending frames as written; readers always see the original frames.
    """

    priority: int = 0
    max_age: timedelta | None = timedelta(0)
    refresh: TrackRefresh = TrackRefresh()
    timescale: int | None = None
    compression: MoqCompression | None = None

    def _ffi(self) -> MoqTrackInfo:
        return MoqTrackInfo(
            priority=self.priority,
            max_age=self.max_age,
            refresh=self.refresh._ffi(),
            timescale=self.timescale,
            compression=self.compression,
        )

    @staticmethod
    def _from_ffi(info: MoqTrackInfo) -> TrackInfo:
        return TrackInfo(
            priority=info.priority,
            max_age=info.max_age,
            refresh=TrackRefresh._from_ffi(info.refresh),
            timescale=info.timescale,
            compression=info.compression,
        )


def _track_info(info: TrackInfo | None) -> MoqTrackInfo | None:
    return None if info is None else info._ffi()


@dataclass(frozen=True)
class Backoff:
    """Retry pacing for the automatic reconnect.

    It paces redials of an established session, and of a first connect the relay closed with
    ``TOO_MANY_REQUESTS``: any other first connect raises its error rather than retrying.

    The delay starts at ``initial``, multiplies by ``multiplier`` after each failed
    attempt, and caps at ``max``. Use ``Bound.UNLIMITED()`` to lift the cap. After
    ``timeout`` of consecutive failures the connection gives up. ``None`` keeps each
    default: 200ms, x2, 5s, and no give-up. Zero means zero: ``timedelta(0)`` retries
    at once as ``initial`` or ``max``, and gives up at the first failure as ``timeout``.
    """

    initial: timedelta | None = None
    multiplier: int | None = None
    max: timedelta | MoqBound | None = None
    timeout: timedelta | None = None

    def _ffi(self) -> MoqBackoff:
        return MoqBackoff(
            initial=self.initial,
            multiplier=self.multiplier,
            max=_bound(self.max),
            timeout=self.timeout,
        )


TlsKeyPair = MoqTlsKeyPair


class ClientTrust:
    """Choose one server verification policy. Only use INSECURE for local development."""

    @staticmethod
    def SYSTEM() -> MoqClientTrust:
        return cast(MoqClientTrust, MoqClientTrust.SYSTEM())

    @staticmethod
    def ROOTS(roots: Sequence[str], *, system: bool = False) -> MoqClientTrust:
        """Trust PEM root files and optionally the platform roots."""
        return cast(MoqClientTrust, MoqClientTrust.ROOTS(roots=_strs(roots, "roots"), system=system))

    @staticmethod
    def FINGERPRINTS(hashes: Sequence[str]) -> MoqClientTrust:
        """Pin the server to one of the hex SHA-256 certificate fingerprints."""
        return cast(MoqClientTrust, MoqClientTrust.FINGERPRINTS(hashes=_strs(hashes, "hashes")))

    @staticmethod
    def INSECURE() -> MoqClientTrust:
        return cast(MoqClientTrust, MoqClientTrust.INSECURE())


@dataclass(frozen=True)
class ClientTls:
    """Verify the server with ``trust`` and optionally present an mTLS identity.

    ``host_name`` overrides the URL host for verification and SNI.
    """

    trust: MoqClientTrust = field(default_factory=ClientTrust.SYSTEM)
    identity: TlsKeyPair | None = None
    host_name: str | None = None

    def _ffi(self) -> MoqClientTls:
        return MoqClientTls(trust=self.trust, identity=self.identity, host_name=self.host_name)


class ServerTls:
    """Choose paired PEM files or generate a self-signed certificate."""

    @staticmethod
    def FILES(certs: Sequence[TlsKeyPair]) -> MoqServerTls:
        return cast(MoqServerTls, MoqServerTls.FILES(certs=list(certs)))

    @staticmethod
    def GENERATE(hostnames: Sequence[str]) -> MoqServerTls:
        return cast(MoqServerTls, MoqServerTls.GENERATE(hostnames=_strs(hostnames, "hostnames")))


@dataclass(frozen=True)
class QuicConfig:
    """QUIC transport tuning for a :class:`Client` or :class:`Server`.

    A client's WebSocket fallback takes only ``max_streams``, ``idle_timeout``, and ``ping_interval``.

    ``max_streams`` caps the concurrent streams the peer may open toward this endpoint, and
    those this endpoint opens (0 is refused); MoQ opens one per group, so a subscriber to many tracks wants it
    raised. ``idle_timeout`` is how long an idle connection survives (``None`` keeps each transport's
    own default, which ``idle_timeout_defaults()`` reports; set, it governs the WebSocket fallback
    too), and
    ``Bound.UNLIMITED()`` never drops one locally instead; ``ping_interval`` is how often
    an idle one sends a PING, derived from the idle timeout when ``None``. A zero idle timeout or
    PING interval is refused. ``gso`` and ``mtu_discovery`` leave the
    choice to the backend when ``None``, and a ``None`` ``congestion_control`` runs KBR. ``qlog`` is a
    directory, which must exist, for qlog traces.
    ``keylog=True`` writes TLS session secrets to the file ``SSLKEYLOGFILE`` names, for
    decrypting a capture; without ``SSLKEYLOGFILE`` the client or server refuses to build.
    ``None`` keeps the library default throughout.
    """

    max_streams: int | None = None
    idle_timeout: timedelta | MoqBound | None = None
    ping_interval: timedelta | None = None
    gso: bool | None = None
    mtu_discovery: bool | None = None
    congestion_control: MoqCongestionControl | None = None
    qlog: str | None = None
    keylog: bool = False

    def _ffi(self) -> MoqQuicConfig:
        return MoqQuicConfig(
            max_streams=self.max_streams,
            idle_timeout=_bound(self.idle_timeout),
            ping_interval=self.ping_interval,
            gso=self.gso,
            mtu_discovery=self.mtu_discovery,
            congestion_control=self.congestion_control,
            qlog=self.qlog,
            keylog=self.keylog,
        )


class WebSocketConfig:
    """WebSocket fallback for HTTP(S) URLs. DISABLED dials only QUIC."""

    @staticmethod
    def ENABLED(delay: timedelta | None = None) -> MoqWebSocketConfig:
        """Give QUIC a head start. Zero races both transports immediately."""
        return cast(MoqWebSocketConfig, MoqWebSocketConfig.ENABLED(delay=delay))

    @staticmethod
    def DISABLED() -> MoqWebSocketConfig:
        return cast(MoqWebSocketConfig, MoqWebSocketConfig.DISABLED())


@dataclass(frozen=True)
class ConnectionStats:
    """Transport metrics for a session; each field is ``None`` when unreported."""

    rtt: timedelta | None
    estimated_send_rate_bps: int | None
    bytes_sent: int | None
    bytes_received: int | None
    bytes_lost: int | None
    packets_sent: int | None
    packets_received: int | None
    packets_lost: int | None
    version: str | None = None
    """The negotiated protocol version, spelled like ``Client(versions=...)``."""
    datagrams_unrouted: int | None = None
    """Datagrams received for a subscription with no datagram track; ``None`` on a version without datagrams."""

    @staticmethod
    def _from_ffi(stats: MoqConnectionStats) -> ConnectionStats:
        return ConnectionStats(
            rtt=stats.rtt,
            estimated_send_rate_bps=stats.estimated_send_rate_bps,
            bytes_sent=stats.bytes_sent,
            bytes_received=stats.bytes_received,
            bytes_lost=stats.bytes_lost,
            packets_sent=stats.packets_sent,
            packets_received=stats.packets_received,
            packets_lost=stats.packets_lost,
            version=stats.version,
            datagrams_unrouted=stats.datagrams_unrouted,
        )


@dataclass(frozen=True)
class Grant:
    """What the peer lets this side do, in this side's own paths.

    Each prefix covers its path and everything beneath it. An empty list grants
    nothing in that direction; the empty prefix ``""`` grants everything.
    """

    publish: tuple[str, ...]
    """The broadcast prefixes this side may publish to the peer."""
    subscribe: tuple[str, ...]
    """The broadcast prefixes this side may subscribe to from the peer."""
    expires: timedelta | None = None
    """How long until the grant lapses, measured when it was read, or ``None`` for never."""

    @staticmethod
    def _from_ffi(grant: MoqGrant | None) -> Grant | None:
        if grant is None:
            return None
        return Grant(
            publish=tuple(grant.publish),
            subscribe=tuple(grant.subscribe),
            expires=grant.expires,
        )


@dataclass(frozen=True)
class TokenStatus:
    """One token's latest verdict and its own grant on the live session."""

    verdict: MoqTokenVerdict
    grant: Grant | None

    @staticmethod
    def _from_ffi(status: MoqTokenStatus) -> TokenStatus:
        return TokenStatus(verdict=status.verdict, grant=Grant._from_ffi(status.grant))
