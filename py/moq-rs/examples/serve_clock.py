"""Serve a clock broadcast from a local MoQ server.

Generates a self-signed certificate for `localhost`, binds the server,
and publishes a "clock" broadcast where each minute is a group and each
second is a frame, in the same format as `examples/clock.py`.

Run a subscriber against it with TLS verification disabled, e.g.:

    python py/moq-rs/examples/serve_clock.py --bind 127.0.0.1:4443
    python py/moq-rs/examples/clock.py subscribe \\
        --url https://127.0.0.1:4443 --broadcast clock --no-tls-verify
"""

import argparse
import asyncio
from datetime import datetime, timezone

import moq


async def run(bind: str, broadcast_name: str, track_name: str, host: str) -> None:
    # Every session is served from this origin; without one, each gets its own empty origin.
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        bind,
        tls=moq.ServerTls.GENERATE([host]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        route = origin.route(broadcast_name, hidden=True)
        track = route.broadcast.publish_track(track_name, moq.TrackInfo(timescale=1_000_000))
        route.announce()
        print(f"serving {broadcast_name!r} track={track_name!r} on https://{server.local_addr}")
        for fp in server.cert_fingerprints():
            print(f"  cert fingerprint sha256: {fp}")

        serve_task = asyncio.create_task(server.serve())
        try:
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
        finally:
            serve_task.cancel()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bind", default="127.0.0.1:4443", help="address to bind (default: 127.0.0.1:4443)")
    parser.add_argument("--broadcast", default="clock", help="broadcast path (default: clock)")
    parser.add_argument("--track", default="seconds", help="track name (default: seconds)")
    parser.add_argument("--host", default="localhost", help="hostname for the self-signed cert (default: localhost)")
    args = parser.parse_args()

    try:
        asyncio.run(run(args.bind, args.broadcast, args.track, args.host))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
