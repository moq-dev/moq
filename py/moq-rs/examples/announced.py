"""List routes announced on a relay under a given prefix.

python py/moq-rs/examples/announced.py --url https://relay.example.com
python py/moq-rs/examples/announced.py --url https://relay.example.com --prefix live
"""

import argparse
import asyncio

import moq


async def run(url: str, prefix: str, insecure: bool) -> None:
    async with moq.Client(url, tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()) if insecure else None) as client:
        print(f"watching route announcements under {prefix!r} at {url}")
        async for event in client.announced(prefix):
            if isinstance(event, moq.AnnounceEventPresent):
                print(f"  + {event.announce.prefix}")
            elif isinstance(event, moq.AnnounceEventAbsent):
                print(f"  - {event.announce.prefix}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True, help="relay URL (https://...)")
    parser.add_argument("--prefix", default="", help="only show broadcasts under this prefix")
    parser.add_argument("--no-tls-verify", action="store_true", help="disable TLS verification (dev only)")
    args = parser.parse_args()

    try:
        asyncio.run(run(args.url, args.prefix, insecure=args.no_tls_verify))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
