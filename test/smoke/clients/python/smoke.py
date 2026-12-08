"""Cross-language interop client for the smoke test (PyPI `moq-rs`, import `moq`).

publish:   read raw Annex-B H.264 from stdin (e.g. piped from ffmpeg) and feed
           it to a streaming importer, which infers frame boundaries.
subscribe: connect, find the video track in the catalog, and exit 0 as soon as
           any non-empty frame arrives (exit 1 on timeout / no data).

    ffmpeg ... -f h264 - | python smoke.py publish --url http://localhost:4443 --broadcast b.hang
    python smoke.py subscribe --url http://localhost:4443 --broadcast b.hang --timeout 20
"""

import argparse
import asyncio
import sys

import moq

READ_CHUNK = 64 * 1024


async def publish(url: str, broadcast: str) -> None:
    async with moq.Client(url, tls=moq.ClientTls(insecure=True)) as client:
        # Hold the route while publishing: dropping it retracts the broadcast.
        route = client.route(broadcast, hidden=True)
        # TrackStreamProducer feeds a raw Annex-B pipe to the streaming importer,
        # which infers frame boundaries and fills in the catalog.
        media = moq.media.TrackStreamProducer.video(
            route.broadcast, moq.media.VideoInit(format=moq.media.VideoFormat.h264(), data=b"")
        )
        # Announce once the tracks exist, so a subscriber never sees an empty catalog.
        route.announce()
        print(f"publishing {broadcast!r} (Annex-B H.264 from stdin) to {url}")

        loop = asyncio.get_running_loop()
        stdin = sys.stdin.buffer
        # read1 returns as soon as any bytes are available (read() would block
        # for a full chunk and batch up ffmpeg's real-time output). getattr both
        # keeps pyright happy (BinaryIO doesn't declare read1) and falls back if
        # the stream lacks it.
        read = getattr(stdin, "read1", stdin.read)
        while True:
            # Blocking read off the event loop so the client keeps flushing.
            chunk = await loop.run_in_executor(None, read, READ_CHUNK)
            if not chunk:
                break
            media.write(chunk)
        media.finish()


async def _catalog_with_video(consumer: moq.BroadcastConsumer) -> moq.media.Catalog:
    # The catalog is a live track. A lazy publisher (e.g. the browser, which only
    # encodes on demand) may announce video in a *later* update, not the first
    # snapshot, so wait for a catalog that actually has a video track.
    # These live consumers are async context managers. Cancel them explicitly
    # before the parent client shuts down; otherwise an in-flight FFI task can
    # race teardown after this helper returns from the async iterator.
    async with await moq.media.CatalogConsumer.subscribe(consumer) as catalogs:
        async for catalog in catalogs:
            if catalog.video:
                return catalog
    raise RuntimeError("catalog stream ended without a video track")


async def subscribe(url: str, broadcast: str, timeout: float) -> None:
    async with moq.Client(url, tls=moq.ClientTls(insecure=True)) as client:
        # follow resolves to a live consumer once the broadcast is announced; its
        # first answer is never None. Cancel it before the client shuts down.
        async with client.follow(broadcast) as following:
            consumer = await asyncio.wait_for(following.available(), timeout)
        assert consumer is not None
        catalog = await asyncio.wait_for(_catalog_with_video(consumer), timeout)

        id, video = next(iter(catalog.video.items()))

        total = 0
        async with await moq.media.TrackConsumer.subscribe(consumer, id, video) as media:

            async def drain() -> None:
                nonlocal total
                async for frame in media:
                    # Gaps, the end marker, and unknown records carry no media payload.
                    if not isinstance(frame, moq.media.MediaFrame):
                        continue
                    total += len(frame.payload)
                    if total > 0:
                        return

            await asyncio.wait_for(drain(), timeout)

    if total <= 0:
        raise RuntimeError("no frame data received")
    print(f"received {total} bytes from {broadcast!r}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("role", choices=["publish", "subscribe"])
    parser.add_argument("--url", required=True)
    parser.add_argument("--broadcast", required=True)
    parser.add_argument("--timeout", type=float, default=20.0)
    args = parser.parse_args()

    try:
        if args.role == "publish":
            asyncio.run(publish(args.url, args.broadcast))
        else:
            asyncio.run(subscribe(args.url, args.broadcast, args.timeout))
    except KeyboardInterrupt:
        pass
    except (TimeoutError, asyncio.TimeoutError):
        print("error: timed out waiting for data", file=sys.stderr)
        sys.exit(1)
    except Exception as err:  # smoke client: any failure is a failure
        print(f"error: {err}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
