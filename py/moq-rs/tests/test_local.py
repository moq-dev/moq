"""Local pub/sub tests: no network required."""

import asyncio
import gc
import json
import struct
from dataclasses import replace
from datetime import timedelta
from typing import Any, cast

import moq
import moq_ffi
import pytest

# Every group from the first, rather than only what the live edge still reaches.
FROM_GROUP_0 = [moq.Range(start=moq.Timestamp.unscaled(0))]


async def until_wanted(demand: moq.TrackDemand, wanted: bool = True) -> None:
    """Wait until some subscriber wants the track, or none does."""
    while await demand.wanted_changed() != wanted:
        pass


async def polled() -> None:
    """Return once every task started before this call has polled its native call
    and taken any result that call had ready.

    Native calls poll inline, so each task's first step makes its first poll. The
    loop then hands back results in order, so a native call that is ready at
    once, started after the others, finishes after theirs.
    """
    await asyncio.sleep(0)
    track = moq.BroadcastProducer().publish_track("polled")
    consumer = track.consume_ordered()
    track.write_frame(b"ready", moq.Timestamp.unscaled(0))
    assert await consumer.read_frame() is not None


async def routes(announced: moq.AnnounceConsumer):
    """Yield each route that makes its path present, skipping absences."""
    async for event in announced:
        if isinstance(event, moq.AnnounceEventPresent):
            yield event.announce


async def next_route(announced: moq.AnnounceConsumer) -> moq.AnnounceEvent:
    """The next announce event."""
    return await asyncio.wait_for(anext(announced), timeout=5.0)


def opus_head() -> bytes:
    """Build a valid OpusHead init buffer (RFC 7845)."""
    return (
        b"OpusHead"
        + bytes([1, 2])  # version, channels
        + struct.pack("<H", 0)  # pre-skip
        + struct.pack("<I", 48000)  # sample rate
        + struct.pack("<H", 0)  # output gain
        + bytes([0])  # channel mapping
    )


def h264_init() -> bytes:
    """H.264 Annex B init with SPS + PPS (1280x720, High profile)."""
    sps = bytes(
        [
            0x00,
            0x00,
            0x00,
            0x01,  # start code
            0x67,
            0x64,
            0x00,
            0x1F,
            0xAC,
            0x24,
            0x84,
            0x01,
            0x40,
            0x16,
            0xEC,
            0x04,
            0x40,
            0x00,
            0x00,
            0x03,
            0x00,
            0x40,
            0x00,
            0x00,
            0x0C,
            0x23,
            0xC6,
            0x0C,
            0x92,
        ]
    )
    pps = bytes(
        [
            0x00,
            0x00,
            0x00,
            0x01,  # start code
            0x68,
            0xEE,
            0x32,
            0xC8,
            0xB0,
        ]
    )
    return sps + pps


async def test_broadcast_close_ends_fill_iteration():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("events")
    requests = track.requests()
    broadcast.close()
    assert [fill async for fill in requests] == []


async def test_fetch_of_a_dropped_group_is_not_found():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("events")
    dynamic = track.requests()
    consumer = broadcast.consume()

    async def reject():
        fill = await dynamic.requested_fill()
        assert fill is not None
        fill.drop_groups(5, 6)

    task = asyncio.create_task(reject())
    with pytest.raises(moq.Error.NotFound):
        await consumer.fetch_group("events", 5)
    await task


async def test_datagram_tracks_are_keyed_by_timestamp_with_independent_priority():
    broadcast = moq.BroadcastProducer()
    stream = broadcast.publish_track("events")
    track = broadcast.create_datagrams("events")
    consumer = track.consume()
    consumer.set_priority(7)
    assert track.priority() == 7
    assert not stream.demand().wanted()
    track.write(b"seven", timestamp=moq.Timestamp.unscaled(7))
    datagram = await asyncio.wait_for(consumer.recv(), 5)
    assert datagram is not None
    assert (datagram.timestamp, datagram.payload) == (moq.Timestamp.unscaled(7), b"seven")
    track.write(b"next", timestamp=moq.Timestamp.unscaled(8))
    # Datagrams are keyed apart from groups, so they never move `largest`.
    assert stream.largest() is None
    consumer.cancel()
    assert await track.priority_changed(7) is None


async def test_broadcast_consumer_closed_resolves_on_close():
    broadcast = moq.BroadcastProducer()
    closed = asyncio.create_task(broadcast.consume().closed())
    await polled()
    assert not closed.done()
    broadcast.close()
    await asyncio.wait_for(closed, 5)


def test_protocol_error_helper_covers_known_app_and_unknown():
    cases = [
        (moq.ErrorScope.SESSION, 0x2, moq.ProtocolKind.UNAUTHORIZED, True),
        (moq.ErrorScope.SESSION, 0x18, moq.ProtocolKind.EXPIRED, True),
        (moq.ErrorScope.STREAM, 0x3B, moq.ProtocolKind.UNAUTHORIZED, True),
        (moq.ErrorScope.SESSION, 0x7, moq.ProtocolKind.TOO_MANY_REQUESTS, False),
        (moq.ErrorScope.SESSION, 64 + 404, moq.ProtocolKind.APP, False),
        (moq.ErrorScope.SESSION, 0x1F, moq.ProtocolKind.UNKNOWN, False),
        (moq.ErrorScope.STREAM, 64 + 7, moq.ProtocolKind.APP, False),
    ]
    for scope, code, kind, auth in cases:
        details = moq.ProtocolError(scope=scope, code=code, kind=kind, message="x")
        err = moq.Error.Protocol(details)
        protocol = moq.protocol_error(err)
        assert protocol is not None
        assert protocol.scope == scope
        assert protocol.code == code
        assert protocol.kind == kind
        assert moq.is_auth(err) is auth
    assert moq.is_auth(moq.Error.Expired())
    assert moq.protocol_error(RuntimeError("nope")) is None


def test_retry_helper_classifies_errors():
    assert moq.retry(moq.Error.Dropped()) == moq.Retry.SAME
    assert moq.retry(moq.Error.Busy()) == moq.Retry.SAME
    assert moq.retry(moq.Error.NotFound()) == moq.Retry.NEVER
    assert moq.retry(moq.Error.Connect(reason="timed out")) == moq.Retry.SAME
    local = [moq.Error.Refused(reason="404"), moq.Error.Invalid(reason="rewound"), moq.Error.Duplicate()]
    for err in local:
        assert moq.retry(err) == moq.Retry.NEVER
        assert not moq.is_auth(err) and not moq.is_shutdown(err)
    details = moq.ProtocolError(scope=moq.ErrorScope.STREAM, code=0x3A, kind=moq.ProtocolKind.SKIP, message="x")
    assert moq.retry(moq.Error.Protocol(details)) in set(moq.Retry)
    assert moq.retry(RuntimeError("nope")) is None


def test_error_str_is_rust_display():
    assert str(moq.Error.Closed()) == "closed"
    error = moq.Error.Transport(reason="reset")
    assert str(error) == "transport: reset"
    details = moq.ProtocolError(scope=moq.ErrorScope.STREAM, code=468, kind=moq.ProtocolKind.APP, message="gone")
    assert str(moq.Error.Protocol(details)) == "gone"


def test_local_publish_mistakes_have_their_own_errors():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("data", moq.TrackInfo(timescale=1_000))
    with pytest.raises(moq.Error.Duplicate):
        broadcast.publish_track("data")

    track.append_group(b"first", moq.Timestamp(5, 1_000)).finish_at(6)
    # Two clock reads in one tick: the reason names a start the track still takes.
    with pytest.raises(moq.Error.Invalid, match="at or after 6ms"):
        track.append_group(b"second", moq.Timestamp(5, 1_000))
    track.append_group(b"second", moq.Timestamp(6, 1_000)).finish_at(7)
    broadcast.close()


def test_publish_media_lifecycle():
    broadcast = moq.BroadcastProducer()
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )
    media.write_frame(b"opus frame", moq.Timestamp(1000, 1_000_000))
    media.finish()
    broadcast.close()


async def test_finished_media_leaves_with_catalog_history():
    broadcast = moq.BroadcastProducer()
    init = moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())

    def audio(name: str) -> moq.media.TrackProducer:
        return moq.media.TrackProducer.audio(broadcast, init, target=moq.media.Named(name))

    first = audio("first")
    demand = first.demand()
    first.write_frame(b"\x08\x00\x00", moq.Timestamp(0, 1000))
    first.finish()
    with pytest.raises(moq.Error.Duplicate):
        audio("first")

    later = audio("later")
    later.write_frame(b"\x08\x00\x00", moq.Timestamp(31_000, 1000))
    later.finish()
    with pytest.raises(moq.Error.Closed):
        await demand.wanted_changed()
    audio("first").close()
    broadcast.close()


H264_KEYFRAME = (
    b"\x00\x00\x00\x01\x67\x64\x00\x1f\xac\x24\x84\x01\x40\x16\xec\x04\x40\x00\x00\x03\x00\x40"
    b"\x00\x00\x0c\x23\xc6\x0c\x92\x00\x00\x00\x01\x68\xee\x32\xc8\xb0\x00\x00\x00\x01\x65\x88\x84\x21"
)


def video_track(broadcast: moq.BroadcastProducer, name: str) -> moq.media.TrackProducer:
    init = moq.media.VideoInit(format=moq.media.VideoFormat.h264(), data=b"")
    return moq.media.TrackProducer.video(broadcast, init, target=moq.media.Named(name))


async def video_window(broadcast: moq.BroadcastProducer, name: str) -> tuple[int | None, int | None] | None:
    """The window `name` is listed with, or None once it left the catalog."""
    catalog = await asyncio.wait_for(moq.media.catalog(broadcast.consume()), timeout=5.0)
    config = catalog.video.get(name)
    return None if config is None else (config.start, config.end)


async def test_media_video_finishes_at_its_end():
    """Encoded video states no duration, so only an explicit end hands it to catalog history."""
    broadcast = moq.BroadcastProducer()

    def ms(value: int) -> moq.Timestamp:
        return moq.Timestamp(value, 1000)

    known = video_track(broadcast, "known")
    demand = known.demand()
    known.write_frame(H264_KEYFRAME, ms(0))
    known.finish(ms(40))
    assert await video_window(broadcast, "known") == (0, 40)
    with pytest.raises(moq.Error.Closed):
        known.finish(ms(40))
    with pytest.raises(moq.Error.Closed):
        known.write_frame(H264_KEYFRAME, ms(40))

    # A cut past the last frame names the end too, so the finish may omit it.
    cut = video_track(broadcast, "cut")
    cut.write_frame(H264_KEYFRAME, ms(0))
    cut.cut(ms(40))
    cut.finish()
    assert await video_window(broadcast, "cut") == (0, 40)

    unknown = video_track(broadcast, "unknown")
    parked = unknown.demand()
    unknown.write_frame(H264_KEYFRAME, ms(0))
    unknown.finish()
    window = await video_window(broadcast, "unknown")
    assert window is not None and window[1] is None

    # Refused ends: no later than the last frame, or without a scale.
    refused = video_track(broadcast, "refused")
    refused.write_frame(H264_KEYFRAME, ms(40))
    with pytest.raises(moq.Error.Invalid):
        refused.finish(moq.Timestamp.unscaled(80))
    with pytest.raises(moq.Error.Invalid):
        refused.finish(ms(40))
    assert await video_window(broadcast, "refused") is None

    # Live media past the age cutoff evicts only the tracks with an end.
    later = video_track(broadcast, "later")
    later.write_frame(H264_KEYFRAME, ms(31_000))
    later.finish(ms(31_040))
    with pytest.raises(moq.Error.Closed):
        await demand.wanted_changed()
    video_track(broadcast, "known").close()
    with pytest.raises(moq.Error.Duplicate):
        video_track(broadcast, "unknown")
    broadcast.close()
    with pytest.raises(moq.Error.Closed):
        await parked.wanted_changed()


async def test_raw_video_finishes_at_its_end():
    """A raw encoder's track takes an end too, and leaves at once with one if nobody watched."""
    broadcast = moq.BroadcastProducer()
    catalog = moq.media.CatalogProducer(broadcast)
    camera = moq.video.EncoderInput(
        format=moq.video.PixelFormat.rgba(),
        width=320,
        height=240,
        framerate=moq.video.FrameRate(numerator=25, denominator=1),
    )
    h264 = moq.video.EncoderOutput(
        codec=moq.video.Codec.h264(),
        backend=cast(moq.video.Backend, moq.video.Backend.SOFTWARE()),
    )

    def picture(ms: int) -> moq.video.Frame:
        return moq.video.Frame(timestamp=moq.Timestamp(ms, 1000), data=bytes([0x80]) * (320 * 240 * 4))

    unwatched = await moq.video.Producer.open(catalog, camera, h264, track="camera")
    await unwatched.write(picture(0))
    assert await video_window(broadcast, "camera") == (None, None)
    await unwatched.finish(moq.Timestamp(40, 1000))
    assert await video_window(broadcast, "camera") is None

    # The name is free at once.
    watched = await moq.video.Producer.open(catalog, camera, h264, track="camera")
    viewer = await broadcast.consume().subscribe_track_ordered("camera")
    await watched.write(picture(0))
    await watched.write(picture(40))
    await watched.finish(moq.Timestamp(80, 1000))
    assert await video_window(broadcast, "camera") == (0, 80)
    assert await asyncio.wait_for(viewer.read_frame(), timeout=5.0) is not None

    refused = await moq.video.Producer.open(catalog, camera, h264, track="refused")
    viewer = await broadcast.consume().subscribe_track_ordered("refused")
    await refused.write(picture(40))
    with pytest.raises(moq.Error.Invalid):
        await refused.finish(moq.Timestamp(40, 1000))
    assert await video_window(broadcast, "refused") is None
    viewer.cancel()
    broadcast.close()


def test_publish_media_cut():
    """Audio closes its own groups at 100 ms; `cut` still closes one early."""
    broadcast = moq.BroadcastProducer()
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )

    for i in range(3):
        media.write_frame(b"opus frame", moq.Timestamp(i * 20_000, 1_000_000))
        media.cut()

    media.write_frame(b"opus frame", moq.Timestamp(60_000, 1_000_000))
    media.cut()
    media.discontinuity()
    media.write_frame(b"resumed opus frame", moq.Timestamp(100_000, 1_000_000))

    media.finish()
    broadcast.close()


def test_video_properties_use_defaulted_fields():
    broadcast = moq.BroadcastProducer()
    properties = moq.media.VideoProperties(rotation=315.0)
    assert properties.display is None
    assert properties.flip is None
    moq.media.CatalogProducer(broadcast).set_video_properties(properties)
    broadcast.close()


def test_audio_rejects_bad_init_bytes():
    # A bad format is no longer expressible: it is an enum. What can still go wrong here is
    # init bytes that aren't an OpusHead, which must fail at publish rather than on a frame.
    broadcast = moq.BroadcastProducer()
    with pytest.raises(Exception):
        moq.media.TrackProducer.audio(broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=b""))


async def test_local_publish_consume_audio():
    origin = moq.OriginProducer()
    route = origin.route("live")
    broadcast = route.broadcast
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        assert announcement.prefix == "live"

        broadcast_consumer = await consumer.request(announcement.prefix)
        catalog = await moq.media.catalog(broadcast_consumer)

        assert len(catalog.audio) == 1
        assert len(catalog.video) == 0

        track_name = list(catalog.audio.keys())[0]
        audio = catalog.audio[track_name]
        assert audio.codec == "opus"
        assert audio.sample_rate == 48000
        assert audio.channel_count == 2

        media_consumer = await moq.media.TrackConsumer.subscribe(broadcast_consumer, track_name, audio)

        payload = b"opus audio payload data"
        media.write_frame(payload, moq.Timestamp(1_000_000, 1_000_000))

        async for frame in media_consumer:
            assert isinstance(frame, moq.media.MediaFrame)
            assert frame.payload == payload
            assert frame.timestamp == moq.Timestamp(1_000_000, 1_000_000)
            break

        break


async def test_video_publish_consume():
    origin = moq.OriginProducer()
    route = origin.route("video-test")
    broadcast = route.broadcast
    media = moq.media.TrackProducer.video(
        broadcast, moq.media.VideoInit(format=moq.media.VideoFormat.h264(), data=h264_init())
    )

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        catalog = await moq.media.catalog(broadcast_consumer)

        assert len(catalog.video) == 1
        assert len(catalog.audio) == 0

        track_name = list(catalog.video.keys())[0]
        video = catalog.video[track_name]
        assert video.codec.startswith("avc1.") or video.codec.startswith("avc3.")
        assert video.coded is not None
        assert video.coded.width == 1280
        assert video.coded.height == 720

        media_consumer = await moq.media.TrackConsumer.subscribe(broadcast_consumer, track_name, video)

        keyframe = bytes([0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC])
        media.write_frame(keyframe, moq.Timestamp(0, 1_000_000))

        async for frame in media_consumer:
            assert isinstance(frame, moq.media.MediaFrame)
            assert frame.timestamp == moq.Timestamp(0, 1_000_000)
            assert len(frame.payload) > 0
            break

        break


async def test_video_publish_named_track():
    origin = moq.OriginProducer()
    route = origin.route("video-named-test")
    broadcast = route.broadcast
    media = moq.media.TrackProducer.video(
        broadcast,
        moq.media.VideoInit(format=moq.media.VideoFormat.h264(), data=h264_init()),
        target=moq.media.Named("hd"),
    )
    assert media.demand().name == "hd"

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        catalog = await moq.media.catalog(broadcast_consumer)
        assert list(catalog.video.keys()) == ["hd"]
        break


async def test_multiple_frames_ordering():
    origin = moq.OriginProducer()
    route = origin.route("ordering-test")
    broadcast = route.broadcast
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        catalog = await moq.media.catalog(broadcast_consumer)
        track_name = list(catalog.audio.keys())[0]
        audio = catalog.audio[track_name]
        media_consumer = await moq.media.TrackConsumer.subscribe(broadcast_consumer, track_name, audio)

        timestamps = [0, 20_000, 40_000, 60_000, 80_000]
        for i, ts in enumerate(timestamps):
            media.write_frame(f"frame-{i}".encode(), moq.Timestamp(ts, 1_000_000))

        for i, expected_ts in enumerate(timestamps):
            async for frame in media_consumer:
                assert isinstance(frame, moq.media.MediaFrame)
                assert frame.timestamp == moq.Timestamp(expected_ts, 1_000_000)
                assert frame.payload == f"frame-{i}".encode()
                break

        break


async def test_catalog_sections_republish_only_application_extensions():
    broadcast = moq.BroadcastProducer()
    audio = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )
    timed = moq.TrackInfo(timescale=1_000)
    status = moq.json.SnapshotProducer(broadcast, broadcast.publish_track("status", timed))
    events = moq.json.StreamProducer(broadcast, broadcast.publish_track("events", timed))
    moq.media.CatalogProducer(broadcast).set_section("app", {"id": 42})

    catalog = await moq.media.catalog(broadcast.consume())
    assert len(catalog.audio) == 1
    assert catalog.standard_sections.keys() == {"sync", "json"}
    assert "clock" in json.loads(catalog.standard_sections["sync"])
    tracks = json.loads(catalog.standard_sections["json"])["tracks"]
    assert tracks["status"]["mode"] == "snapshot"
    assert tracks["events"]["mode"] == "stream"
    assert catalog.sections == {"app": '{"id":42}'}

    copy = moq.BroadcastProducer()
    producer = moq.media.CatalogProducer(copy)
    for name, value in catalog.sections.items():
        producer.set_section(name, json.loads(value))
    assert (await moq.media.catalog(copy.consume())).sections == catalog.sections
    copy.close()
    events.close()
    status.close()
    audio.close()
    broadcast.close()


async def test_catalog_update_on_new_track():
    origin = moq.OriginProducer()
    route = origin.route("catalog-update")
    broadcast = route.broadcast
    _media1 = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        cat_consumer = await moq.media.CatalogConsumer.subscribe(broadcast_consumer)

        # First catalog: 1 audio track.
        catalog1 = await anext(cat_consumer)
        assert len(catalog1.audio) == 1

        # Add a second audio track, which triggers a catalog update.
        _media2 = moq.media.TrackProducer.audio(
            broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
        )

        catalog2 = await anext(cat_consumer)
        assert len(catalog2.audio) == 2

        break


async def test_holding_catalog_reader_reads_every_update_within_its_delay():
    """Updates published before the reader joins reach a holding reader in order, each with its
    timestamp; an arrival reader takes only the newest."""
    broadcast = moq.BroadcastProducer()
    catalog = moq.media.CatalogProducer(broadcast)
    for value in [1, 2]:
        catalog.set_section("app", value)
    consumer = broadcast.consume()

    for delay, expected in [(timedelta(0), ["2"]), (timedelta(minutes=1), ["1", "2"])]:
        async with await moq.media.CatalogConsumer.subscribe(consumer, delay=delay) as reader:
            read: list[str] = []
            last = 0
            while not read or read[-1] != "2":
                update = await asyncio.wait_for(anext(reader), timeout=10)
                assert update.timestamp.scale is not None
                assert update.timestamp.value > last, f"{delay} delay"
                last = update.timestamp.value
                # The broadcast's first catalog, published before any section, is not one of ours.
                if "app" in update.sections:
                    read.append(update.sections["app"])
        assert read == expected, f"{delay} delay"


def test_close_twice_is_a_noop():
    broadcast = moq.BroadcastProducer()
    _media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )
    broadcast.close()
    broadcast.close()

    with pytest.raises(Exception):
        moq.media.TrackProducer.audio(
            broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
        )


async def test_announced_broadcast():
    origin = moq.OriginProducer()
    _route = origin.route("test/broadcast")

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        assert announcement.prefix == "test/broadcast"
        broadcast_consumer = await consumer.request(announcement.prefix)
        _catalog = await moq.media.CatalogConsumer.subscribe(broadcast_consumer)
        break


async def test_following_restarts_on_a_new_identity():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    announced = consumer.announced()
    following = consumer.follow("identity")

    # The route mints its own identity and keeps it across re-pricing.
    first = origin.route("identity")
    present = await next_route(announced)
    assert isinstance(present, moq.AnnounceEventPresent)
    fresh = present.announce.route.identity
    assert fresh == first.identity
    assert not fresh.is_minted()
    assert await asyncio.wait_for(following.available(), timeout=5.0) is not None

    # Another route is another stream: followers restart onto it, while the path stays
    # present, so neither the re-price nor the restart is listed, and the absence retracts
    # the identity the listing holds.
    first.set_cost(1)
    cam = moq.Identity.parse("cam")
    second = origin.route("identity", identity=moq.StableIdentity(id=cam, epoch=1))
    assert second.identity == cam
    assert await asyncio.wait_for(following.available(), timeout=5.0) is not None
    first.withdraw()
    second.withdraw()
    absent = await next_route(announced)
    assert isinstance(absent, moq.AnnounceEventAbsent)
    assert absent.announce.route.identity == first.identity
    following.cancel()
    first.broadcast.close()
    second.broadcast.close()


async def test_following_reports_the_path_offline_until_it_returns():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    route = origin.route("live")
    async with consumer.follow("live") as following:
        assert await asyncio.wait_for(following.available(), timeout=5.0) is not None
        route.withdraw()
        assert await asyncio.wait_for(following.available(), timeout=5.0) is None
        route.announce()
        assert await asyncio.wait_for(following.available(), timeout=5.0) is not None
    route.broadcast.close()


async def test_finish_serves_until_closed():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    announced = consumer.announced()
    route = origin.route("finish")
    broadcast = route.broadcast
    assert isinstance(await next_route(announced), moq.AnnounceEventPresent)

    track = broadcast.publish_track("status")
    track.write_frame(b"tail", moq.Timestamp.unscaled(0))
    track.finish()
    moq.media.CatalogProducer(broadcast).finish()

    # A late subscriber still drains the finished track while the broadcast is up.
    late = await consumer.request("finish")
    reader = await late.subscribe_track_ordered("status")
    frame = await asyncio.wait_for(reader.read_frame(), timeout=5)
    assert frame is not None and frame.payload == b"tail"

    broadcast.close()
    assert isinstance(await next_route(announced), moq.AnnounceEventAbsent)


async def requested(dynamic: moq.BroadcastRequests, consumer: moq.BroadcastConsumer, name: str):
    """Subscribe to `name` and return the request the subscribe makes, with the pending subscribe."""
    subscribe = asyncio.ensure_future(consumer.subscribe_track_ordered(name))
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == name
    return request, subscribe


async def test_release_ends_an_on_demand_track():
    """Released once unwanted, a track ends; a reader of one a request served is served by the next request."""
    broadcast = moq.BroadcastProducer()
    dynamic = broadcast.requests()
    consumer = broadcast.consume()

    idle = broadcast.publish_track("idle")
    demand = idle.demand()
    await asyncio.wait_for(until_wanted(demand, False), timeout=5.0)
    del idle
    with pytest.raises(moq.Error.Closed):
        await asyncio.wait_for(demand.wanted_changed(), timeout=5.0)

    # Published upfront, a track is never asked for again: its reader fails.
    upfront = broadcast.publish_track("upfront")
    reader = await consumer.subscribe_track_ordered("upfront")
    del upfront
    with pytest.raises(moq.Error.Dropped):
        await asyncio.wait_for(reader.read_frame(), timeout=5.0)

    request, subscribe = await requested(dynamic, consumer, "status")
    track = request.accept()
    late = await asyncio.wait_for(subscribe, timeout=5.0)
    del track
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == "status"
    track = request.accept()
    track.write_frame(b"served again", moq.Timestamp.unscaled(0))
    frame = await asyncio.wait_for(late.read_frame(), timeout=5.0)
    assert frame is not None and frame.payload == b"served again"
    late.cancel()
    broadcast.close()


async def test_native_encoders_serve_a_renewal():
    """A native encoder serves a track asked for again after its producer was released while read."""
    broadcast = moq.BroadcastProducer()
    dynamic = broadcast.requests()
    consumer = broadcast.consume()
    catalog = moq.media.CatalogProducer(broadcast)

    mic = moq.audio.EncoderInput(format=moq.audio.SampleFormat.f32(), sample_rate=48_000, channels=1)
    opus = moq.audio.EncoderOutput(codec=moq.audio.Codec.opus())
    request, subscribe = await requested(dynamic, consumer, "mic")
    audio = moq.audio.Producer.requested(catalog, request, mic, opus)
    late = await asyncio.wait_for(subscribe, timeout=5.0)
    del audio
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == "mic"
    audio = moq.audio.Producer.requested(catalog, request, mic, opus)
    for i in range(3):
        audio.write(moq.audio.Frame(timestamp=moq.Timestamp(20 * i, 1_000), data=bytes(960 * 4)))
    assert await asyncio.wait_for(late.read_frame(), timeout=5.0) is not None
    late.cancel()

    camera = moq.video.EncoderInput(
        format=moq.video.PixelFormat.rgba(),
        width=320,
        height=240,
        framerate=moq.video.FrameRate(numerator=30, denominator=1),
    )
    h264 = moq.video.EncoderOutput(
        codec=moq.video.Codec.h264(),
        backend=cast(moq.video.Backend, moq.video.Backend.SOFTWARE()),
    )
    request, subscribe = await requested(dynamic, consumer, "camera")
    video = await moq.video.Producer.requested(catalog, request, camera, h264)
    late = await asyncio.wait_for(subscribe, timeout=5.0)
    del video
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == "camera"
    video = await moq.video.Producer.requested(catalog, request, camera, h264)
    await video.write(moq.video.Frame(timestamp=moq.Timestamp(0, 1_000_000), data=bytes([0x80]) * (320 * 240 * 4)))
    await video.finish()
    assert await asyncio.wait_for(late.read_frame(), timeout=5.0) is not None
    late.cancel()
    broadcast.close()


def test_publish_lifecycle():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status")
    track.write_frame(b'{"cmd": "ready"}', moq.Timestamp.unscaled(0))
    track.finish()
    broadcast.close()


async def test_publish_track_info_and_subscription():
    """Raw track published with explicit TrackInfo, consumed with a Subscription."""
    broadcast = moq.BroadcastProducer()
    info = moq.TrackInfo(priority=5, max_age=timedelta(seconds=2))
    track = broadcast.publish_track("status", info)

    consumer = track.consume_ordered(moq.Subscription(ranges=[moq.Range(priority=3)]))
    track.write_frame(b"ready", moq.Timestamp.unscaled(0))

    frame = await asyncio.wait_for(consumer.read_frame(), timeout=5.0)
    assert frame is not None
    assert frame.payload == b"ready"
    track.finish()


async def test_subscribe_meta_reads_headers():
    """A metadata subscription iterates groups and their headers, an empty frame as size 0."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("video", moq.TrackInfo(timescale=1_000_000))
    meta = await broadcast.consume().subscribe_meta("video")
    assert meta.info().timescale == 1_000_000

    group = track.append_group(b"key", moq.Timestamp(0, 1_000_000))
    group.write_frame(b"", moq.Timestamp(1, 1_000_000))
    group.finish()
    track.finish()

    async with meta:
        groups = [(group.start, [header async for header in group]) async for group in meta]
    assert groups == [
        (
            0,
            [
                moq.FrameHeader(size=3, timestamp=moq.Timestamp(0, 1_000_000)),
                moq.FrameHeader(size=0, timestamp=moq.Timestamp(1, 1_000_000)),
            ],
        )
    ]


def test_track_info_keeps_native_default_priority():
    """A partially configured TrackInfo keeps moq-ffi's default priority of 0."""
    native = moq_ffi.MoqTrackInfo(max_age=None).priority
    assert moq.TrackInfo()._ffi().priority == native
    assert moq.TrackInfo(max_age=timedelta(seconds=2))._ffi().priority == native
    assert moq.TrackInfo(timescale=90_000)._ffi().priority == native


def test_track_info_max_age():
    """An omitted max age is zero, ``None`` sets no limit, and a received info republishes unchanged."""
    broadcast = moq.BroadcastProducer()
    cases = [
        (None, timedelta(0)),
        (moq.TrackInfo(), timedelta(0)),
        (moq.TrackInfo(max_age=timedelta(seconds=2)), timedelta(seconds=2)),
        (moq.TrackInfo(max_age=None), None),
    ]
    for i, (info, max_age) in enumerate(cases):
        got = broadcast.publish_track(f"t{i}", info).consume_ordered().info()
        assert got.max_age == max_age
        again = broadcast.publish_track(f"again{i}", got).consume_ordered().info()
        assert again.max_age == max_age
    broadcast.close()


def test_track_info_reads_refresh_back():
    """A received refresh republishes unchanged, and a bare one asks for nothing."""
    broadcast = moq.BroadcastProducer()
    refresh = moq.TrackRefresh(ratio=2, interval=timedelta(milliseconds=500))
    got = broadcast.publish_track("refresh", moq.TrackInfo(refresh=refresh)).consume_ordered().info()
    assert got.refresh == refresh
    assert broadcast.publish_track("plain").consume_ordered().info().refresh == moq.TrackRefresh()
    broadcast.close()


async def test_demand_refresh_waits_for_a_group_request():
    """The first subscriber of a track with no group asks for one, and the next group answers it."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status", moq.TrackInfo(refresh=moq.TrackRefresh(ratio=0)))
    demand = track.demand()
    pending = asyncio.ensure_future(demand.refresh())
    await polled()
    assert not pending.done(), "nobody asks"

    consumer = track.consume_ordered()
    await asyncio.wait_for(pending, timeout=5.0)
    track.write_frame(b"key", moq.Timestamp.unscaled(0))
    pending = asyncio.ensure_future(demand.refresh())
    await polled()
    assert not pending.done(), "the group answered it"
    # Cancelling the watcher ends the parked wait and every later one.
    demand.cancel()
    with pytest.raises(moq.Error.Cancelled):
        await asyncio.wait_for(pending, timeout=5.0)
    with pytest.raises(moq.Error.Cancelled):
        await demand.refresh()
    del consumer
    track.finish()


async def test_subscriber_refresh_returns_once_sent():
    """A subscriber's refresh returns once the publisher reads it, and cancelling it withdraws it."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status", moq.TrackInfo(refresh=moq.TrackRefresh(ratio=0)))
    demand = track.demand()
    consumer = track.consume_ordered()
    group = track.append_group(b"key", moq.Timestamp.unscaled(0))
    group.write_frame(b"delta", moq.Timestamp.unscaled(0))

    withdrawn = asyncio.ensure_future(consumer.refresh())
    await polled()
    assert not withdrawn.done(), "nothing read it yet"
    withdrawn.cancel()
    await polled()
    asked = asyncio.ensure_future(demand.refresh())
    await polled()
    assert not asked.done(), "the cancelled call withdrew its request"

    sent = asyncio.ensure_future(consumer.refresh())
    await asyncio.wait_for(asked, timeout=5.0)
    await asyncio.wait_for(sent, timeout=5.0)
    consumer.cancel()
    track.finish()


def test_track_info_reads_compression_back():
    """A received compression compares equal to the selector and names itself."""
    broadcast = moq.BroadcastProducer()
    info = moq.TrackInfo(compression=moq.Compression.deflate())
    got = broadcast.publish_track("deflate", info).consume_ordered().info()
    assert got.compression == moq.Compression.deflate()
    assert got.compression is not None and got.compression.name() == "deflate"
    assert broadcast.publish_track("plain").consume_ordered().info().compression is None
    broadcast.close()


def test_default_subscription_skips_superseded_groups_at_once():
    """A bare record carries moq-net's delay too: no min and a zero max; an explicit None leaves max unset."""
    assert moq.Subscription.default() == moq.Subscription()
    delay = moq.Subscription()._ffi().delay
    assert (delay.min, delay.max) == (None, timedelta(0))
    delay = moq.Subscription(delay=moq.Delay(min=timedelta(0), max=None))._ffi().delay
    assert (delay.min, delay.max) == (timedelta(0), None)


def test_backoff_keeps_its_positional_timeout():
    """The fourth positional argument remains ``timeout`` and max uses a bound enum."""
    backoff = moq.Backoff(None, None, None, timedelta(seconds=3))._ffi()
    assert (backoff.timeout, backoff.max) == (timedelta(seconds=3), moq.Bound.DEFAULT())
    assert moq.Backoff(max=moq.Bound.UNLIMITED())._ffi().max == moq.Bound.UNLIMITED()


async def test_string_sequences_refuse_a_bare_string():
    """A bare str would split into characters, so the config refuses it up front."""
    with pytest.raises(TypeError, match="roots"):
        moq.Client("https://localhost:4443", tls=moq.ClientTls(trust=moq.ClientTrust.ROOTS("ca.pem")))
    with pytest.raises(TypeError, match="versions"):
        await moq.Server.listen(tls=moq.ServerTls.GENERATE(["localhost"]), versions="moq-lite-03")


async def test_fetch_group_and_serve_dynamic_miss():
    """Fetch a cached group, then serve an uncached start through TrackRequests."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("events", moq.TrackInfo(timescale=1_000_000))
    consumer = broadcast.consume()

    cached = track.append_group(b"cached", moq.Timestamp(0, 1_000_000))
    cached.finish()

    fetched = await consumer.fetch_group("events", 0, moq.FetchGroupOptions(priority=3))
    assert fetched.start == 0
    assert [frame.payload async for frame in fetched] == [b"cached"]

    dynamic = track.requests()
    pending = asyncio.create_task(consumer.fetch_group("events", 7, moq.FetchGroupOptions(priority=11)))
    fill = await asyncio.wait_for(dynamic.requested_fill(), timeout=5.0)
    assert fill is not None
    assert (fill.start, fill.floor, fill.end) == (moq.Position(group=7, frame=0), 7, 8)
    assert fill.priority == 11
    assert fill.wanted() == 7
    assert fill.is_wanted(7)
    assert not fill.is_wanted(8)

    produced = fill.accept(7)
    produced.write_frame(b"archive", moq.Timestamp(7, 1_000_000))
    produced.finish()

    fetched = await asyncio.wait_for(pending, timeout=5.0)
    assert [frame.payload async for frame in fetched] == [b"archive"]

    fill.cancel()
    with pytest.raises(moq.Error.Cancelled):
        fill.priority
    assert fill.wanted() is None


async def test_json_snapshot_roundtrip():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status", moq.TrackInfo(timescale=1_000_000, compression=moq.Compression.deflate()))
    producer = moq.json.SnapshotProducer(broadcast, track)
    consumer = moq.json.SnapshotConsumer(broadcast.consume(), "status")

    for viewers in range(1, 5):
        producer.update({"viewers": viewers}, moq.Timestamp(viewers, 1_000))

    # Iteration yields every state in order; latest() skips the buffered third.
    value = await asyncio.wait_for(anext(consumer), timeout=5.0)
    assert value == moq.json.Timed({"viewers": 1}, moq.Timestamp(1_000, 1_000_000))
    value = await asyncio.wait_for(anext(consumer), timeout=5.0)
    assert value == moq.json.Timed({"viewers": 2}, moq.Timestamp(2_000, 1_000_000))
    value = await asyncio.wait_for(consumer.latest(), timeout=5.0)
    assert value == moq.json.Timed({"viewers": 4}, moq.Timestamp(4_000, 1_000_000))

    producer.finish()
    assert await asyncio.wait_for(consumer.latest(), timeout=5.0) is None


async def test_json_stream_roundtrip():
    broadcast = moq.BroadcastProducer()
    producer = moq.json.StreamProducer(broadcast, broadcast.publish_track("events", moq.TrackInfo(timescale=1_000)))
    consumer = moq.json.StreamConsumer(broadcast.consume(), "events")

    for n in range(3):
        producer.append({"n": n}, moq.Timestamp(n, 1_000))
        record = await asyncio.wait_for(anext(consumer), timeout=5.0)
        assert record == moq.json.Timed({"n": n}, moq.Timestamp(n, 1_000))

    producer.finish()


async def test_json_release_ends_an_on_demand_track():
    """A released JSON stream ends like a raw track: a reader of one a request served is served by the next request."""
    broadcast = moq.BroadcastProducer()
    dynamic = broadcast.requests()
    late = moq.json.StreamConsumer(broadcast.consume(), "events")
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    producer = moq.json.StreamProducer(broadcast, request.accept(moq.TrackInfo(timescale=1_000)))
    del producer
    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == "events"
    producer = moq.json.StreamProducer(broadcast, request.accept(moq.TrackInfo(timescale=1_000)))
    producer.append("served again", moq.Timestamp(0, 1_000))
    record = await asyncio.wait_for(anext(late), timeout=5.0)
    assert record == moq.json.Timed("served again", moq.Timestamp(0, 1_000))
    late.cancel()
    broadcast.close()


async def test_json_window_roundtrip():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("log", moq.TrackInfo(timescale=1_000_000, compression=moq.Compression.deflate()))
    producer = moq.json.WindowProducer(track)
    consumer = moq.json.WindowConsumer(broadcast.consume(), "log")
    demand = producer.demand()
    await asyncio.wait_for(until_wanted(demand), timeout=5.0)

    for n in range(3):
        producer.push({"n": n}, moq.Timestamp(n, 1_000))
    producer.pop(2, moq.Timestamp(3, 1_000))

    for n in range(3):
        event = await asyncio.wait_for(anext(consumer), timeout=5.0)
        assert event == moq.json.Timed(moq.json.WindowEventPush(n, {"n": n}), moq.Timestamp(n * 1_000, 1_000_000))
    event = await asyncio.wait_for(anext(consumer), timeout=5.0)
    assert event == moq.json.Timed(moq.json.WindowEventPop(range(0, 2)), moq.Timestamp(3_000, 1_000_000))

    producer.finish()
    with pytest.raises(moq.Error.Closed):
        producer.push({"n": 3}, moq.Timestamp(4, 1_000))
    assert [event async for event in consumer] == []


async def test_json_window_cut_restates_the_window():
    broadcast = moq.BroadcastProducer()
    producer = moq.json.WindowProducer(broadcast.publish_track("log", moq.TrackInfo(timescale=1_000)))
    raw = await broadcast.consume().subscribe_track_ordered("log")
    consumer = moq.json.WindowConsumer(broadcast.consume(), "log")

    for n in range(3):
        producer.push({"n": n}, moq.Timestamp(n, 1_000))
    producer.pop(1, moq.Timestamp(3, 1_000))
    events = [(await asyncio.wait_for(anext(consumer), timeout=5.0)).value for _ in range(4)]
    assert events == [
        moq.json.WindowEventPush(0, {"n": 0}),
        moq.json.WindowEventPush(1, {"n": 1}),
        moq.json.WindowEventPush(2, {"n": 2}),
        moq.json.WindowEventPop(range(0, 1)),
    ]

    producer.cut()
    producer.push({"n": 3}, moq.Timestamp(4, 1_000))
    while True:
        group = await asyncio.wait_for(raw.next_group(), timeout=5.0)
        assert group is not None
        if group.start > 0:
            break
    header = await asyncio.wait_for(group.read_frame(), timeout=5.0)
    assert header is not None
    assert json.loads(header.payload) == {"offset": 1, "records": [{"n": 1}, {"n": 2}, {"n": 3}]}

    # The restated records were already delivered, so the reader sees only the new one.
    event = await asyncio.wait_for(anext(consumer), timeout=5.0)
    assert event.value == moq.json.WindowEventPush(3, {"n": 3})
    producer.finish()


async def test_json_window_skips_records_outside_the_checkpoint():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("log", moq.TrackInfo(refresh=moq.TrackRefresh(ratio=1), timescale=1_000))
    producer = moq.json.WindowProducer(track, checkpoint_records=2)
    for n in range(5):
        producer.push({"n": n}, moq.Timestamp(n, 1_000))

    # The join crosses the refresh ratio, so the producer restates the bounded checkpoint.
    joiner = await broadcast.consume().subscribe_track_ordered("log")
    while True:
        group = await asyncio.wait_for(joiner.next_group(), timeout=5.0)
        assert group is not None
        if group.start > 0:
            break

    consumer = moq.json.WindowConsumer(broadcast.consume(), "log")
    events = [(await asyncio.wait_for(anext(consumer), timeout=5.0)).value for _ in range(3)]
    assert events == [
        moq.json.WindowEventSkip(range(0, 3)),
        moq.json.WindowEventPush(3, {"n": 3}),
        moq.json.WindowEventPush(4, {"n": 4}),
    ]

    producer.finish()
    with pytest.raises(moq.Error.JsonTrack):
        moq.json.WindowProducer(broadcast.publish_track("bad", moq.TrackInfo(timescale=1_000)), checkpoint_records=0)


async def test_json_consumers_ask_for_their_subscription():
    """Each consumer reads the history its subscription asks for, and refuses a delay it cannot carry."""
    broadcast = moq.BroadcastProducer()
    consumer = broadcast.consume()
    info = moq.TrackInfo(timescale=1_000, max_age=None)
    window = moq.json.WindowProducer(broadcast.publish_track("log", info))
    snapshot = moq.json.SnapshotProducer(broadcast, broadcast.publish_track("status", info), deltas=False)
    stream = moq.json.StreamProducer(broadcast, broadcast.publish_track("events", info))
    for n in range(3):
        window.push(n, moq.Timestamp(n, 1_000))
        window.cut()
        snapshot.update(n, moq.Timestamp(n, 1_000))
        stream.append(n, moq.Timestamp(n, 1_000))

    history = moq.Subscription(ranges=[moq.Range(start=moq.Timestamp.unscaled(0), order=moq.Order.ASCENDING)])
    windows = moq.json.WindowConsumer(consumer, "log", history)
    snapshots = moq.json.SnapshotConsumer(consumer, "status", history)
    streams = moq.json.StreamConsumer(consumer, "events", history)
    for n in range(3):
        event = await asyncio.wait_for(anext(windows), timeout=5.0)
        assert event == moq.json.Timed(moq.json.WindowEventPush(n, n), moq.Timestamp(n, 1_000))
        for reader in (snapshots, streams):
            assert await asyncio.wait_for(anext(reader), timeout=5.0) == moq.json.Timed(n, moq.Timestamp(n, 1_000))

    held = moq.Subscription(delay=moq.Delay(min=timedelta(0)))
    for kind, name in (
        (moq.json.WindowConsumer, "log"),
        (moq.json.SnapshotConsumer, "status"),
        (moq.json.StreamConsumer, "events"),
    ):
        with pytest.raises(moq.Error.Unsupported):
            kind(consumer, name, held)


async def test_json_producers_report_demand():
    broadcast = moq.BroadcastProducer()
    timed = moq.TrackInfo(timescale=1_000, compression=moq.Compression.deflate())
    snapshot = moq.json.SnapshotProducer(broadcast, broadcast.publish_track("status", timed))
    stream = moq.json.StreamProducer(broadcast, broadcast.publish_track("events", timed))
    snapshot_demand = snapshot.demand()
    stream_demand = stream.demand()
    assert snapshot_demand.name == "status"
    assert not snapshot_demand.wanted()

    consumer = broadcast.consume()
    snapshot_consumer = moq.json.SnapshotConsumer(consumer, "status")
    stream_consumer = moq.json.StreamConsumer(consumer, "events")
    await asyncio.wait_for(until_wanted(snapshot_demand), timeout=5.0)
    await asyncio.wait_for(until_wanted(stream_demand), timeout=5.0)
    assert snapshot_demand.wanted()

    snapshot_consumer.cancel()
    stream_consumer.cancel()
    await asyncio.wait_for(until_wanted(snapshot_demand, False), timeout=5.0)
    await asyncio.wait_for(until_wanted(stream_demand, False), timeout=5.0)

    snapshot.finish()
    with pytest.raises(moq.Error.Closed):
        await asyncio.wait_for(until_wanted(snapshot_demand), timeout=5.0)


async def test_dynamic_track_request():
    broadcast = moq.BroadcastProducer()
    dynamic = broadcast.requests()
    consumer = broadcast.consume()

    # The subscribe stays pending until the request is accepted below; run it concurrently.
    subscribe = asyncio.create_task(consumer.subscribe_track_ordered("events"))

    request = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert request is not None
    assert request.name == "events"
    demand = request.demand()
    assert demand.wanted()

    # Accept the request as a raw track (which unblocks the subscribe), then write.
    track = request.accept()
    payload = b"hello dynamic track"
    track.write_frame(payload, moq.Timestamp.unscaled(0))

    track_consumer = await asyncio.wait_for(subscribe, timeout=5.0)
    frame = await asyncio.wait_for(track_consumer.read_frame(), timeout=5.0)
    assert frame is not None
    assert frame.payload == payload

    track_consumer.cancel()
    await asyncio.wait_for(until_wanted(demand, False), timeout=5.0)
    track.finish()
    broadcast.close()
    del track
    with pytest.raises(moq.Error.Closed):
        await asyncio.wait_for(until_wanted(demand), timeout=5.0)


async def test_media_subscribe_refuses_a_non_rendition():
    """Passing the old container argument fails loud instead of reading it as audio."""
    consumer = moq.BroadcastProducer().consume()
    with pytest.raises(TypeError, match="Video or Audio"):
        await moq.media.TrackConsumer.subscribe(consumer, "video", cast(Any, _LEGACY))


async def test_dynamic_track_request_can_publish_media():
    broadcast = moq.BroadcastProducer()
    dynamic = broadcast.requests()
    consumer = broadcast.consume()
    catalog_consumer = await moq.media.CatalogConsumer.subscribe(consumer)

    # TrackProducer.audio with Requested accepts the request (at the media timescale), which is what
    # unblocks TrackConsumer.subscribe, so run the subscribe concurrently until then.
    subscribe = asyncio.create_task(
        moq.media.TrackConsumer.subscribe(
            consumer,
            "requested-audio",
            moq.media.Audio(
                codec="opus",
                description=None,
                sample_rate=48_000,
                channel_count=2,
                bitrate=None,
                container=_LEGACY,
            ),
        )
    )

    track = await asyncio.wait_for(dynamic.requested_track(), timeout=5.0)
    assert track is not None
    assert track.name == "requested-audio"

    media = moq.media.TrackProducer.audio(
        broadcast,
        moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head()),
        target=moq.media.Requested(track),
    )
    assert media.demand().name == "requested-audio"
    with pytest.raises(Exception):
        _ = track.name

    media_consumer = await asyncio.wait_for(subscribe, timeout=5.0)

    catalog = await asyncio.wait_for(anext(catalog_consumer), timeout=5.0)
    audio = catalog.audio["requested-audio"]
    assert audio.codec == "opus"
    assert audio.sample_rate == 48000
    assert audio.channel_count == 2

    payload = b"dynamic opus frame"
    media.write_frame(payload, moq.Timestamp(20_000, 1_000_000))

    async for frame in media_consumer:
        assert isinstance(frame, moq.media.MediaFrame)
        assert frame.payload == payload
        assert frame.timestamp == moq.Timestamp(20_000, 1_000_000)
        break

    media.finish()


async def test_dynamic_broadcast_request():
    origin = moq.OriginProducer(cache_capacity_bytes=4096)
    dynamic = origin.claim("")
    consumer = origin.consume()

    requesting = asyncio.create_task(consumer.request("dynamic/broadcast"))

    request = await asyncio.wait_for(dynamic.requested(), timeout=5.0)
    assert request is not None
    assert request.path == "dynamic/broadcast"

    # A hidden job route answers once it announces, under its own identity.
    served = request.route(hidden=True)
    assert served.identity != dynamic.identity
    track = served.broadcast.publish_track("status", moq.TrackInfo(timescale=1_000_000))
    served.announce()
    with pytest.raises(Exception):
        _ = request.path

    broadcast = await asyncio.wait_for(requesting, timeout=5.0)
    track_consumer = await broadcast.subscribe_track_ordered("status")
    payload = b"served dynamically"
    track.write_frame(payload, moq.Timestamp(20_000, 1_000_000))

    frame = await asyncio.wait_for(track_consumer.read_frame(), timeout=5.0)
    assert frame is not None
    assert frame.payload == payload
    assert frame.timestamp == moq.Timestamp(20_000, 1_000_000)
    track.finish()
    served.broadcast.close()


async def test_dynamic_serves_held_content_without_an_exact_route():
    origin = moq.OriginProducer()
    dynamic = origin.claim("live")
    held = moq.BroadcastProducer()
    track = held.publish_track("status", moq.TrackInfo(timescale=1_000_000))
    source = held.consume()
    requesting = asyncio.create_task(origin.consume().request("live/cam"))
    request = await dynamic.requested()
    assert request is not None
    request.serve(source)
    with pytest.raises(Exception):
        request.serve(source)
    broadcast = await requesting
    reader = await broadcast.subscribe_track_ordered("status")
    track.write_frame(b"held", moq.Timestamp(1, 1_000_000))
    frame = await reader.read_frame()
    assert frame is not None and frame.payload == b"held"
    track.finish()
    held.close()
    dynamic.cancel()


async def test_dynamic_broadcast_request_can_reject():
    origin = moq.OriginProducer()
    dynamic = origin.claim("")
    consumer = origin.consume()

    requesting = asyncio.create_task(consumer.request("missing"))
    request = await asyncio.wait_for(dynamic.requested(), timeout=5.0)
    assert request is not None
    assert request.path == "missing"

    request.reject(404)
    with pytest.raises(Exception):
        _ = request.path

    with pytest.raises(Exception):
        await asyncio.wait_for(requesting, timeout=5.0)


def test_raw_append_group_starts_at_its_timestamp():
    """append_group starts the group at its timestamp, in the track's timescale."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("seq", moq.TrackInfo(timescale=1_000_000))

    group = track.append_group(b"", moq.Timestamp(2, 1_000))
    assert group.start == 2_000
    group.finish()


def test_raw_group_write_multiple_frames():
    """A single group accepts multiple write_frame calls before finish."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("chunks", moq.TrackInfo(timescale=1_000_000))

    group = track.append_group(b"frame-0", moq.Timestamp(0, 1_000_000))
    for i in range(1, 10):
        group.write_frame(f"frame-{i}".encode(), moq.Timestamp(i, 1_000_000))
    group.finish()


def test_raw_group_empty_payload():
    """Empty frames are a valid payload."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("empty")

    group = track.append_group(b"", moq.Timestamp.unscaled(0))
    group.finish()


def test_raw_group_write_after_finish_fails():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("t")
    group = track.append_group(b"", moq.Timestamp.unscaled(0))
    group.finish()

    with pytest.raises(Exception):
        group.write_frame(b"too late", moq.Timestamp.unscaled(group.start))


def test_raw_group_abort_after_finish():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("t")
    group = track.append_group(b"", moq.Timestamp.unscaled(0))
    group.finish()
    group.abort()


def test_raw_group_skip_is_final():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("t")
    requests = track.requests()
    group = track.append_group(b"", moq.Timestamp.unscaled(0))
    group.skip()
    with pytest.raises(Exception):
        requests.create_group(b"", moq.Timestamp.unscaled(0))


def test_raw_track_close_after_finish():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("t")
    track.finish()
    track.close()
    track.close()
    with pytest.raises(moq.Error.Closed):
        track.write_frame(b"late", moq.Timestamp.unscaled(0))


def test_raw_track_write_after_finish_fails():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("t")
    track.finish()

    with pytest.raises(Exception):
        track.write_frame(b"late", moq.Timestamp.unscaled(0))


def test_raw_sparse_groups_and_known_end():
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("sparse")

    group = track.append_group(b"", moq.Timestamp.unscaled(2))
    assert group.start == 2
    group.finish()

    track.finish_at(5)
    track.append_group(b"", moq.Timestamp.unscaled(4)).finish()
    with pytest.raises(Exception):
        track.append_group(b"", moq.Timestamp.unscaled(5))
    track.finish()


def test_raw_parallel_groups():
    """Appending a new group before finishing the previous is allowed;
    both groups carry distinct starts and can be written independently."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("parallel", moq.TrackInfo(timescale=1_000_000))

    g0 = track.append_group(b"a0", moq.Timestamp(0, 1_000_000))
    g1 = track.append_group(b"b0", moq.Timestamp(1, 1_000_000))
    assert g0.start == 0
    assert g1.start == 1

    # A frame lands at or past its group's start and before the next group's.
    g0.write_frame(b"a1", moq.Timestamp(0, 1_000_000))
    g0.finish()
    g1.finish()


def test_public_api_exports():
    """The ergonomic surface is reachable from the top-level package, so users
    never have to import the private `moq._uniffi` module."""
    assert issubclass(moq.Error, Exception)
    # Flat-error variants are accessible as attributes for selective catching.
    assert hasattr(moq.Error, "AlreadyResponded")
    assert hasattr(moq.Error, "Cancelled")
    assert hasattr(moq.Error, "Busy")
    assert callable(moq.log_level)
    assert isinstance(moq.connect("https://example.com"), moq.Client)
    client = moq.connect(
        "https://example.com",
        tls=moq.ClientTls(trust=moq.ClientTrust.ROOTS(["root.pem"])),
    )
    assert client._config.tls.trust == moq.ClientTrust.ROOTS(["root.pem"], system=False)


def test_client_tokens_reach_the_config():
    """Tokens reach the config every session starts from."""
    client = moq.connect("https://example.com", tokens=["first", "second"])
    assert client._config.tokens == ["first", "second"]


async def test_container_consumer_default_latency_and_context_manager():
    """TrackConsumer.subscribe defaults the
    latency; the returned consumer is also an async context manager."""
    origin = moq.OriginProducer()
    route = origin.route("live")
    broadcast = route.broadcast
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        catalog = await moq.media.catalog(broadcast_consumer)
        track_name, audio = next(iter(catalog.audio.items()))

        # No container argument, no explicit latency.
        payload = b"opus audio payload data"
        media.write_frame(payload, moq.Timestamp(1_000_000, 1_000_000))

        async with await moq.media.TrackConsumer.subscribe(broadcast_consumer, track_name, audio) as media_consumer:
            async for frame in media_consumer:
                assert isinstance(frame, moq.media.MediaFrame)
                assert frame.payload == payload
                break

        break


async def test_raw_publish_consume():
    origin = moq.OriginProducer()
    route = origin.route("robot/arm")
    broadcast = route.broadcast
    raw = broadcast.publish_track("events")

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        assert announcement.prefix == "robot/arm"

        broadcast_consumer = await consumer.request(announcement.prefix)
        raw_consumer = await broadcast_consumer.subscribe_track_ordered("events")

        payload = b'{"cmd": "button_changed", "arm": "left", "button": "THUMB", "state": "PRESSED"}'
        raw.write_frame(payload, moq.Timestamp.unscaled(0))

        async for group in raw_consumer:
            async for frame in group:
                assert frame.payload == payload
                break
            break

        break


async def test_raw_multiple_frames():
    origin = moq.OriginProducer()
    route = origin.route("robot/io")
    broadcast = route.broadcast
    raw = broadcast.publish_track("commands", moq.TrackInfo(max_age=None))

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        subscription = moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0)
        raw_consumer = await broadcast_consumer.subscribe_track_ordered("commands", subscription)

        messages = [
            b'{"cmd": "led", "arm": "left", "led": "THUMB", "state": 1}',
            b'{"cmd": "tone", "arm": "right", "freq": 440}',
            b'{"cmd": "tone_stop", "arm": "right"}',
        ]
        for key, msg in enumerate(messages):
            raw.write_frame(msg, moq.Timestamp.unscaled(key))

        received = []
        async for group in raw_consumer:
            async for frame in group:
                received.append(frame.payload)
            if len(received) == len(messages):
                break

        assert received == messages
        break


async def test_raw_producer_consume_direct():
    """Consume a raw track directly from the producer, no origin/broadcast plumbing."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("direct", moq.TrackInfo(max_age=None))
    consumer = track.consume_ordered(moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0))

    track.write_frame(b"hello", moq.Timestamp.unscaled(0))
    track.write_frame(b"world", moq.Timestamp.unscaled(1))

    received = []
    async for group in consumer:
        async for frame in group:
            received.append(frame.payload)
        if len(received) == 2:
            break

    assert received == [b"hello", b"world"]


async def test_ascending_subscription_reads_a_cached_backlog_oldest_first():
    """An ascending subscription reaching back over a cached backlog reads it oldest first."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("backlog", moq.TrackInfo(max_age=None, timescale=1_000_000))
    for ms in range(3):
        group = track.append_group(b"x", moq.Timestamp(ms, 1_000))
        group.finish()

    consumer = track.consume_ordered(
        moq.Subscription(
            delay=moq.Delay(max=timedelta(seconds=10)),
            ranges=[moq.Range(start=moq.Timestamp.unscaled(0), order=moq.Order.ASCENDING)],
        )
    )
    starts = []
    for _ in range(3):
        group = await asyncio.wait_for(consumer.next_group(), timeout=5.0)
        assert group is not None
        starts.append(group.start)
    assert starts == [0, 1_000, 2_000]


async def test_range_time_starts_at_the_group_containing_it():
    """A range start is an unscaled time in the track's timescale and starts at the group containing it."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("timed", moq.TrackInfo(max_age=None, timescale=1_000))
    for second in range(3):
        # Each group starts at its frame's time, in the track's milliseconds.
        group = track.append_group(b"x", moq.Timestamp(second, 1))
        group.finish()

    start = moq.Timestamp.unscaled(1_500)
    consumer = track.consume_ordered(
        moq.Subscription(
            delay=moq.Delay(max=timedelta(seconds=10)),
            ranges=[moq.Range(start=start, order=moq.Order.ASCENDING)],
        )
    )
    group = await asyncio.wait_for(consumer.next_group(), timeout=5.0)
    assert group is not None
    assert group.start == 1_000


async def test_delay_min_places_a_range_with_no_start():
    """A stated zero min joins a range with no start at the latest group; an unstated one reaches back."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("joined", moq.TrackInfo(max_age=None, timescale=1_000))
    for second in range(3):
        group = track.append_group(b"x", moq.Timestamp(second, 1))
        group.finish()

    async def first(min: timedelta | None) -> int:
        consumer = track.consume_ordered(
            moq.Subscription(delay=moq.Delay(min=min, max=None), ranges=[moq.Range(order=moq.Order.ASCENDING)])
        )
        group = await asyncio.wait_for(consumer.next_group(), timeout=5.0)
        assert group is not None
        return group.start

    assert await first(timedelta(0)) == 2_000
    assert await first(None) == 0


async def test_raw_group_producer_consume_direct():
    """Consume a single group directly from the group producer."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("group-direct")
    group = track.append_group(b"a", moq.Timestamp.unscaled(0))
    group_consumer = group.consume()
    assert group_consumer.start == group.start

    group.write_frame(b"b", moq.Timestamp.unscaled(group.start))
    group.finish()

    received = [frame.payload async for frame in group_consumer]
    assert received == [b"a", b"b"]


async def test_broadcast_producer_consume_direct():
    """Consume a broadcast directly from the producer with catalog and raw track."""
    broadcast = moq.BroadcastProducer()
    raw = broadcast.publish_track("events")
    consumer = broadcast.consume()

    raw_consumer = await consumer.subscribe_track_ordered("events")
    raw.write_frame(b"event-0", moq.Timestamp.unscaled(0))

    async for group in raw_consumer:
        async for frame in group:
            assert frame.payload == b"event-0"
            break
        break


async def test_raw_group_start():
    """Consumer sees the same start the producer assigned."""
    origin = moq.OriginProducer()
    route = origin.route("track/seq")
    broadcast = route.broadcast
    raw = broadcast.publish_track("seq", moq.TrackInfo(max_age=None, timescale=1_000_000))

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        raw_consumer = await broadcast_consumer.subscribe_track_ordered(
            "seq", moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0)
        )

        sent_starts = []
        for i in range(3):
            group = raw.append_group(f"msg-{i}".encode(), moq.Timestamp(i, 1_000_000))
            sent_starts.append(group.start)
            group.finish()

        received_starts = []
        async for group in raw_consumer:
            received_starts.append(group.start)
            async for _ in group:
                pass
            if len(received_starts) == len(sent_starts):
                break

        assert received_starts == sent_starts
        break


async def test_default_iteration_is_start_order():
    """Iterating a track yields start order; groups_as_arrived yields arrival order.

    Group 5 is produced before group 3, so the two orderings genuinely diverge and
    this fails if the default iteration ever reverts to recv_group.
    """
    origin = moq.OriginProducer()
    route = origin.route("track/ordering")
    broadcast = route.broadcast
    raw = broadcast.publish_track("ordering", moq.TrackInfo(max_age=None))

    subscription = moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0)
    seq_consumer = raw.consume_ordered(subscription)
    arr_consumer = raw.consume(subscription)

    # Group 3 is created after 5, so it goes through a requests handle; cancelling it skips the
    # keys neither group took.
    async with raw.requests() as requests:
        for start in (5, 3):
            group = requests.create_group(f"group-{start}".encode(), moq.Timestamp.unscaled(start))
            group.finish()

    # Arrival order sees them as produced, newest start first.
    assert [g.start async for g in _take(arr_consumer.groups(), 2)] == [5, 3]

    # The default iteration sorts them back into ascending start order.
    assert [g.start async for g in _take(seq_consumer, 2)] == [3, 5]


async def _take(iterator, count: int):
    """Yield the first `count` items of an async iterator."""
    taken = 0
    async for item in iterator:
        yield item
        taken += 1
        if taken == count:
            return


def _legacy(timestamp_us: int, payload: bytes) -> bytes:
    """Encode a hang legacy frame: a 4-byte QUIC varint µs timestamp, then the payload."""
    assert timestamp_us < 1 << 30
    return (timestamp_us | 0x8000_0000).to_bytes(4, "big") + payload


_LEGACY = cast(moq.media.Container, moq.media.Container.LEGACY())


def _audio(container: moq.media.Container = _LEGACY) -> moq.media.Audio:
    return moq.media.Audio(
        codec="opus", description=None, sample_rate=48_000, channel_count=2, bitrate=None, container=container
    )


async def _recv_raw(track: moq.TrackConsumer) -> moq.GroupConsumer:
    group = await asyncio.wait_for(track.recv_group(), timeout=5.0)
    assert group is not None
    return group


async def _recv_media(track: moq.TrackConsumer) -> moq.media.GroupConsumer:
    return moq.media.GroupConsumer(await _recv_raw(track), "audio", _audio())


async def test_container_group_decodes_arrival_order():
    """Raw groups received in arrival order decode as their frames land: a
    stalled group is neither skipped nor blocks a newer one, and each timestamp
    is the container's media time, not the transport's."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("audio", moq.TrackInfo(timescale=1_000_000))
    consumer = await broadcast.consume().subscribe_track("audio")

    first = track.append_group(_legacy(1_000_000, b"a"), moq.Timestamp(1, 1_000))
    first_media = await _recv_media(consumer)
    frame = await asyncio.wait_for(anext(first_media), timeout=5.0)
    assert (frame.payload, frame.timestamp, frame.keyframe) == (b"a", moq.Timestamp(1_000_000, 1_000_000), True)

    # A newer group lands while the first is stalled mid-way.
    second = track.append_group(_legacy(1_040_000, b"c"), moq.Timestamp(2, 1_000))
    second_media = await _recv_media(consumer)
    assert second_media.start == 2_000
    frame = await asyncio.wait_for(anext(second_media), timeout=5.0)
    assert (frame.payload, frame.timestamp) == (b"c", moq.Timestamp(1_040_000, 1_000_000))

    # The stalled group resumes and is still delivered.
    first.write_frame(_legacy(1_020_000, b"b"), moq.Timestamp(1_500, 1_000_000))
    frame = await asyncio.wait_for(anext(first_media), timeout=5.0)
    assert (frame.payload, frame.timestamp, frame.keyframe) == (b"b", moq.Timestamp(1_020_000, 1_000_000), False)

    first.finish()
    second.finish()
    assert [frame async for frame in first_media] == []
    assert [frame async for frame in second_media] == []


async def test_container_group_takes_over_an_unread_group():
    """Decoding refuses a raw group that already read a frame, and closes the one it takes."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("audio", moq.TrackInfo(timescale=1_000_000))
    consumer = await broadcast.consume().subscribe_track("audio")

    _first = track.append_group(_legacy(1_000_000, b"a"), moq.Timestamp(1, 1_000))
    raw = await _recv_raw(consumer)
    assert await raw.read_frame() is not None
    with pytest.raises(moq.Error.AlreadyCommitted):
        moq.media.GroupConsumer(raw, "audio", _audio())

    _second = track.append_group(_legacy(1_020_000, b"b"), moq.Timestamp(2, 1_000))
    raw = await _recv_raw(consumer)
    media = moq.media.GroupConsumer(raw, "audio", _audio())
    with pytest.raises(moq.Error.Cancelled):
        await raw.read_frame()
    frame = await asyncio.wait_for(anext(media), timeout=5.0)
    assert frame.timestamp == moq.Timestamp(1_020_000, 1_000_000)


async def test_container_group_fails_loudly():
    """An unconfigurable container fails before taking the group; an undecodable frame fails the read."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("audio", moq.TrackInfo(timescale=1_000_000))
    consumer = await broadcast.consume().subscribe_track("audio")

    # A truncated varint timestamp: the 2-byte form with only its first byte.
    _group = track.append_group(b"\x40", moq.Timestamp(1, 1_000))
    raw = await _recv_raw(consumer)
    with pytest.raises(moq.Error.Codec):
        moq.media.GroupConsumer(raw, "audio", _audio(cast(moq.media.Container, moq.media.Container.CMAF(init=b""))))
    media = moq.media.GroupConsumer(raw, "audio", _audio())
    # UniFFI rebinds the error class, hiding its Exception base from pyright.
    with pytest.raises(moq.Error):  # type: ignore[attr-defined]
        await asyncio.wait_for(anext(media), timeout=5.0)


async def test_raw_multi_frame_group():
    """A single group can carry multiple frames, not just one per group."""
    origin = moq.OriginProducer()
    route = origin.route("stream/chunks")
    broadcast = route.broadcast
    raw = broadcast.publish_track("chunks")

    consumer = origin.consume()

    async for announcement in routes(consumer.announced()):
        broadcast_consumer = await consumer.request(announcement.prefix)
        raw_consumer = await broadcast_consumer.subscribe_track_ordered("chunks")

        chunks = [b"chunk-0", b"chunk-1", b"chunk-2"]
        group_producer = raw.append_group(chunks[0], moq.Timestamp.unscaled(0))
        for chunk in chunks[1:]:
            group_producer.write_frame(chunk, moq.Timestamp.unscaled(group_producer.start))
        group_producer.finish()

        async for group in raw_consumer:
            received = [frame.payload async for frame in group]
            assert received == chunks
            break

        break


async def test_read_frame_one_per_group():
    """read_frame() returns the first frame of each successive group."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status", moq.TrackInfo(max_age=None))
    consumer = track.consume_ordered(moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0))

    track.write_frame(b"ready", moq.Timestamp.unscaled(0))
    track.write_frame(b"running", moq.Timestamp.unscaled(1))
    track.write_frame(b"done", moq.Timestamp.unscaled(2))

    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"ready"
    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"running"
    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"done"


async def test_raw_read_frame_preserves_timestamp():
    """read_frame() returns raw payloads with their presentation timestamp."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("status", moq.TrackInfo(timescale=1_000_000))
    consumer = track.consume_ordered()

    track.write_frame(b"ready", moq.Timestamp(12_345, 1_000_000))
    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"ready"
    assert frame.timestamp == moq.Timestamp(12_345, 1_000_000)

    group = track.append_group(b"group", moq.Timestamp(23_456, 1_000_000))
    group_consumer = group.consume()
    group.finish()

    frame = await group_consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"group"
    assert frame.timestamp == moq.Timestamp(23_456, 1_000_000)


async def test_read_frame_skips_remaining_frames_in_group():
    """read_frame() only returns the first frame of a multi-frame group."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("mixed", moq.TrackInfo(max_age=None))
    consumer = track.consume_ordered(moq.Subscription(delay=moq.Delay(max=timedelta(seconds=1)), ranges=FROM_GROUP_0))

    group = track.append_group(b"first", moq.Timestamp.unscaled(0))
    group.write_frame(b"second-ignored", moq.Timestamp.unscaled(group.start))
    group.finish()

    track.write_frame(b"next-group-first", moq.Timestamp.unscaled(group.start + 1))

    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"first"
    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"next-group-first"


async def test_read_frame_returns_none_when_track_finished():
    """read_frame() returns None once the producer finishes with no more groups."""
    broadcast = moq.BroadcastProducer()
    track = broadcast.publish_track("done")
    consumer = track.consume_ordered()

    track.write_frame(b"only", moq.Timestamp.unscaled(0))
    track.finish()

    frame = await consumer.read_frame()
    assert frame is not None
    assert frame.payload == b"only"
    assert await consumer.read_frame() is None


async def test_audio_encoder_returns_namespaced_records():
    """The codec-only encoder's results are named under ``moq.audio``."""
    encoder = await moq.audio.Encoder.open(
        moq.audio.EncoderOutput(codec=moq.audio.Codec.opus(), sample_rate=48000, channels=1)
    )
    await encoder.encode([0.0] * encoder.frame_size)
    packet = encoder.receive()
    assert isinstance(packet, moq.audio.Packet)
    assert packet.data
    assert encoder.receive() is None
    await encoder.flush()
    assert encoder.receive() is None
    finish = await encoder.finish()
    assert isinstance(finish, moq.audio.EncoderFinish)
    with pytest.raises(moq.Error.Closed):
        await encoder.encode([0.0] * 480)


async def test_video_encoder_submits_and_receives():
    """The codec-only video encoder takes pictures and hands back access units one at a time."""
    encoder = await moq.video.Encoder.open(
        moq.video.EncoderInput(
            format=moq.video.PixelFormat.i420(),
            width=64,
            height=48,
            framerate=moq.video.FrameRate(numerator=30, denominator=1),
            color=moq.video.Color(
                matrix=moq.video.Matrix.BT709,
                range=moq.video.Range.FULL,
                primaries=moq.video.Primaries.BT709,
                transfer=moq.video.Transfer.BT709,
            ),
        ),
        moq.video.EncoderOutput(
            codec=moq.video.Codec.h264(),
            backend=cast(moq.video.Backend, moq.video.Backend.SOFTWARE()),
            preset=moq.video.Preset.QUALITY,
        ),
    )
    assert encoder.name() == "openh264"
    applied = encoder.applied()
    assert isinstance(applied, moq.video.Applied)
    assert applied.preset == moq.video.Preset.BALANCED
    assert applied.controls and applied.cut
    assert applied.frame_drops == moq.video.FrameDrops.ALLOWED
    packets: list[moq.video.Packet] = []
    picture = bytes([0x80]) * (64 * 48 * 3 // 2)
    for i in range(3):
        if i == 2:
            await encoder.cut()
        await encoder.encode(moq.video.Frame(timestamp=moq.Timestamp(i * 33_333, 1_000_000), data=picture))
        while (packet := encoder.receive()) is not None:
            packets.append(packet)
    await encoder.flush()
    while (packet := encoder.receive()) is not None:
        packets.append(packet)
    assert [packet.keyframe for packet in packets] == [True, False, True]
    assert all(packet.data for packet in packets)


async def test_audio_encoder_frame_init_and_bitrate():
    """A frame duration sets the frame size, the encoder reports its OpusHead, and the bitrate retunes live."""
    output = moq.audio.EncoderOutput(
        codec=moq.audio.Codec.opus(), sample_rate=48000, channels=1, frame_duration=timedelta(milliseconds=10)
    )
    encoder = await moq.audio.Encoder.open(output)
    assert encoder.frame_size == 480
    init = encoder.track_init()
    assert init.format == moq.media.AudioFormat.opus()
    assert init.data[:8] == b"OpusHead"
    await encoder.set_bitrate(32_000)
    await encoder.encode([0.0] * encoder.frame_size)
    packet = encoder.receive()
    assert packet is not None and packet.data

    with pytest.raises(moq.Error.Audio):
        await moq.audio.Encoder.open(replace(output, frame_duration=timedelta(milliseconds=15)))


def test_video_namespace_names_its_configuration_types():
    """``moq.video`` names every type its records take."""
    codec = moq.video.Codec.h264()
    output = moq.video.EncoderOutput(codec=codec)
    assert output.codec is codec
    assert output.backend is None
    assert output.preset is None
    assert isinstance(codec, moq.video.Codec)
    assert isinstance(moq.video.PixelFormat.rgba(), moq.video.PixelFormat)
    assert not hasattr(moq, "VideoCodec") and not hasattr(moq, "AudioCodec")


def test_encode_audio_with_opus_object():
    """Construct the Opus selection, encode actual audio, release in either order."""
    for codec_first in (True, False):
        broadcast = moq.BroadcastProducer()
        codec = moq.audio.Codec.opus()
        output = moq.audio.EncoderOutput(
            codec=codec,
        )
        producer = moq.audio.Producer(
            moq.media.CatalogProducer(broadcast),
            moq.audio.EncoderInput(format=moq.audio.SampleFormat.f32(), sample_rate=48_000, channels=1),
            output,
            track="mic",
        )
        if codec_first:
            del codec
            del output
        else:
            del output
            del codec
        # One 20 ms Opus frame of silence at 48 kHz mono.
        producer.write(moq.audio.Frame(timestamp=moq.Timestamp(0, 1_000_000), data=bytes(960 * 4)))
        assert producer.demand().name == "mic"
        producer.finish()
        broadcast.close()


async def test_audio_consumer_reports_its_playout_delay():
    """A fixed playout delay is reported back as is; an estimated one moves as frames are read."""
    origin = moq.OriginProducer()
    route = origin.route("audio-delay")
    broadcast = route.broadcast
    audio = moq.audio.Producer(
        moq.media.CatalogProducer(broadcast),
        moq.audio.EncoderInput(format=moq.audio.SampleFormat.f32(), sample_rate=48_000, channels=1),
        moq.audio.EncoderOutput(
            codec=moq.audio.Codec.opus(),
        ),
        track="mic",
    )

    consumer = origin.consume()
    broadcast_consumer = await asyncio.wait_for(consumer.request("audio-delay"), timeout=5.0)
    catalog = await asyncio.wait_for(moq.media.catalog(broadcast_consumer), timeout=5.0)
    rendition = catalog.audio["mic"]

    # No max delay: a zero one skips a group once its successor is a warmup old by the wall
    # clock, so a read that late starts on the second frame, and its warmup trims all the audio
    # left. This test reads every frame it wrote, however late.
    def output(delay: timedelta | None) -> moq.audio.DecoderOutput:
        if delay is None:
            return moq.audio.DecoderOutput(format=moq.audio.SampleFormat.f32(), delay=moq.Delay(max=None))
        fixed = moq.Delay(min=delay, max=None)
        return moq.audio.DecoderOutput(format=moq.audio.SampleFormat.f32(), delay=fixed, estimate=False)

    fixed = await moq.audio.Consumer.subscribe(broadcast_consumer, "mic", rendition, output(timedelta(milliseconds=80)))
    estimated = await moq.audio.Consumer.subscribe(broadcast_consumer, "mic", rendition, output(None))
    assert (fixed.sample_rate, fixed.channels) == (48_000, 1)
    assert fixed.delay == timedelta(milliseconds=80)
    initial = estimated.delay

    # Two 20 ms Opus frames of silence at 48 kHz mono.
    for i in range(2):
        audio.write(moq.audio.Frame(timestamp=moq.Timestamp(20 * i, 1_000), data=bytes(960 * 4)))
    assert isinstance(await asyncio.wait_for(anext(fixed), timeout=5.0), moq.audio.Frame)
    assert isinstance(await asyncio.wait_for(anext(estimated), timeout=5.0), moq.audio.Frame)

    assert fixed.delay == timedelta(milliseconds=80)
    assert estimated.delay != initial

    fixed.cancel()
    estimated.cancel()
    audio.finish()
    broadcast.close()


async def test_decode_video_frame():
    """A decoded frame owns its picture and converts to either layout, even after its consumer is cancelled."""
    origin = moq.OriginProducer()
    route = origin.route("video-decode-frame")
    broadcast = route.broadcast
    video = await moq.video.Producer.open(
        moq.media.CatalogProducer(broadcast),
        moq.video.EncoderInput(
            format=moq.video.PixelFormat.rgba(),
            width=320,
            height=240,
            framerate=moq.video.FrameRate(numerator=30000, denominator=1001),
        ),
        # Software so the encode is deterministic everywhere. uniffi nests each
        # variant inside the enum without declaring it a subclass, so the cast is
        # what makes the variant typecheck.
        moq.video.EncoderOutput(
            codec=moq.video.Codec.h264(),
            backend=cast(moq.video.Backend, moq.video.Backend.SOFTWARE()),
        ),
        track="camera",
    )

    # Exercise an encoder that rested before the decoder subscribed.
    assert video.name() == "openh264"
    applied = video.applied()
    assert applied is not None and applied.preset == moq.video.Preset.LOW_LATENCY
    rgba = bytes([0x80]) * (320 * 240 * 4)
    await video.cut()
    for i in range(10):
        await video.write(moq.video.Frame(timestamp=moq.Timestamp(i * 33_333, 1_000_000), data=rgba))
    assert video.name() is None
    assert video.applied() is None

    consumer = origin.consume()
    broadcast_consumer = await asyncio.wait_for(consumer.request("video-decode-frame"), timeout=5.0)
    catalog = await asyncio.wait_for(moq.media.catalog(broadcast_consumer), timeout=5.0)
    track_name = next(iter(catalog.video))
    rendition = catalog.video[track_name]

    delay = moq.Delay(max=None)
    backend = cast(moq.video.Backend, moq.video.Backend.SOFTWARE())
    output = moq.video.DecoderOutput(delay=delay, backend=backend)
    assert output.estimate is True
    decoder = await moq.video.Consumer.subscribe(broadcast_consumer, track_name, rendition, output)
    assert decoder.delay > timedelta(0)

    fixed_output = moq.video.DecoderOutput(
        delay=moq.Delay(min=timedelta(milliseconds=80), max=None), estimate=False, backend=backend
    )
    fixed = await moq.video.Consumer.subscribe(broadcast_consumer, track_name, rendition, fixed_output)
    assert fixed.delay == timedelta(milliseconds=80)

    # Keep the encoder fed so the decoder sees frames after it joined.
    for i in range(10, 40):
        await video.write(moq.video.Frame(timestamp=moq.Timestamp(i * 33_333, 1_000_000), data=rgba))

    frame = await asyncio.wait_for(anext(decoder), timeout=5.0)
    decoder.cancel()
    fixed.cancel()
    assert isinstance(frame, moq.video.DecodedFrame)
    assert frame.timestamp().scale == 1_000_000
    assert frame.surface() is None

    i420 = frame.pixels(moq.video.PixelFormat.i420())

    assert len(i420) == frame.width() * frame.height() * 3 // 2

    packed = frame.pixels(moq.video.PixelFormat.rgba())
    assert len(packed) == frame.width() * frame.height() * 4
    assert all(packed[i] == 0xFF for i in range(3, len(packed), 4)), "RGBA output should be opaque"

    frame.close()
    with pytest.raises(moq.Error.Closed):
        frame.pixels(moq.video.PixelFormat.i420())
    with pytest.raises(moq.Error.Closed):
        frame.surface()
    frame.close()

    await video.finish()
    broadcast.close()


async def test_broadcast_is_reachable_only_while_announced():
    origin = moq.OriginProducer()
    route = origin.route("live", hidden=True)
    track = route.broadcast.publish_track("events")
    consumer = origin.consume()
    with pytest.raises(Exception):
        await asyncio.wait_for(consumer.request("live"), timeout=5.0)

    route.announce()
    announced = consumer.announced()
    first = await next_route(announced)
    assert isinstance(first, moq.AnnounceEventPresent)
    assert first.announce.prefix == "live"

    route.withdraw()
    retracted = await next_route(announced)
    assert isinstance(retracted, moq.AnnounceEventAbsent)
    assert retracted.announce.prefix == "live"
    with pytest.raises(Exception):
        await asyncio.wait_for(consumer.request("live"), timeout=5.0)

    route.announce()
    back = await next_route(announced)
    assert isinstance(back, moq.AnnounceEventPresent)
    assert back.announce.route.identity == route.identity
    await asyncio.wait_for(consumer.request("live"), timeout=5.0)
    announced.cancel()
    track.finish()
    route.broadcast.close()


async def test_an_identity_pins_request_and_follow():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    cam = moq.Identity.parse("cam")
    other = moq.Identity.parse("other")
    route = origin.route("live", identity=moq.StableIdentity(id=cam, epoch=0))

    # Only a session mints an identity: callers name one, and never an empty one.
    assert str(cam) == cam.text() == "cam" and not cam.is_minted()
    assert cam == moq.Identity.parse("cam") and hash(cam) == hash(moq.Identity.parse("cam"))
    assert cam != other
    with pytest.raises(ValueError):
        moq.Identity()
    with pytest.raises(moq.Error.InvalidIdentity):
        moq.Identity.parse("")

    await asyncio.wait_for(consumer.request("live", identity=cam), timeout=5.0)
    with pytest.raises(moq.Error.Protocol):
        await asyncio.wait_for(consumer.request("live", identity=other), timeout=5.0)
    async with consumer.follow("live", identity=cam) as following:
        assert await asyncio.wait_for(following.available(), timeout=5.0) is not None
        # Another identity taking the path over ends the pinned stream.
        taken = origin.route("live", identity=moq.StableIdentity(id=other, epoch=0))
        assert await asyncio.wait_for(following.available(), timeout=5.0) is None
    taken.broadcast.close()
    route.broadcast.close()


async def test_the_route_or_its_broadcast_keeps_the_path_announced():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    route = origin.route("live")
    broadcast = route.broadcast
    assert route.broadcast is broadcast
    # The broadcast handle alone retracts nothing.
    del broadcast
    await asyncio.wait_for(consumer.request("live"), timeout=5.0)

    # Nor does dropping the route, while its broadcast is held.
    broadcast = route.broadcast
    del route
    await asyncio.wait_for(consumer.request("live"), timeout=5.0)
    broadcast.publish_track("data")
    broadcast.close()
    with pytest.raises(moq.Error.Protocol):
        await asyncio.wait_for(consumer.request("live"), timeout=5.0)

    # Cancelling retracts it under a live track, and later calls fail.
    cancelled = origin.route("cancelled")
    track = cancelled.broadcast.publish_track("data")
    await asyncio.wait_for(consumer.request("cancelled"), timeout=5.0)
    cancelled.cancel()
    with pytest.raises(moq.Error.Protocol):
        await asyncio.wait_for(consumer.request("cancelled"), timeout=5.0)
    with pytest.raises(moq.Error.Cancelled):
        cancelled.announce()
    track.close()
    cancelled.broadcast.close()


async def test_a_track_returned_alone_keeps_its_broadcast_live():
    """A helper that returns only its track once took the path offline while writes succeeded (#12937)."""
    origin = moq.OriginProducer()
    consumer = origin.consume()

    def start() -> moq.TrackProducer:
        return origin.route("live").broadcast.publish_track("data")

    track = start()
    gc.collect()
    live = await asyncio.wait_for(consumer.request("live"), timeout=5.0)
    reader = await asyncio.wait_for(live.subscribe_track_ordered("data"), timeout=5.0)
    track.append_group(b"hello", moq.Timestamp.unscaled(0)).finish_at(1)
    frame = await asyncio.wait_for(reader.read_frame(), timeout=5.0)
    assert frame is not None and frame.payload == b"hello"

    # It was the last handle publishing, so dropping it retracts the route.
    del track
    gc.collect()
    with pytest.raises(moq.Error.Protocol):
        await asyncio.wait_for(consumer.request("live"), timeout=5.0)


async def test_a_closed_route_leaves_its_replacement_alone():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    stale = origin.route("live")
    stale.broadcast.close()

    replacement = origin.route("live")
    with pytest.raises(moq.Error.Closed):
        stale.announce()
    with pytest.raises(moq.Error.Closed):
        stale.set_cost(1)
    stale.withdraw()
    await asyncio.wait_for(consumer.request("live"), timeout=5.0)
    replacement.broadcast.close()


async def test_announced_lists_a_prefix_and_refuses_a_wildcard():
    origin = moq.OriginProducer()
    consumer = origin.consume()
    announced = consumer.announced("room/alice")

    other = origin.route("room/bob/chat")
    chat = origin.route("room/alice/chat")
    match = await next_route(announced)
    assert isinstance(match, moq.AnnounceEventPresent)
    assert match.announce.prefix == "room/alice/chat"

    with pytest.raises(moq.Error.InvalidPrefix):
        consumer.announced("room/*")

    announced.cancel()
    other.broadcast.close()
    chat.broadcast.close()


async def test_dynamic_serves_a_request_under_a_prefix():
    origin = moq.OriginProducer()
    dynamic = origin.claim("live")
    consumer = origin.consume()

    pending = asyncio.create_task(consumer.request("live/cam"))
    request = await asyncio.wait_for(anext(dynamic), timeout=5.0)
    assert request.path == "live/cam"
    served = request.route()
    await asyncio.wait_for(pending, timeout=5.0)
    dynamic.cancel()
    served.broadcast.close()


async def test_cancelling_a_claim_loop_retracts_the_claim():
    """A break leaves a claim advertised, but cancelling the task waiting in its loop retracts it."""
    origin = moq.OriginProducer()
    dynamic = origin.claim("live")

    async def serve() -> None:
        async for _ in dynamic:
            pass

    task = asyncio.create_task(serve())
    await asyncio.sleep(0)  # let it park in the claim's wait
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    with pytest.raises(Exception) as excinfo:
        await asyncio.wait_for(dynamic.requested(), timeout=5.0)
    assert moq.is_shutdown(excinfo.value)


async def test_dynamic_and_json_handles_are_async_context_managers():
    """Every handle whose only cleanup is cancel() releases it on `async with` exit."""

    async def assert_cancelled(awaitable) -> None:
        with pytest.raises(Exception) as excinfo:
            await asyncio.wait_for(awaitable, timeout=5.0)
        assert moq.is_shutdown(excinfo.value)

    origin = moq.OriginProducer()
    async with origin.claim("live") as origin_dynamic:
        pass
    await assert_cancelled(origin_dynamic.requested())

    broadcast = moq.BroadcastProducer()
    async with broadcast.requests() as broadcast_dynamic:
        pass
    await assert_cancelled(broadcast_dynamic.requested_track())

    track = broadcast.publish_track("events")
    async with track.requests() as track_dynamic:
        pass
    await assert_cancelled(track_dynamic.requested_fill())

    snapshot = moq.json.SnapshotProducer(broadcast, broadcast.publish_track("state", moq.TrackInfo(timescale=1_000)))
    async with moq.json.SnapshotConsumer(broadcast.consume(), "state") as snapshot_consumer:
        pass
    await assert_cancelled(anext(snapshot_consumer))

    stream = moq.json.StreamProducer(broadcast, broadcast.publish_track("log", moq.TrackInfo(timescale=1_000)))
    async with moq.json.StreamConsumer(broadcast.consume(), "log") as stream_consumer:
        pass
    await assert_cancelled(anext(stream_consumer))

    window = moq.json.WindowProducer(broadcast.publish_track("window", moq.TrackInfo(timescale=1_000)))
    async with moq.json.WindowConsumer(broadcast.consume(), "window") as window_consumer:
        pass
    await assert_cancelled(anext(window_consumer))

    snapshot.finish()
    stream.finish()
    window.finish()
    track.finish()
    broadcast.close()


def test_media_catalog_handle_closes_with_broadcast():
    broadcast = moq.BroadcastProducer()
    catalog = moq.media.CatalogProducer(broadcast)
    catalog.set_section("app", {"value": 42})
    broadcast.close()
    with pytest.raises(moq.Error.Closed):
        catalog.remove_section("app")


async def test_closed_producers_and_encoders_refuse_calls():
    broadcast = moq.BroadcastProducer()
    now = moq.Timestamp(0, 1_000_000)

    def track(name: str) -> moq.TrackProducer:
        return broadcast.publish_track(name, moq.TrackInfo(timescale=1_000_000))

    snapshot = moq.json.SnapshotProducer(broadcast, track("snapshot"))
    stream = moq.json.StreamProducer(broadcast, track("stream"))
    window = moq.json.WindowProducer(track("window"))
    media = moq.media.TrackProducer.audio(
        broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head())
    )
    raw = moq.media.TrackStreamProducer.video(
        broadcast, moq.media.VideoInit(format=moq.media.VideoFormat.h264(), data=b"")
    )
    catalog = moq.media.CatalogProducer(broadcast)
    pcm = moq.audio.EncoderInput(format=moq.audio.SampleFormat.f32(), sample_rate=48_000, channels=1)
    opus = moq.audio.EncoderOutput(codec=moq.audio.Codec.opus())
    audio = moq.audio.Producer(catalog, pcm, opus)
    audio_encoder = await moq.audio.Encoder.open(opus)
    pictures = moq.video.EncoderInput(
        format=moq.video.PixelFormat.i420(),
        width=64,
        height=48,
        framerate=moq.video.FrameRate(numerator=30, denominator=1),
    )
    h264 = moq.video.EncoderOutput(
        codec=moq.video.Codec.h264(), backend=cast(moq.video.Backend, moq.video.Backend.SOFTWARE())
    )
    video = await moq.video.Producer.open(catalog, pictures, h264)
    video_encoder = await moq.video.Encoder.open(pictures, h264)
    timebase = moq.media.Timebase(broadcast)

    for handle in (snapshot, stream, window, media, raw, audio, audio_encoder, video, video_encoder, timebase):
        handle.close()
        handle.close()

    calls = [
        lambda: snapshot.update(1, now),
        lambda: stream.append(1, now),
        lambda: window.push(1, now),
        lambda: media.write_frame(b"a", now),
        lambda: raw.write(b"a"),
        audio.reanchor,
        audio_encoder.receive,
        video.demand,
        video_encoder.receive,
        lambda: moq.media.ContainerProducer(
            broadcast, moq.media.ContainerInit(moq.media.ContainerFormat.fmp4(), b"", timebase=timebase)
        ),
    ]
    for call in calls:
        with pytest.raises(moq.Error.Closed):
            call()
    broadcast.close()


def test_container_timebase_belongs_to_one_broadcast():
    owner = moq.BroadcastProducer()
    other = moq.BroadcastProducer()
    timebase = moq.media.Timebase(owner)
    with pytest.raises(moq.Error.Codec, match="another broadcast"):
        moq.media.ContainerProducer(
            other, moq.media.ContainerInit(moq.media.ContainerFormat.fmp4(), b"", timebase=timebase)
        )
    owner.close()
    with pytest.raises(moq.Error.Closed):
        moq.media.Timebase(owner)
    other.close()


async def test_request_handlers_end_when_their_source_closes():
    broadcast = moq.BroadcastProducer()
    tracks = broadcast.requests()
    datagrams = tracks.datagrams()
    broadcast.close()
    assert [request async for request in tracks] == []
    assert [request async for request in datagrams] == []


async def test_datagram_only_request_reaches_its_handler():
    broadcast = moq.BroadcastProducer()
    requests = broadcast.requests().datagrams()
    consumer = broadcast.consume().datagrams("events")
    request = await requests.requested()
    assert request is not None
    assert request.name == "events"
    track = request.accept()
    assert (await consumer.info()).timescale is None
    track.write(b"payload", timestamp=moq.Timestamp.unscaled(0))
    datagram = await consumer.recv()
    assert datagram is not None
    assert datagram.payload == b"payload"
    track.finish()
    assert await consumer.recv() is None
    requests.cancel()
    broadcast.close()
