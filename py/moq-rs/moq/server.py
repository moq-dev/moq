"""Server wrapper for accepting incoming sessions."""

from __future__ import annotations

import asyncio
from collections.abc import Sequence

from moq_ffi import MoqRequest, MoqServer, MoqServerConfig, MoqServerTls, MoqSessionOrigins, MoqTransport

from ._records import QuicConfig, _implementation, _strs
from .client import SessionOrigins
from .session import Session

# The network transport carrying a session.
Transport = MoqTransport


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

    async def accept(
        self,
        *,
        origins: MoqSessionOrigins | None = None,
    ) -> Session:
        """Complete the MoQ handshake and return the established session.

        None inherits the server's origin, or gives this session its own when the
        server has none; a supplied origin replaces it.

        The caller must hold the returned session to keep the connection
        alive; dropping it closes the session. Raises `Error.AlreadyResponded`
        if `accept()` or `reject()` has already been called.
        """
        return Session(await self._inner.accept(origins or SessionOrigins.SEPARATE()))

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
    """A bound MoQ server.

    Create one with ``await Server.listen(...)``. The returned server can be used directly or
    managed with ``async with`` to close its listener on exit.
    """

    def __init__(self, inner: MoqServer) -> None:
        self._inner = inner
        self._entered = False

    @classmethod
    async def listen(
        cls,
        bind: str = "[::]:443",
        *,
        tls_cert: Sequence[str] = (),
        tls_key: Sequence[str] = (),
        tls_generate: Sequence[str] = (),
        versions: Sequence[str] = (),
        quic: QuicConfig | None = None,
        implementation: str | None = None,
        origins: MoqSessionOrigins | None = None,
    ) -> Server:
        config = MoqServerConfig(
            bind=bind,
            versions=_strs(versions, "versions"),
            tls=MoqServerTls(
                cert=_strs(tls_cert, "tls_cert"),
                key=_strs(tls_key, "tls_key"),
                generate=_strs(tls_generate, "tls_generate"),
            ),
            quic=(quic or QuicConfig())._ffi(),
            implementation=_implementation(implementation),
            origins=origins or SessionOrigins.SEPARATE(),
        )
        return cls(await MoqServer.listen(config))

    async def __aenter__(self) -> Server:
        if self._entered:
            raise RuntimeError("server already entered; exit it before entering again")
        self._entered = True
        return self

    async def __aexit__(self, *exc) -> None:
        self._entered = False
        self.close()

    def close(self) -> None:
        """Stop accepting and release the listening socket synchronously."""
        self._inner.cancel()

    @property
    def local_addr(self) -> str:
        """The bound local address."""
        return self._inner.local_addr()

    def cert_fingerprints(self) -> list[str]:
        """SHA-256 fingerprints of the configured TLS certificates, hex-encoded."""
        return self._inner.cert_fingerprints()

    def __aiter__(self):
        return self

    async def __anext__(self) -> Request:
        request = await self._inner.accept()
        if request is None:
            raise StopAsyncIteration
        return Request(request)

    async def serve(self) -> None:
        """Accept every session in a loop, holding each one alive until it closes."""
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
