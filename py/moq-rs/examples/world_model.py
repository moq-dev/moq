"""Stream an interactive world model, steered by the browser player in moq-dev/demos (`world/`).

Replace `step` with your model. https://github.com/moq-dev/demos/blob/main/world/web/README.md documents the tracks.

    python py/moq-rs/examples/world_model.py --url http://localhost:4443
"""

import argparse
import asyncio
import re
import time
from collections import deque
from dataclasses import dataclass, field, replace
from datetime import timedelta

import moq

WIDTH, HEIGHT, FPS = 640, 352, 25
shade = [128.0, 128.0]


@dataclass
class Controls:
    """One viewer's held keys, and how far it dragged since the last frame."""

    keys: set[str] = field(default_factory=set)
    drag: tuple[int, int] = (0, 0)
    sequence: int = 0
    received: float = 0.0


def step(controls: list[Controls], dt: float) -> bytes:
    """Advance the world by `dt` seconds and return its RGBA pixels. A PyTorch model drops in here:

    return model(controls, dt).cpu().numpy().tobytes()  # a uint8 tensor shaped (HEIGHT, WIDTH, 4)
    """
    for c in controls:
        shade[0] += c.drag[0] + 200 * dt * (("KeyD" in c.keys) - ("KeyA" in c.keys))
        shade[1] += c.drag[1] + 200 * dt * (("KeyS" in c.keys) - ("KeyW" in c.keys))
    return bytes((int(shade[0]) % 256, int(shade[1]) % 256, 96, 255)) * (WIDTH * HEIGHT)


def mark(rgba: bytes, sequence: int) -> bytes:
    """Draw `sequence` into the corner, for a `single-viewer` player without `frame-timing`."""
    pixels = bytearray(rgba)
    for cell, white in enumerate([1, 0, *(sequence >> bit & 1 for bit in range(32))]):
        for y in range(cell // 17 * 6, cell // 17 * 6 + 6):
            start = (y * WIDTH + cell % 17 * 6) * 4
            pixels[start : start + 24] = (b"\xff\xff\xff\xff" if white else b"\x00\x00\x00\xff") * 6
    return bytes(pixels)


async def read(client: moq.Client, path: str, viewer: str, viewers: dict[str, Controls], slots: asyncio.Semaphore):
    """Keep one viewer's controls current until it leaves, which releases its keys."""
    try:
        async with slots, client.follow(path) as following:
            while True:
                if (broadcast := await following.available()) is None:
                    continue
                controls, last = Controls(), None
                async with moq.json.SnapshotConsumer(broadcast, "control") as consumer:
                    while (update := await consumer.latest()) is not None:
                        x, y = (max(-(2**31), min(2**31, int(offset))) for offset in update.value["pointer"])
                        # The first snapshot is the baseline, so attaching mid-drag never jumps the camera.
                        dx, dy = (x - last[0], y - last[1]) if last else (0, 0)
                        controls.drag, last = (controls.drag[0] + dx, controls.drag[1] + dy), (x, y)
                        controls.keys = set(update.value["keys"])
                        controls.sequence = int(update.value["sequence"]) & 0xFFFFFFFF
                        controls.received = time.monotonic()
                        viewers[viewer] = controls
                viewers.pop(viewer, None)
    except (moq.Error, LookupError, TypeError, ValueError, OverflowError) as err:  # pyright: ignore[reportGeneralTypeIssues]
        print(f"viewer {viewer} ended: {err}")
    finally:
        viewers.pop(viewer, None)


async def follow(client: moq.Client, prefix: str, viewers: dict[str, Controls]) -> None:
    """Read the viewers publishing at `{prefix}/{viewer}`, 16 at a time."""
    # A deeper path belongs to another world, though a backslash escapes a slash within a segment.
    child = re.compile(re.escape(f"{prefix}/") + r"((?:[^\\/]|\\.)+)")
    slots, tasks = asyncio.Semaphore(16), dict[str, asyncio.Task[None]]()
    async with asyncio.TaskGroup() as group:
        async for event in client.announced(prefix):
            path: str = event.announce.prefix  # pyright: ignore[reportAttributeAccessIssue]
            if isinstance(event, moq.AnnounceEventAbsent) and path in tasks:
                tasks.pop(path).cancel()
            elif isinstance(event, moq.AnnounceEventPresent) and (match := child.fullmatch(path)):
                tasks[path] = group.create_task(read(client, path, match[1], viewers, slots))


async def render(catalog: moq.media.CatalogProducer, video, timing, viewers: dict[str, Controls]) -> None:
    recent, applied = deque(maxlen=8), dict[str, int]()
    previous = time.monotonic()
    while True:
        if not video.demand().wanted():
            demand = video.demand()
            while not await demand.wanted_changed():
                pass  # Nobody is watching, so leave the GPU idle.
            await video.cut()
            previous = time.monotonic()
        await asyncio.sleep(previous + 1 / FPS - time.monotonic())

        started, timestamp = time.monotonic(), catalog.now()
        inputs = {viewer: replace(controls) for viewer, controls in viewers.items()}
        for controls in viewers.values():
            controls.drag = (0, 0)
        # In a thread, so controls keep arriving while the model runs.
        rgba = await asyncio.to_thread(step, list(inputs.values()), started - previous)
        previous, generated = started, time.monotonic()
        if timing is None and len(inputs) == 1:
            rgba = mark(rgba, next(iter(inputs.values())).sequence)
        await video.write(moq.video.Frame(timestamp=timestamp, data=rgba))

        # Tell each viewer which frame first shows its newest input.
        encode_ms = (time.monotonic() - generated) * 1000
        fresh = [(viewer, c) for viewer, c in inputs.items() if applied.get(viewer) != c.sequence]
        applied = {viewer: c.sequence for viewer, c in inputs.items()}
        for viewer, c in fresh:
            entry = {"viewer": viewer, "sequence": c.sequence, "encodeMs": encode_ms}
            entry["timestampUs"] = timestamp.to_timedelta() // timedelta(microseconds=1)
            entry |= {"waitMs": (started - c.received) * 1000, "sceneMs": (generated - started) * 1000}
            recent.append(entry)
        if timing and fresh:
            info = {"width": WIDTH, "height": HEIGHT, "targetFps": FPS, "generatedFps": None}
            timing.update({"frames": list(recent), "video": info}, timestamp)


async def run(args: argparse.Namespace) -> None:
    async with moq.Client(
        args.url, tls=moq.ClientTls(trust=moq.ClientTrust.INSECURE()) if args.no_tls_verify else None
    ) as client:
        route = client.route(args.broadcast, hidden=True)
        catalog = moq.media.CatalogProducer(route.broadcast)
        rate = moq.video.FrameRate(numerator=FPS, denominator=1)
        layout = moq.video.EncoderInput(format=moq.video.PixelFormat.rgba(), width=WIDTH, height=HEIGHT, framerate=rate)
        # Prefers a hardware encoder, such as NVENC, VAAPI, or VideoToolbox.
        video = await moq.video.Producer.open(catalog, layout, moq.video.EncoderOutput(codec=moq.video.Codec.h264()))
        timing = None
        if not args.single_viewer:
            track = route.broadcast.publish_track("frame-timing", moq.TrackInfo(timescale=1_000_000))
            timing = moq.json.SnapshotProducer(route.broadcast, track, deltas=False)
        route.announce()

        viewers: dict[str, Controls] = {}
        async with asyncio.TaskGroup() as group:
            group.create_task(follow(client, args.viewer_prefix, viewers))
            group.create_task(render(catalog, video, timing, viewers))
            # Reconnects ride out a drop, so end only once the connection gives up.
            assert client.session is not None
            await client.session.closed()
            raise ConnectionError("the relay connection closed")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", required=True, help="relay URL (https://...)")
    parser.add_argument("--broadcast", default="world.hang", help="path of the world")
    parser.add_argument("--viewer-prefix", default="viewer/world", help="prefix the viewers publish beneath")
    parser.add_argument("--single-viewer", action="store_true", help="mark the picture instead of frame-timing")
    parser.add_argument("--no-tls-verify", action="store_true", help="disable TLS verification (dev only)")
    try:
        asyncio.run(run(parser.parse_args()))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
