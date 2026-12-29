"""Client wrapper for simplified connection with automatic origin wiring."""

from __future__ import annotations

from collections.abc import Sequence
from datetime import timedelta
from typing import NamedTuple, cast

from moq_ffi import (
    MoqBound,
    MoqClient,
    MoqClientConfig,
    MoqCongestionControl,
    MoqHandover,
    MoqIdleTimeouts,
    MoqReconnectMode,
    MoqRedirect,
    MoqRestart,
    MoqSessionOrigins,
    MoqWebSocketConfig,
    moq_idle_timeout_defaults,
    moq_versions,
)

from ._records import Backoff, ClientTls, QuicConfig, WebSocketConfig, _bound, _implementation, _strs
from .origin import AnnounceConsumer, Following, OriginConsumer, OriginProducer, Route
from .session import Session
from .subscribe import BroadcastConsumer
from .types import Identity, StableIdentity

CongestionControl = MoqCongestionControl
IdleTimeouts = MoqIdleTimeouts
Redirect = MoqRedirect
Handover = MoqHandover
Restart = MoqRestart


class SessionOrigins:
    """Constructors for the publishing and consuming origin topology."""

    @staticmethod
    def SEPARATE(
        publish: OriginProducer | None = None,
        consume: OriginProducer | None = None,
    ) -> MoqSessionOrigins:
        return cast(
            MoqSessionOrigins,
            MoqSessionOrigins.SEPARATE(
                publish=None if publish is None else publish._inner,
                consume=None if consume is None else consume._inner,
            ),
        )

    @staticmethod
    def SHARED(origin: OriginProducer) -> MoqSessionOrigins:
        return cast(MoqSessionOrigins, MoqSessionOrigins.SHARED(origin._inner))


class ReconnectMode:
    """Reconnect policy constructors for :class:`Client`.

    ``ONCE()`` ends after the first session. ``REDIAL`` accepts the ergonomic
    :class:`Backoff` record and defaults to the standard GOAWAY and restart policies.
    The raw generated values remain available from :mod:`moq_ffi`.
    """

    ONCE: type[MoqReconnectMode] = cast(type[MoqReconnectMode], MoqReconnectMode.ONCE)

    @staticmethod
    def REDIAL(
        backoff: Backoff | None = None,
        goaway: Handover | None = None,
        restart: Restart = Restart.REDIAL,
    ) -> MoqReconnectMode:
        return cast(
            MoqReconnectMode,
            MoqReconnectMode.REDIAL(
                backoff=(backoff or Backoff())._ffi(),
                goaway=goaway or Handover(redirect=Redirect.SAME_HOST),
                restart=restart,
            ),
        )


class _Connected(NamedTuple):
    """A client's connection, set by entering it and cleared by exiting."""

    inner: MoqClient
    session: Session
    publisher: OriginProducer
    consumer: OriginConsumer


def versions() -> list[str]:
    """The protocol versions offered by default, most preferred first, as ``versions`` spells them."""
    return moq_versions()


def idle_timeout_defaults() -> IdleTimeouts:
    """The default idle timeouts for QUIC and QMux (including WebSocket), for display while
    ``QuicConfig.idle_timeout`` is unset."""
    return moq_idle_timeout_defaults()


class Client:
    """High-level MoQ client with automatic origin wiring.

    In simple mode (no origin provided), publishing and consuming use isolated origins:

        async with Client("https://relay.example.com") as client:
            async for event in client.announced():
                ...

    In advanced mode, provide your own origin for full control:

        origin = OriginProducer()
        client = Client("https://relay.example.com", origins=SessionOrigins.SHARED(origin))

    The WebSocket fallback races QUIC for ``http(s)`` URLs after a 200 ms head start.
    Pass ``websocket=WebSocketConfig.DISABLED()`` against a QUIC-only relay, or a
    ``delay`` to change the head start:

        fallback = WebSocketConfig.ENABLED(delay=timedelta(milliseconds=50))
        client = Client("https://relay.example.com", websocket=fallback)

    For a relay that requires mTLS, pass a paired client certificate and key:

        identity = TlsKeyPair(cert="client.pem", key="client.key")
        client = Client("https://relay.example.com", tls=ClientTls(identity=identity))

    Entering returns once the first session is established. It raises the first dial's
    error instead, such as ``moq.Error.Connect``, ``moq.Error.Refused``
    when no later dial can work, or a relay refusing the credential
    (see ``moq.is_auth``), and never retries it: enter again to retry. Only a relay out of
    capacity (``TOO_MANY_REQUESTS``) is retried with backoff.

    Once established, the session reconnects with backoff when the transport drops, and
    broadcasts consumed through it ride out the gap. Pass ``mode=ReconnectMode.ONCE()``
    for a one-shot dial, or ``mode=ReconnectMode.REDIAL(backoff=...)`` to tune retry
    pacing. Watch :meth:`Session.state_changed` for the disconnect/reconnect transitions.

    ``versions`` restricts the protocol versions offered, most preferred first, spelled
    like ``"moq-lite-03"``; empty offers every supported version, which :func:`versions` lists.

    ``tokens`` are credentials every dial presents. A caller-configured URL carrying
    ``?jwt=`` cannot be combined with a non-empty list. The first token is the connection
    credential and each other one widens the session's grant over in-band AUTH. A peer-supplied
    GOAWAY redirect's own non-empty ``?jwt=`` is the connection credential instead, and then
    every token rides AUTH. Replace them before they expire through :meth:`tokens`.

    ``timeout`` bounds one connect, dial and handshake together (zero is refused), and
    ``timeout=Bound.UNLIMITED()`` waits forever instead.
    ``race`` and ``resolution_delay`` pace Happy Eyeballs. ``tls`` sets certificate trust
    and the mTLS identity (:class:`ClientTls`), and ``quic`` tunes the transport
    (:class:`QuicConfig`). ``None`` keeps the library default throughout.

    ``implementation`` names the application to the peer, such as ``"my-app/1.2"``: its product
    tokens go ahead of this package's own.
    """

    def __init__(
        self,
        url: str,
        *,
        bind: str | None = None,
        versions: Sequence[str] = (),
        tokens: Sequence[str] = (),
        timeout: timedelta | MoqBound | None = None,
        race: timedelta | None = None,
        resolution_delay: timedelta | None = None,
        tls: ClientTls | None = None,
        quic: QuicConfig | None = None,
        websocket: MoqWebSocketConfig | None = None,
        mode: MoqReconnectMode | None = None,
        healthy: timedelta | None = None,
        implementation: str | None = None,
        origins: MoqSessionOrigins | None = None,
    ) -> None:
        self._url = url
        self._config = MoqClientConfig(
            bind=bind,
            versions=_strs(versions, "versions"),
            tokens=_strs(tokens, "tokens"),
            timeout=_bound(timeout),
            race=race,
            resolution_delay=resolution_delay,
            tls=(tls or ClientTls())._ffi(),
            quic=(quic or QuicConfig())._ffi(),
            websocket=WebSocketConfig.ENABLED() if websocket is None else websocket,
            mode=mode or ReconnectMode.REDIAL(),
            healthy=healthy,
            implementation=_implementation(implementation),
            origins=origins or SessionOrigins.SEPARATE(),
        )

        # Connecting while a bare MoqClient, until exit.
        self._state: MoqClient | _Connected | None = None

    async def __aenter__(self):
        if self._state is not None:
            raise RuntimeError("client already entered; exit it before entering again")
        inner = MoqClient(self._config)
        self._state = inner
        try:
            session = Session(await inner.connect(self._url))
            # The session always exposes both sides, wired from the origins above or
            # auto-created, so publishing and discovery always have somewhere to go.
            self._state = _Connected(inner, session, session.publish(), session.consume())
        except BaseException:
            self._state = None
            inner.cancel()
            raise
        return self

    async def __aexit__(self, *exc) -> None:
        state = self._state
        if not isinstance(state, _Connected):
            return
        try:
            # A body error is the failure worth reporting. Draining behind it would
            # wait out the deadline and replace it with a delivery timeout. Cancel
            # rather than skip: dropping the last session closes the transport, so
            # one the caller kept a reference to would otherwise stay open.
            if exc[0] is None:
                state.session.shutdown()
                await state.session.closed()
            else:
                state.session.cancel(0)
        finally:
            self._state = None
            state.inner.cancel()

    def route(self, path: str, *, hidden: bool = False, cost: int = 0, identity: StableIdentity | None = None) -> Route:
        """Create a route at ``path`` owning a broadcast to fill.

        See :meth:`OriginProducer.route`.
        """
        return self._connected().publisher.route(path, hidden=hidden, cost=cost, identity=identity)

    def announced(self, prefix: str = "", *, hidden: bool = False) -> AnnounceConsumer:
        """Async-iterate broadcasts at or beneath ``prefix``.

        See :meth:`OriginConsumer.announced`.
        """
        return self._connected().consumer.announced(prefix, hidden=hidden)

    def follow(self, path: str, *, identity: Identity | None = None) -> Following:
        """Follow the broadcast at exactly ``path`` across its publisher identities.

        See :meth:`OriginConsumer.follow`.
        """
        return self._connected().consumer.follow(path, identity=identity)

    async def request(self, path: str, *, identity: Identity | None = None) -> BroadcastConsumer:
        """Request the broadcast at ``path``, resolving one publisher identity.

        Unless pinned, the request waits for covering sessions' initial announcements.

        See :meth:`OriginConsumer.request`.
        """
        return await self._connected().consumer.request(path, identity=identity)

    def _connected(self) -> _Connected:
        if not isinstance(self._state, _Connected):
            raise RuntimeError("not connected; use the client as an async context manager")
        return self._state

    @property
    def session(self) -> Session | None:
        """The established session, or `None` before entering / after exit."""
        return self._state.session if isinstance(self._state, _Connected) else None


def connect(
    url: str,
    *,
    bind: str | None = None,
    versions: Sequence[str] = (),
    tokens: Sequence[str] = (),
    timeout: timedelta | MoqBound | None = None,
    race: timedelta | None = None,
    resolution_delay: timedelta | None = None,
    tls: ClientTls | None = None,
    quic: QuicConfig | None = None,
    websocket: MoqWebSocketConfig | None = None,
    mode: MoqReconnectMode | None = None,
    healthy: timedelta | None = None,
    implementation: str | None = None,
    origins: MoqSessionOrigins | None = None,
) -> Client:
    """Shorthand for constructing a :class:`Client`.

    Use it directly as an async context manager:

        async with moq.connect("https://relay.example.com") as client:
            ...
    """
    return Client(
        url,
        bind=bind,
        versions=versions,
        tokens=tokens,
        timeout=timeout,
        race=race,
        resolution_delay=resolution_delay,
        tls=tls,
        quic=quic,
        websocket=websocket,
        mode=mode,
        healthy=healthy,
        implementation=implementation,
        origins=origins,
    )
