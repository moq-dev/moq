//! Serving a broadcast to a viewer.

use super::*;
use hang::catalog::{AAC, AudioConfig, H264, H265, VP9, VideoCodec};

const VP9_KEYFRAME: &[u8] = b"\x91vp09\x82\x49\x83\x42\x20\x13\xf0\x0e\xf0\x00";

/// A viewer's pending play, and the viewer's end of its connection, which it reads nothing
/// more from: any reply blocks.
async fn unread_play() -> (Play<DuplexStream>, DuplexStream) {
	let (mut viewer, server) = pipe();
	let (media, _) = tokio::sync::mpsc::unbounded_channel();
	let mut play = tokio::select! {
		play = play_request(server) => play,
		_ = play_video(&mut viewer, client::Config::default(), media) => panic!("the viewer left"),
	};
	peer::fill(&mut play.wire.stream);
	(play, viewer)
}

/// A viewer waiting for its broadcast that floods input owing replies, without reading
/// them, stalls on its own TCP window instead of growing the queue of owed replies.
#[tokio::test(start_paused = true)]
async fn a_flooding_viewer_cannot_grow_the_pre_play_queue() {
	let (mut play, mut viewer) = unread_play().await;
	// A one-byte window makes every read owe an Acknowledgement.
	let flood = peer::window().repeat(100_000);
	let flooder = tokio::spawn(async move {
		viewer.write_all(&flood).await.unwrap();
		viewer
	});

	let left = kio::clock::timeout(Duration::from_secs(60), viewer_left(&mut play.wire, &mut play.request)).await;
	assert!(left.is_err(), "the wait ended: {left:?}");
	let queued = play.request.io().outgoing().len();
	assert!((1..=32).contains(&queued), "{queued} bytes of replies queued");
	assert!(!flooder.is_finished(), "the viewer wrote its whole flood unread");
	flooder.abort();
}

/// A viewer that stops before playback ends the wait even behind a reply it never reads.
#[tokio::test(start_paused = true)]
async fn a_stop_behind_an_unread_reply_ends_the_wait() {
	let (mut play, mut viewer) = unread_play().await;
	viewer
		.write_all(&[peer::ping(), peer::delete_stream()].concat())
		.await
		.unwrap();
	kio::clock::timeout(Duration::from_secs(60), viewer_left(&mut play.wire, &mut play.request))
		.await
		.expect("the stop waited on the reply")
		.unwrap();
}

/// A viewer reading at half the frame rate keeps up by skipping whole groups. The pipe holds
/// less than one video message, so each read backpressures the FLV export through the server.
#[tokio::test(start_paused = true)]
async fn a_slow_viewer_skips_whole_groups() {
	const FRAME: Duration = Duration::from_millis(40);
	const GOP: u32 = 25;
	const DELAY: Duration = Duration::from_millis(500);
	const SECONDS: u32 = 120;
	const WINDOW: usize = 4096; // Enough for the handshake, filled by a single NAL unit.
	let origin = moq_tokio::origin::spawn();
	let (_route, mut importer, _catalog) = publish_flv(&origin, moq_net::Identity::random(), &[&avc_header()]);
	let feed = async {
		let mut slice = [0x80; WINDOW];
		slice[1] = 0x88;
		for index in 0..SECONDS * GOP {
			slice[0] = if index % GOP == 0 { IDR[0] } else { 0x41 };
			let stamp = (FRAME * index).as_millis() as u32;
			importer
				.decode(&flv::tag(flv::TAG_VIDEO, stamp, &avc_frame(&slice)))
				.unwrap();
			kio::clock::sleep(FRAME).await;
		}
	};
	let (viewer, server) = tokio::io::duplex(WINDOW);
	let consumer = origin.consume();
	let serve = async {
		let mut export = Export::new(&consumer, cam0());
		export.delay = moq_mux::container::export::Delay::Fixed(DELAY);
		play_request(server).await.accept(export).await
	};
	let mut next = Duration::ZERO;
	let watch = async {
		let mut wire = Wire::new(viewer);
		let ask = kodecs_rtmp::Client::<client::Player>::play(client::Config::default(), APP, "cam0", SEED);
		let mut player = peer::dial(&mut wire, ask).await.unwrap().unwrap();
		loop {
			while let Some(message) = player.poll_message(wire.elapsed()).unwrap() {
				if let client::Message::Video { data, timestamp } = message
					&& data[1] == 1
				{
					let at = Duration::from_millis(timestamp.value.into());
					if at != next {
						assert!(
							at > next && next.subsec_nanos() == 0 && at.subsec_nanos() == 0,
							"{next:?} to {at:?}"
						);
						assert_eq!(data[0], 0x17, "resume on a keyframe");
					}
					next = at + FRAME;
					kio::clock::sleep(FRAME * 2).await;
				}
			}
			wire.flush(player.io()).await.unwrap();
			assert!(wire.read(player.io()).await.unwrap());
		}
	};
	tokio::select! {
		() = watch => unreachable!(),
		result = serve => panic!("play ended early: {result:?}"),
		() = feed => {}
	}
	// Allow a group for rounding to a keyframe and another for finishing it at half speed.
	let live = FRAME * GOP * SECONDS;
	assert!(live - next <= DELAY + FRAME * GOP * 2, "reached {next:?} at {live:?}");
}

/// A play stays on the identity it resolved: a publisher taking over the path never reaches
/// it, so the session never splices in another timeline or codec state, and the play fails
/// once its identity's route dies.
#[tokio::test(start_paused = true)]
async fn a_play_stays_on_its_identity_until_the_route_dies() {
	const OLD_DELTA: &[u8] = &[0x41, 0x9a, 0x02, 0x03];
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (old_route, mut old, old_catalog) =
		publish_flv(&origin, moq_net::Identity::random(), &[&avc_header(), &avc_frame(IDR)]);

	let (viewer, server) = pipe();
	let play_origin = consumer.clone();
	let played = tokio::spawn(async move {
		play_request(server)
			.await
			.accept(Export::new(&play_origin, cam0()))
			.await
	});
	let (tx, mut media) = tokio::sync::mpsc::unbounded_channel();
	let client = tokio::spawn(play_video(viewer, client::Config::default(), tx));
	let mut next = async || {
		media
			.recv()
			.await
			.expect("RTMP session closed before the expected media")
	};
	// The sequence header, then the keyframe.
	assert_eq!(next().await, avc_header());
	assert_eq!(next().await, avc_frame(IDR));

	let identity = moq_net::Identity::random();
	let mut identities = consumer.follow("live/cam0", identity.clone()).unwrap();
	let new_idr = avc_frame(&[0x65, 0x99, 0x99, 0x99, 0x99]);
	let _new = publish_flv(&origin, identity, &[&avc_header(), &new_idr]);
	identities.available().await.unwrap().expect("the new publisher serves");

	let delta = avc_frame(OLD_DELTA);
	old.decode(&flv::tag(flv::TAG_VIDEO, 40, &delta)).unwrap();
	assert_eq!(next().await, delta, "the play left its identity");

	drop((old, old_catalog, old_route));
	assert!(played.await.unwrap().is_err(), "the play ended cleanly");
	client.await.unwrap();
}

/// Serve the broadcast `videos` made to a client advertising `config`: how the play ended, the code
/// the client was refused with, and the first `want` video messages it got.
async fn play(
	videos: &[&[u8]],
	config: client::Config,
	want: usize,
) -> (Result<()>, Option<String>, Vec<bytes::Bytes>) {
	let origin = moq_tokio::origin::spawn();
	let _broadcast = (!videos.is_empty()).then(|| {
		let (route, importer, catalog) = publish_flv(&origin, moq_net::Identity::random(), videos);
		(route, importer.finish().unwrap(), catalog)
	});
	let consumer = origin.consume();
	let (viewer, server) = pipe();
	let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
	let client = async {
		let client = play_video(viewer, config, tx);
		let received = async {
			let mut media = Vec::new();
			while media.len() < want {
				media.push(rx.recv().await.expect("the play ended early"));
			}
			media
		};
		// Leaving once it has them ends a play that is served.
		tokio::select! {
			biased;
			media = received, if want > 0 => (None, media),
			refused = client => (refused, Vec::new()),
		}
	};
	let serve = async { play_request(server).await.accept(Export::new(&consumer, cam0())).await };
	let (result, (refused, media)) = tokio::join!(serve, client);
	(result, refused, media)
}

/// A viewer that advertised the multitrack `capsEx` receives every rendition in enhanced-RTMP
/// multitrack tags, which proves the negotiation reaches the FLV muxer.
#[tokio::test(start_paused = true)]
async fn play_multitrack_to_capable_client() {
	// Enhanced-RTMP multitrack framing constants, from the E-RTMP v2 spec.
	const KEYFRAME: u8 = 0x90;
	const MULTITRACK: u8 = 6;
	const SEQUENCE_START: u8 = 0;
	const CODED_FRAMES: u8 = 1;
	const MANY_TRACKS: u8 = 1 << 4;

	// Build one ManyTracks multitrack video tag body over two avc1 tracks.
	let tag = |packet_type: u8, tracks: [Vec<u8>; 2]| {
		let mut body = vec![KEYFRAME | MULTITRACK, MANY_TRACKS | packet_type];
		body.extend_from_slice(b"avc1"); // shared codec
		for (track_id, payload) in tracks.iter().enumerate() {
			body.extend_from_slice(&[track_id as u8, 0, 0, payload.len() as u8]);
			body.extend_from_slice(payload);
		}
		body
	};
	// avc1 prefixes a 3-byte composition time (zero) before the NALU.
	let nalu = |b: u8| vec![0, 0, 0, 0, 0, 0, 5, 0x65, b, 0x84, 0x21, 0x00];
	let videos: [&[u8]; 2] = [
		&tag(SEQUENCE_START, [avcc(0x1f), avcc(0x1e)]),
		&tag(CODED_FRAMES, [nalu(0x88), nalu(0x99)]),
	];

	// Two sequence headers and two keyframes, across the two tracks.
	let (result, _, media) = play(&videos, capable(CAPS_EX_MULTITRACK, &["avc1"]), 4).await;
	result.unwrap();
	let mut tracks: Vec<_> = media
		.iter()
		.map(|data| {
			assert_eq!(data[0] & 0x0f, MULTITRACK, "video message should be multitrack-framed");
			assert_eq!(&data[2..6], b"avc1");
			(data[1] & 0x0f, data[6])
		})
		.collect();
	tracks.sort_unstable();
	assert_eq!(
		tracks,
		[
			(SEQUENCE_START, 0),
			(SEQUENCE_START, 1),
			(CODED_FRAMES, 0),
			(CODED_FRAMES, 1)
		]
	);
}

/// A play that cannot be served is refused instead of started, and the caller hears of it too: a
/// broadcast whose codec the viewer never advertised at once, and one that is missing at the
/// resolve deadline.
#[tokio::test(start_paused = true)]
async fn an_unservable_play_is_refused() {
	let missing: &[&[u8]] = &[];
	for (videos, waited) in [(&[VP9_KEYFRAME][..], Duration::ZERO), (missing, PLAY_RESOLVE_TIMEOUT)] {
		let start = kio::clock::Instant::now();
		let (result, refused, _) = play(videos, client::Config::default(), 0).await;
		result.expect_err("the play was served");
		assert_eq!(refused.as_deref(), Some("NetStream.Play.Failed"));
		assert_eq!(start.elapsed(), waited);
	}
}

/// A single-track client gets the best enabled rendition of each kind it can decode, whatever the
/// names, and is refused citing the best one when it can decode none. A multitrack client must
/// decode every enabled rendition. What a client advertises for one kind says nothing of the other.
#[test]
fn play_selection_takes_what_the_viewer_can_play() {
	/// A codec, its height or bitrate, and whether it is enabled.
	type Rendition<C> = (C, u32, bool);

	fn support(fourccs: &[&[u8; 4]]) -> FourCcSupport {
		FourCcSupport {
			any: false,
			fourccs: fourccs.iter().map(|fourcc| **fourcc).collect(),
		}
	}
	/// The renditions a client is left with, best first, each kind named from `a` in listed order.
	fn select(
		video: &[Rendition<VideoCodec>],
		audio: &[Rendition<AudioCodec>],
		capabilities: Capabilities,
	) -> std::result::Result<String, String> {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		for (name, (codec, height, enabled)) in ('a'..).zip(video) {
			let mut config = VideoConfig::new(codec.clone());
			config.coded_width = Some(height * 16 / 9);
			config.coded_height = Some(*height);
			config.enabled = *enabled;
			catalog.video.renditions.insert(name.into(), config);
		}
		for (name, (codec, bitrate, enabled)) in ('a'..).zip(audio) {
			let mut config = AudioConfig::new(codec.clone(), 48_000, 2);
			config.bitrate = Some((*bitrate).into());
			config.enabled = *enabled;
			catalog.audio.renditions.insert(name.into(), config);
		}
		play_selection(&catalog, &capabilities)?.retain(&mut catalog);
		let video = catalog.video.enabled().map(|(name, _)| name.as_str());
		let audio = catalog.audio.enabled().map(|(name, _)| name.as_str());
		Ok(video.chain(audio).collect())
	}

	let h264 = || {
		VideoCodec::from(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		})
	};
	let h265 = || {
		VideoCodec::from(H265 {
			in_band: false,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 120,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		})
	};
	// Name order would pick the lowest rendition. Each case enables some of the three.
	let video = |a, b, c| [(h264(), 360, a), (h265(), 1080, b), (h264(), 720, c)];
	let vp9 = [(
		VideoCodec::from(VP9 {
			level: 10,
			bit_depth: 8,
			..Default::default()
		}),
		0,
		true,
	)];
	let aac = || AudioCodec::AAC(AAC { profile: 2 });
	// Name order would check Opus first and refuse a legacy client that can play the AAC.
	let audio = |b| [(AudioCodec::Opus, 128_000, true), (aac(), 64_000, b)];

	let legacy = Capabilities::default;
	let single = |video: &[&[u8; 4]], audio: &[&[u8; 4]]| Capabilities::new(0, support(video), support(audio));
	let multitrack =
		|video: &[&[u8; 4]], audio: &[&[u8; 4]]| Capabilities::new(CAPS_EX_MULTITRACK, support(video), support(audio));
	let any = FourCcSupport {
		any: true,
		fourccs: Vec::new(),
	};

	for (line, selected, expected) in [
		(line!(), select(&video(true, true, true), &[], legacy()), Ok("ca")),
		(
			line!(),
			select(&video(true, true, true), &[], single(&[b"hvc1"], &[])),
			Ok("bca"),
		),
		(
			line!(),
			select(&video(true, true, true), &[], multitrack(&[b"hvc1"], &[])),
			Err("avc1"),
		),
		(line!(), select(&video(true, true, false), &[], legacy()), Ok("a")),
		(
			line!(),
			select(&video(true, true, false), &[], multitrack(&[b"avc1"], &[])),
			Err("hvc1"),
		),
		(
			line!(),
			select(&video(true, false, false), &[], multitrack(&[b"avc1"], &[])),
			Ok("a"),
		),
		// Only disabled renditions are H.264, so the play is refused, not accepted with no video.
		(line!(), select(&video(false, true, false), &[], legacy()), Err("hvc1")),
		// With no enabled video at all, there is nothing to refuse.
		(line!(), select(&video(false, false, false), &[], legacy()), Ok("")),
		(line!(), select(&vp9, &[], single(&[b"vp09"], &[])), Ok("a")),
		(line!(), select(&vp9, &[], single(&[], &[b"vp09"])), Err("vp09")),
		(
			line!(),
			select(&vp9, &[], Capabilities::new(0, any, support(&[]))),
			Ok("a"),
		),
		(line!(), select(&[], &audio(true), legacy()), Ok("b")),
		(line!(), select(&[], &audio(false), legacy()), Err("Opus")),
		(
			line!(),
			select(&[], &audio(true), multitrack(&[], &[b"Opus"])),
			Err("mp4a"),
		),
		(
			line!(),
			select(
				&[],
				&[(AudioCodec::Opus, 32_000, true), (AudioCodec::Ac3, 128_000, true)],
				legacy(),
			),
			Err("ac-3"),
		),
		// An AC-3 decoder can't play the sibling E-AC-3, even at a higher bitrate.
		(
			line!(),
			select(
				&[],
				&[(AudioCodec::Ac3, 128_000, true), (AudioCodec::Ec3, 256_000, true)],
				single(&[], &[b"ac-3"]),
			),
			Ok("a"),
		),
	] {
		match (&selected, expected) {
			(Ok(kept), Ok(expected)) => assert_eq!(kept, expected, "line {line}"),
			(Err(err), Err(expected)) => assert!(err.contains(expected), "line {line}: {err}"),
			_ => panic!("line {line}: {selected:?}, not {expected:?}"),
		}
	}
}
