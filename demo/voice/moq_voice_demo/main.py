"""CLI entrypoint: watch a MoQ relay for voice requests and serve Pipecat sessions."""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import re
import signal
import sys
import time
from collections.abc import Awaitable, Callable
from typing import Any

import moq
from loguru import logger

from .bot import SessionSpec, run_session
from .budget import GateStatus, Lease, SessionGate, seconds_until_utc_midnight
from .config import Config, redact_url
from .prompt import build_system_prompt, load_blog_context

_SESSION_ID_RE = re.compile(r"^[a-z0-9]{16}$")

# Time given to active sessions to finish draining `session-ending` on shutdown.
SHUTDOWN_TIMEOUT_SECS = 15.0

SessionRunner = Callable[[SessionSpec], Awaitable[None]]


def parse_request_id(prefix: str, path: str) -> str | None:
    """Extract the 16-char session id from `<prefix>/<id>.hang`, else None."""
    expected_prefix = f"{prefix}/"
    if not path.startswith(expected_prefix):
        return None
    rest = path[len(expected_prefix) :]
    if not rest.endswith(".hang"):
        return None
    session_id = rest[: -len(".hang")]
    if _SESSION_ID_RE.fullmatch(session_id) is None:
        return None
    return session_id


class StatusPublisher:
    """Publish live capacity on `voice/status` so browsers know availability over MoQ."""

    def __init__(self, broadcast: moq.BroadcastProducer) -> None:
        track = broadcast.publish_track(
            "status",
            moq.TrackInfo(timescale=1_000, compression=moq.Compression.deflate()),
        )
        self._catalog = moq.media.CatalogProducer(broadcast)
        self._producer = moq.json.SnapshotProducer(broadcast, track)
        self._stamped: int | None = None

    def publish(self, status: GateStatus) -> None:
        now = self._catalog.now()
        if now.scale is None:
            raise ValueError("the broadcast clock has no timescale")
        ticks = now.value * 1_000 // now.scale
        if self._stamped is not None and ticks <= self._stamped:
            ticks = self._stamped + 1
        self._stamped = ticks
        self._producer.update(status.to_payload(), moq.Timestamp(ticks, 1_000))

    def finish(self) -> None:
        self._producer.finish()


class VoiceWorker:
    """Follow incoming voice broadcasts on one relay and run bounded sessions."""

    def __init__(
        self,
        config: Config,
        *,
        system_prompt: str,
        greeting: str,
        runner: SessionRunner = run_session,
        wall: Callable[[], float] = time.time,
    ) -> None:
        self._config = config
        self._system_prompt = system_prompt
        self._greeting = greeting
        self._runner = runner
        self._wall = wall
        self._gate = SessionGate(
            max_sessions=config.max_sessions,
            max_duration_secs=config.max_duration_secs,
            daily_budget_secs=config.daily_budget_secs,
            wall=wall,
        )
        self._sessions: dict[str, asyncio.Task[None]] = {}
        self._status_pub: StatusPublisher | None = None
        self._midnight_task: asyncio.Task[None] | None = None

    def _emit_status(self) -> None:
        status = self._gate.status()
        if self._status_pub is not None:
            self._status_pub.publish(status)
        if status.budget_exhausted:
            if self._midnight_task is None or self._midnight_task.done():
                self._midnight_task = asyncio.create_task(self._wake_at_midnight())
        elif self._midnight_task is not None and not self._midnight_task.done():
            self._midnight_task.cancel()
            self._midnight_task = None

    async def _wake_at_midnight(self) -> None:
        await asyncio.sleep(seconds_until_utc_midnight(self._wall()))
        # Clear first so an early wake, still before the rollover, schedules another.
        self._midnight_task = None
        self._emit_status()

    async def _serve_session(self, lease: Lease, request_path: str) -> None:
        response_path = f"{self._config.response_prefix}/{lease.session_id}.hang"
        spec = SessionSpec(
            session_id=lease.session_id,
            relay_url=self._config.relay_url,
            request_path=request_path,
            response_path=response_path,
            system_prompt=self._system_prompt,
            greeting=self._greeting,
            duration_secs=lease.duration_secs,
            providers=self._config.providers,
        )
        try:
            await self._runner(spec)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception(f"[{lease.session_id}] session failed")
        finally:
            used = self._gate.release(lease)
            self._sessions.pop(lease.session_id, None)
            logger.info(f"[{lease.session_id}] ended used_secs={used}")
            self._emit_status()

    def handle_event(self, event: Any) -> None:
        """Process one announcement event from `client.announced(request_prefix)`."""
        # Other variants (such as `Unknown`) carry no `announce`.
        if not isinstance(event, (moq.AnnounceEventPresent, moq.AnnounceEventAbsent)):
            return
        path = event.announce.prefix
        session_id = parse_request_id(self._config.request_prefix, path)
        if session_id is None:
            return

        if isinstance(event, moq.AnnounceEventAbsent):
            task = self._sessions.get(session_id)
            if task is not None:
                logger.info(f"[{session_id}] caller unannounced, cancelling session")
                task.cancel()
            return

        if session_id in self._sessions:
            return

        result = self._gate.acquire(session_id)
        if not isinstance(result, Lease):
            logger.info(f"[{session_id}] refused reason={result}")
            self._emit_status()
            return

        logger.info(f"[{session_id}] admitted duration_secs={result.duration_secs}")
        self._sessions[session_id] = asyncio.create_task(
            self._serve_session(result, path),
            name=f"voice:{session_id}",
        )
        self._emit_status()

    async def run(self, stop: asyncio.Event) -> None:
        """Connect to the relay, publish `voice/status`, and handle callers until stopped."""
        logger.info(
            "starting voice demo worker relay={} request_prefix={} response_prefix={} "
            "max_sessions={} max_duration_secs={} daily_budget_secs={} fake={}",
            redact_url(self._config.relay_url),
            self._config.request_prefix,
            self._config.response_prefix,
            self._config.max_sessions,
            self._config.max_duration_secs,
            self._config.daily_budget_secs,
            self._config.fake,
        )
        async with moq.Client(self._config.relay_url) as client:
            async with client.route(self._config.status_path, hidden=True) as route:
                self._status_pub = StatusPublisher(route.broadcast)
                self._emit_status()
                route.announce()
                async with client.announced(self._config.request_prefix) as announced:
                    watcher: asyncio.Task[Any] = asyncio.create_task(self._watch(announced), name="voice:announced")
                    stopper: asyncio.Task[Any] = asyncio.create_task(stop.wait(), name="voice:stop")
                    try:
                        done, pending = await asyncio.wait(
                            {watcher, stopper},
                            return_when=asyncio.FIRST_COMPLETED,
                        )
                        for task in pending:
                            task.cancel()
                        await asyncio.gather(*pending, return_exceptions=True)
                        for task in done:
                            if not task.cancelled():
                                task.result()
                    finally:
                        await self.close()

    async def _watch(self, announced: Any) -> None:
        async for event in announced:
            self.handle_event(event)

    async def close(self) -> None:
        """Cancel active sessions and finish the status track cleanly."""
        if self._midnight_task is not None:
            self._midnight_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await self._midnight_task
            self._midnight_task = None

        tasks = list(self._sessions.values())
        for task in tasks:
            task.cancel()
        if tasks:
            with contextlib.suppress(TimeoutError):
                await asyncio.wait_for(
                    asyncio.gather(*tasks, return_exceptions=True),
                    timeout=SHUTDOWN_TIMEOUT_SECS,
                )

        if self._status_pub is not None:
            with contextlib.suppress(Exception):
                self._status_pub.finish()
            self._status_pub = None


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(prog="moq-voice-demo", description=__doc__)
    parser.add_argument(
        "--url",
        default=None,
        help="relay URL, with ?jwt=... when hosted (default: MOQ_URL, else http://localhost:4443)",
    )
    parser.add_argument(
        "--fake",
        action="store_true",
        help="use offline fake STT/LLM/TTS providers (no API keys required)",
    )
    parser.add_argument(
        "--log-level",
        default=None,
        help="log level (default: VOICE_LOG_LEVEL, else INFO)",
    )
    return parser.parse_args(argv)


async def _run_main(argv: list[str] | None = None) -> None:
    args = parse_args(argv)
    config = Config.from_environ(relay_url=args.url, fake=args.fake, log_level=args.log_level)

    logger.remove()
    # `diagnose` would print locals such as the relay URL's JWT in tracebacks, and
    # Pipecat's DEBUG records carry prompts, transcripts, and replies.
    logger.add(sys.stderr, level=config.log_level, diagnose=False, filter={"pipecat": "INFO"})

    blog_context: str | None = None
    if not config.fake and config.blog_url is not None:
        logger.info("loading blog archive from {}", config.blog_url)
        blog_context = await load_blog_context(config.blog_url)
    system_prompt, greeting = build_system_prompt(blog_context)

    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        with contextlib.suppress(NotImplementedError):
            loop.add_signal_handler(sig, stop.set)

    worker = VoiceWorker(config, system_prompt=system_prompt, greeting=greeting)
    await worker.run(stop)


def main(argv: list[str] | None = None) -> None:
    asyncio.run(_run_main(argv))


if __name__ == "__main__":
    main()
