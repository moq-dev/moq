//! Session-loss lookahead drain and same-identity resume tests.

use super::*;
use crate::audio::Pcm;
use crate::video::Frames;

/// Publish a broadcast at `room` with an explicit stable `identity` at `epoch`.
fn publish_with_identity(
	origin: &moq_net::origin::Producer,
	identity: moq_net::Identity,
	epoch: u64,
) -> (moq_net::origin::Route, catalog::Producer) {
	let route = origin
		.route(
			"room",
			moq_net::origin::RouteOptions::hidden().with_identity(identity, epoch),
		)
		.unwrap();
	let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	route.announce().unwrap();
	(route, catalog)
}

/// Create audio and video tracks with enough retention (`max_age`) to cover `lookahead` outages.
fn media_with_retention(
	route: &moq_net::origin::Route,
	catalog: &catalog::Producer,
	max_age: Duration,
) -> (
	moq_mux::container::Producer<Wire, VideoConfig>,
	moq_mux::container::Producer<Wire, AudioConfig>,
) {
	let mut vinfo = hang::container::track_info(hang::catalog::PRIORITY.video);
	vinfo.max_age = Some(max_age);
	let vtrack = route.broadcast().create_track("video", vinfo).unwrap();
	let mut vcfg = VideoConfig::new(VideoCodec::VP8);
	vcfg.coded_width = Some(640);
	vcfg.coded_height = Some(360);
	let vid = catalog.video(vtrack, Wire::legacy(Kind::Video), vcfg).unwrap();

	let mut ainfo = hang::container::track_info(hang::catalog::PRIORITY.audio);
	ainfo.max_age = Some(max_age);
	let atrack = route.broadcast().create_track("audio", ainfo).unwrap();
	let aud = catalog
		.audio(
			atrack,
			Wire::legacy(Kind::Audio),
			AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		)
		.unwrap();

	(vid, aud)
}

/// Decode a non-silent sample from [`packet`] back into its packet index.
fn packet_index(sample: f32) -> Option<u64> {
	if sample == 0.0 {
		return None;
	}
	let raw = (sample * 1024.0).round() as i64;
	(raw >= 1).then_some((raw - 1) as u64)
}

/// Drive frames and pulled PCM for `span`, collecting shown frame timestamps, heard packet indices,
/// and the count of silent PCM samples observed after the first non-silent sample.
async fn collect(
	frames: &mut Frames,
	pcm: &mut Pcm,
	last_packet: &mut Option<u64>,
	span: Duration,
	mut on_tick: impl FnMut(Instant),
) -> (Vec<Duration>, Vec<u64>, usize) {
	let start = Instant::now();
	let end = start.saturating_add(span);
	let mut next_tick = start.saturating_add(PACKET_DURATION);
	let mut shown = Vec::new();
	let mut heard = Vec::new();
	let mut silent_samples = 0usize;

	loop {
		tokio::select! {
			Some(frame) = frames.next() => {
				shown.push(Duration::try_from(frame.timestamp).unwrap());
			}
			Some(block) = pcm.read() => {
				for &value in block.data.iter() {
					if let Some(index) = packet_index(value) {
						if *last_packet != Some(index) {
							*last_packet = Some(index);
							heard.push(index);
						}
					} else if last_packet.is_some() {
						silent_samples += 1;
					}
				}
			}
			() = kio::clock::sleep_until(next_tick.min(end)) => {
				let now = Instant::now();
				on_tick(now);
				if now >= end {
					break;
				}
				next_tick = next_tick.saturating_add(PACKET_DURATION);
			}
		}
	}

	(shown, heard, silent_samples)
}

/// Write audio and video packets covering `[from_packet, to_packet)` onto `vid` and `aud`.
fn write_range(
	vid: &mut moq_mux::container::Producer<Wire, VideoConfig>,
	aud: &mut moq_mux::container::Producer<Wire, AudioConfig>,
	from_packet: u64,
	to_packet: u64,
) {
	for idx in from_packet..to_packet {
		aud.write(packet(idx)).unwrap();
		if idx % 2 == 0 {
			vid.write(picture(idx / 2)).unwrap();
		}
	}
}

/// Buffered lookahead drains seamlessly across 5 s, 10 s, and 12 s session losses (listen-only and
/// publish+listen) with zero silence while buffered and zero replay on same-identity reconnect.
#[tokio::test(start_paused = true)]
async fn rides_out_session_loss_draining_lookahead() {
	for (outage_secs, lookahead_secs, publish_along) in
		[(5u64, 15u64, false), (10, 15, false), (12, 15, false), (5, 15, true)]
	{
		let origin = moq_tokio::origin::spawn();
		let identity: moq_net::Identity = "feed-1".parse().unwrap();
		let max_age = Duration::from_secs(40);
		let prefill_packets = (lookahead_secs + 2) * 50; // 50 packets/sec

		let (route1, catalog1) = publish_with_identity(&origin, identity.clone(), 0);
		let (mut vid1, mut aud1) = media_with_retention(&route1, &catalog1, max_age);
		write_range(&mut vid1, &mut aud1, 0, prefill_packets);

		let _cohosted = publish_along.then(|| {
			origin
				.route("viewer", moq_net::origin::RouteOptions::default())
				.unwrap()
		});

		let mut settings = config(Duration::from_millis(80));
		settings.lookahead = Duration::from_secs(lookahead_secs);
		let player = play(&origin, settings);
		let mut frames = player.frames();
		let mut pcm = player.pcm().expect("pulled PCM");

		let mut next_packet = prefill_packets;
		let t0 = Instant::now();
		let mut last_packet = None;

		// Warm up for 1 s so playback and full lookahead are established.
		let (warm_v, warm_a, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |now| {
			let elapsed_packets = now.saturating_duration_since(t0).as_millis() as u64 / 20;
			let target = prefill_packets + elapsed_packets;
			if target > next_packet {
				write_range(&mut vid1, &mut aud1, next_packet, target);
				next_packet = target;
			}
		})
		.await;
		assert!(warm_v.len() >= 15, "warm video: {}", warm_v.len());
		assert!(warm_a.len() >= 30, "warm audio: {}", warm_a.len());
		let underruns_before = player.stats().underruns;

		// Drop the session abruptly (no `.finish()`) while media continues on the server timeline.
		drop(vid1);
		drop(aud1);
		drop(catalog1);
		drop(route1);

		let (out_v, out_a, out_silent) = collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_secs(outage_secs),
			|_| {},
		)
		.await;

		assert_eq!(
			out_silent, 0,
			"outage={outage_secs}s publish_along={publish_along}: silent samples during lookahead drain"
		);
		assert_eq!(
			player.stats().underruns,
			underruns_before,
			"outage={outage_secs}s publish_along={publish_along}: underrun during lookahead drain"
		);
		assert!(
			out_v.len() >= (outage_secs * 20) as usize,
			"outage={outage_secs}s: only {} video frames drained",
			out_v.len()
		);
		assert!(
			out_a.len() >= (outage_secs * 45) as usize,
			"outage={outage_secs}s: only {} audio packets drained",
			out_a.len()
		);
		assert!(
			out_v.windows(2).all(|w| w[1] > w[0]),
			"outage={outage_secs}s: video frames went backwards"
		);
		assert!(
			out_a.windows(2).all(|w| w[1] == w[0] + 1),
			"outage={outage_secs}s: audio packets not contiguous"
		);

		// Reconnect with the same broadcast identity, retaining older packets too so a broken
		// player without playhead resume would replay already-heard audio/video.
		let (route2, catalog2) = publish_with_identity(&origin, identity.clone(), 1);
		let (mut vid2, mut aud2) = media_with_retention(&route2, &catalog2, max_age);
		let elapsed_packets = Instant::now().saturating_duration_since(t0).as_millis() as u64 / 20;
		let server_now = prefill_packets + elapsed_packets;
		// Populate server cache from 0..server_now (aligned to GOP boundary) to test no-replay.
		write_range(&mut vid2, &mut aud2, 0, server_now);
		next_packet = server_now;

		let (rec_v, rec_a, rec_silent) =
			collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(3), |now| {
				let elapsed = now.saturating_duration_since(t0).as_millis() as u64 / 20;
				let target = prefill_packets + elapsed;
				if target > next_packet {
					write_range(&mut vid2, &mut aud2, next_packet, target);
					next_packet = target;
				}
			})
			.await;

		assert_eq!(
			rec_silent, 0,
			"outage={outage_secs}s publish_along={publish_along}: silent samples on reconnect"
		);
		assert_eq!(
			player.stats().underruns,
			underruns_before,
			"outage={outage_secs}s publish_along={publish_along}: underrun on reconnect"
		);
		assert_eq!(player.failure(), None);
		assert!(matches!(player.status(), Status::Online(_)));

		// Combined outage + post-reconnect audio and video must advance strictly forward with zero replay.
		let all_v: Vec<Duration> = out_v.iter().chain(rec_v.iter()).copied().collect();
		let all_a: Vec<u64> = out_a.iter().chain(rec_a.iter()).copied().collect();
		assert!(
			all_v.windows(2).all(|w| w[1] > w[0]),
			"outage={outage_secs}s: video replayed on reconnect"
		);
		assert!(
			all_a.windows(2).all(|w| w[1] > w[0]),
			"outage={outage_secs}s: audio replayed on reconnect: {:?}",
			all_a.windows(2).find(|w| w[1] <= w[0])
		);
		assert!(
			*rec_v.last().unwrap() > *out_v.last().unwrap() + Duration::from_secs(2),
			"outage={outage_secs}s: video did not advance after reconnect"
		);
	}
}

/// An outage longer than lookahead drains the buffered media first, exhausts cleanly, and resumes
/// forward from the live playhead without replaying already-heard media when the same identity returns.
#[tokio::test(start_paused = true)]
async fn resumes_cleanly_after_outage_longer_than_lookahead_exhausts_buffer() {
	let origin = moq_tokio::origin::spawn();
	let identity: moq_net::Identity = "feed-exhaust".parse().unwrap();
	let max_age = Duration::from_secs(40);
	let lookahead_secs = 4u64;
	let prefill_packets = (lookahead_secs + 1) * 50;

	let (route1, catalog1) = publish_with_identity(&origin, identity.clone(), 0);
	let (mut vid1, mut aud1) = media_with_retention(&route1, &catalog1, max_age);
	write_range(&mut vid1, &mut aud1, 0, prefill_packets);

	let mut settings = config(Duration::from_millis(80));
	settings.lookahead = Duration::from_secs(lookahead_secs);
	let player = play(&origin, settings);
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");

	let t0 = Instant::now();
	let mut next_packet = prefill_packets;
	let mut last_packet = None;
	collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |now| {
		let target = prefill_packets + now.saturating_duration_since(t0).as_millis() as u64 / 20;
		if target > next_packet {
			write_range(&mut vid1, &mut aud1, next_packet, target);
			next_packet = target;
		}
	})
	.await;
	let underruns_before = player.stats().underruns;

	drop(vid1);
	drop(aud1);
	drop(catalog1);
	drop(route1);

	// First 2.5 s drain smoothly from lookahead with zero silence.
	let (first_v, first_a, first_silent) = collect(
		&mut frames,
		&mut pcm,
		&mut last_packet,
		Duration::from_millis(2500),
		|_| {},
	)
	.await;
	assert_eq!(first_silent, 0, "silent samples while lookahead still holds");
	assert_eq!(player.stats().underruns, underruns_before);

	// Next 4.5 s exhaust the remaining buffer.
	let (rest_v, rest_a, rest_silent) = collect(
		&mut frames,
		&mut pcm,
		&mut last_packet,
		Duration::from_millis(4500),
		|_| {},
	)
	.await;
	assert!(
		rest_silent > 0,
		"expected buffer exhaustion during 7 s outage with 4 s lookahead"
	);
	let last_v = *first_v.iter().chain(rest_v.iter()).last().unwrap();
	let last_a = *first_a.iter().chain(rest_a.iter()).last().unwrap();

	// Reconnect with the same identity, still holding older history from 0.
	let (route2, catalog2) = publish_with_identity(&origin, identity.clone(), 1);
	let (mut vid2, mut aud2) = media_with_retention(&route2, &catalog2, max_age);
	let server_now = prefill_packets + Instant::now().saturating_duration_since(t0).as_millis() as u64 / 20;
	write_range(&mut vid2, &mut aud2, 0, server_now);
	next_packet = server_now;

	let (rec_v, rec_a, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(3), |now| {
		let target = prefill_packets + now.saturating_duration_since(t0).as_millis() as u64 / 20;
		if target > next_packet {
			write_range(&mut vid2, &mut aud2, next_packet, target);
			next_packet = target;
		}
	})
	.await;

	assert_eq!(player.failure(), None);
	assert!(matches!(player.status(), Status::Online(_)));
	assert!(rec_v.len() >= 30, "video did not resume: {}", rec_v.len());
	assert!(rec_a.len() >= 60, "audio did not resume: {}", rec_a.len());
	assert!(rec_v[0] > last_v, "video replayed {:?} <= {:?}", rec_v[0], last_v);
	assert!(rec_a[0] > last_a, "audio replayed {} <= {}", rec_a[0], last_a);
	assert!(rec_v.windows(2).all(|w| w[1] > w[0]));
	assert!(rec_a.windows(2).all(|w| w[1] > w[0]));
}

/// Repeated transient session losses keep draining and handing over seamlessly without replay.
#[tokio::test(start_paused = true)]
async fn rides_out_repeated_session_losses_without_silence_or_replay() {
	let origin = moq_tokio::origin::spawn();
	let identity: moq_net::Identity = "feed-repeat".parse().unwrap();
	let max_age = Duration::from_secs(40);
	let lookahead_secs = 8u64;
	let prefill_packets = (lookahead_secs + 2) * 50;

	let (mut route, mut catalog) = publish_with_identity(&origin, identity.clone(), 0);
	let (mut vid, mut aud) = media_with_retention(&route, &catalog, max_age);
	write_range(&mut vid, &mut aud, 0, prefill_packets);

	let mut settings = config(Duration::from_millis(80));
	settings.lookahead = Duration::from_secs(lookahead_secs);
	let player = play(&origin, settings);
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");

	let t0 = Instant::now();
	let mut next_packet = prefill_packets;
	let mut last_packet = None;
	collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |now| {
		let target = prefill_packets + now.saturating_duration_since(t0).as_millis() as u64 / 20;
		if target > next_packet {
			write_range(&mut vid, &mut aud, next_packet, target);
			next_packet = target;
		}
	})
	.await;
	let underruns_before = player.stats().underruns;

	let mut all_v = Vec::new();
	let mut all_a = Vec::new();

	for epoch in 1..=2u64 {
		drop(vid);
		drop(aud);
		drop(catalog);
		drop(route);

		let (out_v, out_a, out_silent) = collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(2500),
			|_| {},
		)
		.await;
		assert_eq!(out_silent, 0, "round {epoch}: silent during outage");
		all_v.extend(out_v);
		all_a.extend(out_a);

		(route, catalog) = publish_with_identity(&origin, identity.clone(), epoch);
		(vid, aud) = media_with_retention(&route, &catalog, max_age);
		let server_now = prefill_packets + Instant::now().saturating_duration_since(t0).as_millis() as u64 / 20;
		write_range(&mut vid, &mut aud, 0, server_now);
		next_packet = server_now;

		let (rec_v, rec_a, rec_silent) = collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(2500),
			|now| {
				let target = prefill_packets + now.saturating_duration_since(t0).as_millis() as u64 / 20;
				if target > next_packet {
					write_range(&mut vid, &mut aud, next_packet, target);
					next_packet = target;
				}
			},
		)
		.await;
		assert_eq!(rec_silent, 0, "round {epoch}: silent on reconnect");
		all_v.extend(rec_v);
		all_a.extend(rec_a);
	}

	assert_eq!(player.stats().underruns, underruns_before);
	assert!(
		all_v.windows(2).all(|w| w[1] > w[0]),
		"video replayed across repeated drops"
	);
	assert!(
		all_a.windows(2).all(|w| w[1] > w[0]),
		"audio replayed across repeated drops"
	);
	assert_eq!(player.failure(), None);
}

/// A new broadcast identity cuts over immediately while lookahead from the old identity is draining.
#[tokio::test(start_paused = true)]
async fn new_identity_cuts_over_immediately_while_draining_lookahead() {
	let origin = moq_tokio::origin::spawn();
	let max_age = Duration::from_secs(40);
	let (route1, catalog1) = publish_with_identity(&origin, "feed-a".parse().unwrap(), 0);
	let (mut vid1, mut aud1) = media_with_retention(&route1, &catalog1, max_age);
	write_range(&mut vid1, &mut aud1, 0, 400); // 8 s

	let mut settings = config(Duration::from_millis(80));
	settings.lookahead = Duration::from_secs(6);
	let player = play(&origin, settings);
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");

	let mut last_packet = None;
	let (before_v, _, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;
	let gen1 = player.shared.state.read().identity_generation;
	let high_ts = *before_v.last().unwrap();
	assert!(high_ts >= Duration::from_secs(1));

	// Drop feed-a and let lookahead drain briefly, then announce a different identity starting at 0.
	drop(vid1);
	drop(aud1);
	drop(catalog1);
	drop(route1);
	let (_, _, silent) = collect(
		&mut frames,
		&mut pcm,
		&mut last_packet,
		Duration::from_millis(500),
		|_| {},
	)
	.await;
	assert_eq!(silent, 0);

	let (route2, catalog2) = publish_with_identity(&origin, "feed-b".parse().unwrap(), 0);
	let (mut vid2, mut aud2) = media_with_retention(&route2, &catalog2, max_age);
	write_range(&mut vid2, &mut aud2, 0, 150);

	let (after_v, _, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;
	let gen2 = player.shared.state.read().identity_generation;
	assert_ne!(gen1, gen2, "new identity must bump identity_generation");
	assert!(
		after_v.iter().any(|ts| *ts < Duration::from_millis(400)),
		"new identity did not cut over immediately to its fresh timeline: {after_v:?}"
	);
}

/// Identity-less routes (`identity == None`) never assume the same generation across reconnects.
#[tokio::test(start_paused = true)]
async fn identity_less_wire_never_assumes_same_generation() {
	// Direct invariant check on `Shared`: two `Event::Online` with `identity == None` must bump
	// `identity_generation` every time instead of treating `None == None` as the same identity.
	let origin = moq_tokio::origin::spawn();
	let (player, _driver) = start(&origin, config(Duration::from_millis(80)));
	let bare1 = moq_net::broadcast::Info::new().produce();
	let bare2 = moq_net::broadcast::Info::new().produce();
	let src1 = Arc::new(moq_mux::Source::pinned(origin.consume(), bare1.consume()));
	let src2 = Arc::new(moq_mux::Source::pinned(origin.consume(), bare2.consume()));
	assert_eq!(src1.broadcast().info().identity, None);
	assert_eq!(src2.broadcast().info().identity, None);

	player.shared.apply(Event::Online(src1));
	let gen1 = player.shared.state.read().identity_generation;
	player.shared.apply(Event::Online(src2));
	let gen2 = player.shared.state.read().identity_generation;
	assert_ne!(
		gen1, gen2,
		"identity == None must never be treated as the same generation"
	);
}

/// Normal broadcast end plays out its entire buffered tail before transitioning offline.
#[tokio::test(start_paused = true)]
async fn normal_broadcast_finish_plays_out_buffered_tail_before_offline() {
	let origin = moq_tokio::origin::spawn();
	let max_age = Duration::from_secs(20);
	let (route, mut catalog) = publish_with_identity(&origin, "feed-finish".parse().unwrap(), 0);
	let (mut vid, mut aud) = media_with_retention(&route, &catalog, max_age);
	let total_packets = 150u64; // 3 s
	write_range(&mut vid, &mut aud, 0, total_packets);
	let _vfin = vid.finish().unwrap();
	let _afin = aud.finish().unwrap();
	catalog.finish().unwrap();

	let mut settings = config(Duration::from_millis(80));
	settings.lookahead = Duration::from_secs(4);
	let mut player = play(&origin, settings);
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");

	let mut last_packet = None;
	let (shown, heard, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(4), |_| {}).await;
	until(&mut player, Player::broadcast_finished).await;
	assert_eq!(player.status(), Status::Offline);
	assert_eq!(
		*shown.last().unwrap(),
		FRAME_DURATION * ((total_packets / 2 - 1) as u32)
	);
	assert_eq!(*heard.last().unwrap(), total_packets - 1);
}

/// Explicit mute, pause, and player drop stop draining immediately during an outage without leaks.
#[tokio::test(start_paused = true)]
async fn mute_pause_and_drop_stop_draining_immediately_during_outage() {
	// 1. Mute during outage stops audio drain immediately while video continues draining.
	{
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish_with_identity(&origin, "feed-mute".parse().unwrap(), 0);
		let (mut vid, mut aud) = media_with_retention(&route, &catalog, Duration::from_secs(30));
		write_range(&mut vid, &mut aud, 0, 400);
		let mut settings = config(Duration::from_millis(80));
		settings.lookahead = Duration::from_secs(6);
		let mut player = play(&origin, settings);
		let mut frames = player.frames();
		let mut pcm = player.pcm().expect("pulled PCM");
		let mut last_packet = None;
		collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;

		drop(vid);
		drop(aud);
		drop(catalog);
		drop(route);
		collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(300),
			|_| {},
		)
		.await;

		player.set_muted(true);
		until(&mut player, halves(true, false)).await;
		// Allow one block for stop propagation, then audio must stay silent while video keeps draining.
		collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(100),
			|_| {},
		)
		.await;
		let (shown_after, heard_after, _) = collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(500),
			|_| {},
		)
		.await;
		assert!(
			heard_after.is_empty(),
			"audio kept draining after mute: {heard_after:?}"
		);
		assert!(!shown_after.is_empty(), "video stopped draining on audio mute");
	}

	// 2. Pause during outage stops both video and audio decoders immediately.
	{
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish_with_identity(&origin, "feed-pause".parse().unwrap(), 0);
		let (mut vid, mut aud) = media_with_retention(&route, &catalog, Duration::from_secs(30));
		write_range(&mut vid, &mut aud, 0, 400);
		let mut settings = config(Duration::from_millis(80));
		settings.lookahead = Duration::from_secs(6);
		let mut player = play(&origin, settings);
		let mut frames = player.frames();
		let mut pcm = player.pcm().expect("pulled PCM");
		let mut last_packet = None;
		collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;

		drop(vid);
		drop(aud);
		drop(catalog);
		drop(route);
		collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(300),
			|_| {},
		)
		.await;

		player.set_paused(true);
		until(&mut player, halves(false, false)).await;
		// Past the small already-decoded DECODE_AHEAD window, none of the remaining 5 s lookahead plays.
		collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(250),
			|_| {},
		)
		.await;
		let (shown_after, heard_after, _) = collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(500),
			|_| {},
		)
		.await;
		assert!(
			shown_after.is_empty(),
			"video kept draining after pause: {shown_after:?}"
		);
		assert!(
			heard_after.is_empty(),
			"audio kept draining after pause: {heard_after:?}"
		);
	}

	// 3. Dropping the player during an outage tears down the driver and all handles promptly.
	{
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish_with_identity(&origin, "feed-drop".parse().unwrap(), 0);
		let (mut vid, mut aud) = media_with_retention(&route, &catalog, Duration::from_secs(30));
		write_range(&mut vid, &mut aud, 0, 400);
		let mut settings = config(Duration::from_millis(80));
		settings.lookahead = Duration::from_secs(6);
		let (player, driver) = start(&origin, settings);
		let driving = tokio::spawn(driver.run());
		let mut frames = player.frames();
		let mut pcm = player.pcm().expect("pulled PCM");
		let mut last_packet = None;
		collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;

		drop(vid);
		drop(aud);
		drop(catalog);
		drop(route);
		collect(
			&mut frames,
			&mut pcm,
			&mut last_packet,
			Duration::from_millis(300),
			|_| {},
		)
		.await;

		drop(player);
		kio::clock::timeout(Duration::from_secs(2), async {
			while frames.next().await.is_some() {}
			while pcm.read().await.is_some() {}
			driving.await.unwrap();
		})
		.await
		.expect("dropping player during outage leaked driver or handles");
	}
}

/// When the old session's draining tracks exhaust and return their deferred transport error while
/// the same-identity reconnect's replacement tracks are still opening, the stale error must not
/// poison `playback.failed` or prevent the replacement tracks from taking over.
#[tokio::test(start_paused = true)]
async fn old_session_exhausting_while_replacement_opens_does_not_poison_reconnect() {
	let origin = moq_tokio::origin::spawn();
	let identity: moq_net::Identity = "feed-overlap".parse().unwrap();
	let max_age = Duration::from_secs(30);
	let lookahead_secs = 2u64;
	let prefill_packets = (lookahead_secs + 1) * 50; // 3 s

	let (route1, catalog1) = publish_with_identity(&origin, identity.clone(), 0);
	let (mut vid1, mut aud1) = media_with_retention(&route1, &catalog1, max_age);
	write_range(&mut vid1, &mut aud1, 0, prefill_packets);

	let mut settings = config(Duration::from_millis(80));
	settings.lookahead = Duration::from_secs(lookahead_secs);
	let player = play(&origin, settings);
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");
	let mut last_packet = None;

	collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(1), |_| {}).await;

	// Drop session 1 and drain nearly all of its remaining 2 s lookahead.
	drop(vid1);
	drop(aud1);
	drop(catalog1);
	drop(route1);
	collect(
		&mut frames,
		&mut pcm,
		&mut last_packet,
		Duration::from_millis(1600),
		|_| {},
	)
	.await;

	// Reconnect with the same identity, announcing the catalog before the new tracks emit any
	// frames so the old draining tasks exhaust and exit with their deferred error while the
	// replacement tracks are still opening.
	let (route2, catalog2) = publish_with_identity(&origin, identity.clone(), 1);
	let (mut vid2, mut aud2) = media_with_retention(&route2, &catalog2, max_age);

	// Wait past the old buffer's exhaustion while the replacement tracks are still waiting for
	// their first frame.
	let (drain_v, drain_a, _) = collect(
		&mut frames,
		&mut pcm,
		&mut last_packet,
		Duration::from_millis(1200),
		|_| {},
	)
	.await;
	let last_v = drain_v.last().copied().unwrap_or(Duration::from_secs(2));
	let last_a = drain_a.last().copied().unwrap_or(100);

	// Now the reconnected tracks deliver live frames past the old buffer, starting on a GOP keyframe.
	let start_packet = 200;
	write_range(&mut vid2, &mut aud2, start_packet, start_packet + 160);

	let (rec_v, rec_a, _) = collect(&mut frames, &mut pcm, &mut last_packet, Duration::from_secs(2), |_| {}).await;
	assert_eq!(player.failure(), None);
	assert!(matches!(player.status(), Status::Online(_)));
	assert!(
		rec_v.len() >= 20,
		"video stayed dead after overlapping drain error: {}",
		rec_v.len()
	);
	assert!(
		rec_a.len() >= 40,
		"audio stayed dead after overlapping drain error: {}",
		rec_a.len()
	);
	assert!(rec_v[0] > last_v);
	assert!(rec_a[0] > last_a);
}
