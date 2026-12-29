"""Publish or subscribe to a clock track. Python twin of `rs/moq-tokio/examples/clock.rs`.

Each minute is a new group; each second is a frame inside that group. The first
frame of every group is the "YYYY-MM-DD HH:MM:" prefix, followed by one "SS"
frame per second.

    python py/moq-rs/examples/clock.py publish   --url https://relay.example.com --broadcast clock
    python py/moq-rs/examples/clock.py subscribe --url https://relay.example.com --broadcast clock
"""

import argparse
import asyncio
import sys
from datetime import datetime, timezone

import moq


async def publish(url: str, broadcast_name: str, track_name: str, insecure: bool) -> None:
    async with moq.Client(url, tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()) if insecure else None) as client:
        route = client.route(broadcast_name, hidden=True)
        track = route.broadcast.publish_track(track_name, moq.TrackInfo(timescale=1_000_000))
        route.announce()
        print(f"publishing {broadcast_name!r} track={track_name!r} at {url}")

        while True:
            now = datetime.now(timezone.utc).replace(microsecond=0)
            timestamp = moq.Timestamp(int(now.timestamp()), 1)
            group = track.append_group(now.strftime("%Y-%m-%d %H:%M:").encode(), timestamp)

            current_minute = now.minute
            while now.minute == current_minute:
                timestamp = moq.Timestamp(int(now.timestamp()), 1)
                group.write_frame(now.strftime("%S").encode(), timestamp)
                await asyncio.sleep(1 - datetime.now(timezone.utc).microsecond / 1_000_000)
                now = datetime.now(timezone.utc).replace(microsecond=0)

            # `now` starts the next group, where this one ends, in the track's microseconds.
            group.finish_at(int(now.timestamp()) * 1_000_000)


async def subscribe(url: str, broadcast_name: str, track_name: str, insecure: bool) -> None:
    async with moq.Client(url, tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()) if insecure else None) as client:
        print(f"waiting for {broadcast_name!r} at {url}")
        broadcast = await client.follow(broadcast_name)
        assert broadcast is not None

        print(f"subscribed to {broadcast_name!r} track={track_name!r}")
        track = await broadcast.subscribe_track(track_name)

        async for group in track:
            prefix: bytes | None = None
            try:
                async for frame in group:
                    if prefix is None:
                        prefix = frame.payload
                        continue
                    print(f"{prefix.decode()}{frame.payload.decode()}")
            except moq.Error as err:  # pyright: ignore[reportGeneralTypeIssues]
                # A group can fail alone, such as when a newer one supersedes it before its
                # end arrives. Iterating `track` raises the track's own error.
                print(f"failed to read minute: {err}", file=sys.stderr)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("role", choices=["publish", "subscribe"], help="publish or subscribe")
    parser.add_argument("--url", required=True, help="relay URL (https://...)")
    parser.add_argument("--broadcast", default="clock", help="broadcast path (default: clock)")
    parser.add_argument("--track", default="seconds", help="track name (default: seconds)")
    parser.add_argument("--no-tls-verify", action="store_true", help="disable TLS verification (dev only)")
    args = parser.parse_args()

    runner = publish if args.role == "publish" else subscribe
    try:
        asyncio.run(runner(args.url, args.broadcast, args.track, insecure=args.no_tls_verify))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
