"""Server wrapper for accepting incoming sessions."""

from __future__ import annotations

import asyncio
from collections.abc import Sequence
from typing import NamedTuple

from moq_ffi import MoqRequest, MoqServer, MoqServerConfig, MoqServerTls, MoqTransport

from ._records import QuicConfig, _implementation, _strs
from .origin import OriginProducer
from .session import Session

# The network transport carrying an incoming session.
Transport = MoqTransport


class _Listening(NamedTuple):
    """A server's bound listener, set by entering it and cleared by exiting."""

    inner: MoqServer
    local_addr: str


class Request:
    """Wraps MoqRequest, an incoming session that can be accepted or rejected.

    Use `await request.accept()` to complete the handshake,
    `await request.reject(code)` to reject with an application error code, or
    `await request.reject_unauthorized()` to refuse its credentials.

    Dropping a Request without responding closes the underlying connection
    silently; reject it to send an explicit MoQ error.
    """

    def __init__(self, inner: MoqRequest) -> None:
        self._inner = inner

    @property
    def url(self) -> str | None:
        """The URL the client connected to, or `None` if the transport carries none."""
        return self._inner.url()

    @property
    def path(self) -> str:
        """The query-free request path, or an empty string for root/missing."""
        return self._inner.path()

    @property
    def query(self) -> str | None:
        """The encoded request query without `?`; it may contain credentials."""
        return self._inner.query()

    @property
    def peer_implementation(self) -> str | None:
        """The implementation the client advertised, like ``moq-py/0.6.0 moq-ffi/0.4.12 ...``.

        Peer-controlled: use it for logs and rollout counts, never to authorize.
        """
        return self._inner.peer_implementation()

    @property
    def transport(self) -> Transport:
        """The network transport carrying this session."""
        return self._inner.transport()

    async def accept(self, *, publish: OriginProducer | None = None, consume: OriginProducer | None = None) -> Session:
        """Complete the MoQ handshake and return the established session.

        None inherits the server's origin, or gives this session its own when the
        server has none; a supplied origin replaces it.

        The caller must hold the returned session to keep the connection
        alive; dropping it closes the session. Raises `Error.AlreadyResponded`
        if `accept()` or `reject()` has already been called.
        """
        return Session(
            await self._inner.accept(
                publish=publish._inner if publish is not None else None,
                consume=consume._inner if consume is not None else None,
            )
        )

    async def reject(self, code: int) -> None:
        """Reject the session with an application error code, sent verbatim.

        Use :meth:`reject_unauthorized` to refuse credentials.

        Raises `Error.AlreadyResponded` if the request was already answered.
        """
        await self._inner.reject(code)

    async def reject_unauthorized(self) -> None:
        """Reject the session as unauthorized: its credentials don't grant what it asked for.

        Raises `Error.AlreadyResponded` if the request was already answered.
        """
        await self._inner.reject_unauthorized()

    def cancel(self) -> None:
        """Cancel an in-flight `accept()` or `reject()` call."""
        self._inner.cancel()


class Server:
    """High-level MoQ server.

    With no origin provided, each accepted session gets its own isolated origin, so
    sessions don't see each other's broadcasts. Pass an origin to serve broadcasts to
    every session::

        origin = OriginProducer()
        async with Server("127.0.0.1:4443", tls_generate=["localhost"], publish=origin) as server:
            route = origin.route("live")  # announced while held
            await server.serve()

    Or hand-roll the accept loop if you need per-request control::

        async with Server("127.0.0.1:4443", tls_generate=["localhost"]) as server:
            async for request in server:
                if request.path == "/admin":
                    await request.reject_unauthorized()
                    continue
                session = await request.accept()  # hold to keep the connection alive

    Exiting the context manager stops accepting new sessions, closes every
    connection, and releases the listening socket so the address can be bound
    again immediately.

    Pass the same ``OriginProducer(proxy=True)`` as ``publish`` and ``consume`` to
    relay what one session publishes to every other.

    ``quic`` tunes the transport (:class:`QuicConfig`); ``None`` keeps the library default.
    ``implementation`` names the application to the peer, such as ``"my-app/1.2"``: its product
    tokens go ahead of this package's own.
    """

    def __init__(
        self,
        bind: str = "[::]:443",
        *,
        tls_cert: Sequence[str] = (),
        tls_key: Sequence[str] = (),
        tls_generate: Sequence[str] = (),
        versions: Sequence[str] = (),
        quic: QuicConfig | None = None,
        implementation: str | None = None,
        publish: OriginProducer | None = None,
        consume: OriginProducer | None = None,
    ) -> None:
        # With neither origin given, moq-ffi gives each accepted session its own.
        self._config = MoqServerConfig(
            bind=bind,
            versions=_strs(versions, "versions"),
            tls=MoqServerTls(
                cert=_strs(tls_cert, "tls_cert"),
                key=_strs(tls_key, "tls_key"),
                generate=_strs(tls_generate, "tls_generate"),
            ),
            quic=(quic or QuicConfig())._ffi(),
            implementation=_implementation(implementation),
            publish=None if publish is None else publish._inner,
            consume=None if consume is None else consume._inner,
        )

        # Binding while a bare MoqServer, until exit.
        self._state: MoqServer | _Listening | None = None

    async def __aenter__(self):
        if self._state is not None:
            raise RuntimeError("server already entered; exit it before entering again")
        inner = MoqServer(self._config)
        self._state = inner
        try:
            self._state = _Listening(inner, await inner.listen())
        except BaseException:
            self._state = None
            inner.cancel()
            raise
        return self

    async def __aexit__(self, *exc) -> None:
        state = self._state
        if isinstance(state, _Listening):
            self._state = None
            state.inner.cancel()

    def _listening(self) -> _Listening:
        if not isinstance(self._state, _Listening):
            raise RuntimeError("server not listening; use 'async with'")
        return self._state

    @property
    def local_addr(self) -> str:
        """The bound local address, available after entering the context manager."""
        return self._listening().local_addr

    def cert_fingerprints(self) -> list[str]:
        """SHA-256 fingerprints of the configured TLS certificates, hex-encoded.

        Useful for pinning a generated self-signed certificate in a browser
        via WebTransport's `serverCertificateHashes`.
        """
        return self._listening().inner.cert_fingerprints()

    def __aiter__(self):
        return self

    async def __anext__(self) -> Request:
        request = await self._listening().inner.accept()
        if request is None:
            raise StopAsyncIteration
        return Request(request)

    async def serve(self) -> None:
        """Accept every session in a loop, holding each one alive until it closes.

        Each session is handled by its own task that awaits `session.closed()`,
        so memory does not grow with the number of past connections. Session
        errors do not stop the accept loop. On exit, `serve()` cancels and
        awaits any remaining session tasks.

        To inspect or reject requests, iterate the server directly instead:

            async for request in server:
                if request.path == "/admin":
                    await request.reject_unauthorized()
                    continue
                session = await request.accept()
        """
        session_tasks: set[asyncio.Task[None]] = set()

        async def serve_session(request: Request) -> None:
            session = await request.accept()
            await session.closed()

        def session_done(task: asyncio.Task[None]) -> None:
            session_tasks.discard(task)
            if not task.cancelled():
                task.exception()

        try:
            async for request in self:
                task = asyncio.create_task(serve_session(request))
                session_tasks.add(task)
                task.add_done_callback(session_done)
        finally:
            for task in session_tasks:
                task.cancel()
            if session_tasks:
                await asyncio.gather(*session_tasks, return_exceptions=True)
