//! Tracks merged by decode time, and what a short delay holds or drops.

use super::*;

// The interleave is a function of the media, not of arrival (moq-dev/moq#2829): each frame
// goes out a fixed delay after its decode time, in `(DTS, PID)` order, and one that arrives
// past that deadline is dropped.

/// A video and an audio rendition written frame by frame, on the late-join fixture's
/// cadence, so a test decides exactly what each exporter has seen when it polls.
struct Interleave {
	_broadcast: moq_net::broadcast::Producer,
	_catalog: crate::catalog::Producer,
	video: Producer<HangWire>,
	audio: Producer<HangWire>,
	source: crate::Source,
	/// The next audio frame to write.
	audio_index: u64,
	/// Audio frames per group.
	audio_group: u64,
	/// The paused clock's instant at media time zero, set by the first [`Self::at`].
	start: Option<kio::clock::Instant>,
	/// Added to every timestamp, in microseconds.
	offset: u64,
}

impl Interleave {
	async fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
		let video = Producer::new(track, HangWire::legacy(crate::container::Kind::Video));

		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);
		let audio = Producer::new(track, HangWire::legacy(crate::container::Kind::Audio));

		Self {
			source: crate::source::announced(&consumer).await,
			_broadcast: broadcast,
			_catalog: catalog,
			video,
			audio,
			audio_index: 0,
			audio_group: AUDIO_GROUP,
			start: None,
			offset: 0,
		}
	}

	/// An exporter with its subscriptions resolved, so later polls need no runtime.
	async fn export(&self, delay: Duration) -> Export<crate::catalog::Consumer> {
		let mut export = open_export(self.source.clone(), delay).await.unwrap();
		assert!(drain_frames(&mut export).await.is_empty());
		export
	}

	/// Run the paused clock to `micros` of media time, as a live source would.
	async fn at(&mut self, micros: u64) {
		let start = *self.start.get_or_insert_with(kio::clock::now);
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(micros))).await;
	}

	fn video(&mut self, tick: u64) {
		let keyframe = tick.is_multiple_of(GOP);
		let slice = if keyframe {
			vec![0x65u8; 3_000]
		} else {
			vec![0x41u8; 400]
		};
		self.video
			.write(Frame {
				timestamp: Timestamp::from_micros(tick * VIDEO_US).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe,
			})
			.unwrap();
	}

	/// Write every audio frame that starts before `until` microseconds, one at a time,
	/// polling `export` after each.
	fn audio_until(&mut self, until: u64, export: &mut Export<crate::catalog::Consumer>, out: &mut Vec<Frame>) {
		while self.audio_index * AUDIO_US < until {
			self.audio_frame();
			out.extend(poll_frames(export));
		}
	}

	/// Write the next audio frame.
	fn audio_frame(&mut self) {
		let index = self.audio_index;
		self.audio
			.write(Frame {
				timestamp: Timestamp::from_micros(self.offset + index * AUDIO_US).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from_iter((0..180u16).map(|i| (i ^ index as u16) as u8)),
				keyframe: index.is_multiple_of(self.audio_group),
			})
			.unwrap();
		self.audio_index += 1;
	}

	fn finish(&mut self) {
		self.video.finish_in_place().unwrap();
		self.audio.finish_in_place().unwrap();
	}
}

/// Every PES start's decode time (its DTS, else its PTS) in the order the stream carries
/// them, across PIDs.
fn pes_decode_in_order(frames: &[Frame]) -> Vec<u64> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut out = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::PesStart(pes)) = packet.payload
			&& let Some(pts) = pes.header.pts
		{
			out.push(pes.header.dts.unwrap_or(pts).as_u64());
		}
	}
	out
}

/// Whether every PES start decodes no earlier than those ahead of it, up to one grid slot:
/// a slot spreads each PID's packets among the others, so units sharing one may swap.
fn in_decode_order(decode: &[u64]) -> bool {
	let slot = PCR_INTERVAL.as_micros() as u64 * 90 / 1_000;
	let mut high = 0;
	decode.iter().all(|&d| {
		high = high.max(d);
		d + slot >= high
	})
}

/// Audio lagging video by up to a frame, on a live clock: each video frame lands before
/// the audio that precedes it. Returns the decode order the exporter emitted.
async fn lagging_audio(delay: Duration) -> Vec<Frame> {
	let mut rig = Interleave::new().await;
	let mut export = rig.export(delay).await;
	let mut out = Vec::new();
	for tick in 0..TICKS / 2 {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	rig.finish();
	out.extend(drain_frames(&mut export).await);
	assert_eq!(export.dropped(), 0, "every frame arrived inside its deadline");
	out
}

#[tokio::test(start_paused = true)]
async fn late_audio_still_arrives_on_time() {
	let frames = lagging_audio(Duration::from_millis(500)).await;
	// 75 video frames, and the audio packed several frames a PES.
	assert!(assert_on_time(&frames) > 80, "too little output to judge");
}

/// A zero delay holds nothing, so the interleave stays in arrival order.
#[tokio::test(start_paused = true)]
async fn zero_delay_keeps_arrival_order() {
	let decode = pes_decode_in_order(&lagging_audio(Duration::ZERO).await);
	assert!(
		!in_decode_order(&decode),
		"video should have led the audio that arrived after it"
	);
}

/// A live join at zero or a short delay of 720p H.264 High at level 3.1 with B-frames, whose SPS and catalog
/// declare no reordering or timing, beside AAC: the decode clock holds the first keyframe until
/// the level's five pictures follow it, and the audio released meanwhile waits for it rather than
/// being discarded as leading video it does not lead. Every AAC frame from the keyframe on goes
/// out, and every picture still decodes at or before it is presented.
#[tokio::test(start_paused = true)]
async fn zero_delay_audio_waits_for_an_untimed_keyframe_held_for_reordering() {
	for delay in [Duration::ZERO, Duration::from_millis(100)] {
		untimed_keyframe_held_for_reordering(delay, Untimed::default()).await;
	}
}

/// The same beside a Baseline rendition of the same pictures, which reorders nothing and so
/// knows each DTS as it is read: its pictures wait for the held keyframe too, rather than
/// carrying the clock past it and past the audio waiting on it.
#[tokio::test(start_paused = true)]
async fn zero_delay_plain_video_waits_for_an_untimed_keyframe_held_for_reordering() {
	untimed_keyframe_held_for_reordering(
		Duration::ZERO,
		Untimed {
			plain: true,
			..Default::default()
		},
	)
	.await;
}

/// The same with a second untimed High rendition at 360p, whose level bound reorders sixteen
/// pictures to the 720p rendition's five: the shallower clock waits for the deeper one's first
/// picture rather than carrying the PCR past it and the Baseline keyframe.
#[tokio::test(start_paused = true)]
async fn zero_delay_untimed_clocks_of_different_depths_wait_for_each_other() {
	untimed_keyframe_held_for_reordering(
		Duration::ZERO,
		Untimed {
			plain: true,
			deep: true,
			..Default::default()
		},
	)
	.await;
}

/// The same with each GOP ended cleanly and the output read before the next keyframe arrives:
/// the end settles the clock, and the audio read meanwhile still waits for the next keyframe's
/// DTS rather than carrying the PCR past it.
#[tokio::test(start_paused = true)]
async fn zero_delay_audio_waits_across_a_clean_group_end_of_untimed_video() {
	untimed_keyframe_held_for_reordering(
		Duration::ZERO,
		Untimed {
			cut: true,
			..Default::default()
		},
	)
	.await;
}

/// The untimed 720p High video with a catalog `reorder` (zero, in presentation order, or two):
/// each group decodes on the clock that declares, which knows every DTS once the group's first
/// pictures past the depth are read. When the video then stalls, still live, the audio read beside
/// it at zero delay goes out as it arrives rather than waiting behind the video for the hold's span.
/// The rig writes audio up to a frame after its time, so at zero delay some of it goes out late
/// whatever the hold does: only what is held is judged.
#[tokio::test(start_paused = true)]
async fn zero_delay_audio_beside_stalled_declared_video_is_not_held() {
	for reorder in [0, 2] {
		let mut rig = untimed_high().await;
		rig._catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.values_mut()
			.next()
			.unwrap()
			.reorder = Some(reorder);
		let mut export = rig.export(Duration::ZERO).await;
		let mut out = Vec::new();
		const PICTURES: u64 = 6;
		for tick in 0..PICTURES {
			rig.at(tick * VIDEO_US).await;
			let mut frame = untimed_frame(rig.offset, tick);
			if reorder == 0 {
				frame.timestamp = Timestamp::from_micros(rig.offset + (tick + 1) * VIDEO_US).unwrap();
			}
			rig.video.write(frame).unwrap();
			out.extend(poll_frames(&mut export));
			rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
		}
		// A second of audio on time while the video sends nothing more.
		let stall = PICTURES * VIDEO_US;
		for at in (stall..=stall + 1_000_000).step_by(AUDIO_US as usize) {
			rig.at(at).await;
			rig.audio_until(at, &mut export, &mut out);
		}
		out.extend(poll_frames(&mut export));
		// The pictures the stalled clock still holds, and the audio frame just read.
		let held = export.buffered();
		assert!(
			held <= 4,
			"reorder {reorder}: {held} frames held behind video whose DTS is declared"
		);
	}
}

/// The same beside a Baseline rendition, behind a 50 ms delay the untimed keyframe's hold outlasts:
/// the export waits for the held keyframe before it starts its clock rather than starting it on the
/// Baseline video and audio and then judging every untimed picture late.
#[tokio::test(start_paused = true)]
async fn a_short_delay_waits_for_an_untimed_keyframe_beside_baseline_video() {
	untimed_keyframe_held_for_reordering(
		Duration::from_millis(50),
		Untimed {
			plain: true,
			..Default::default()
		},
	)
	.await;
}

/// The same as a follow switches to it: the replacement acquires its clock on its own engine,
/// which waits for the held keyframe too, rather than anchoring on the Baseline video and then
/// judging every untimed picture late.
#[tokio::test(start_paused = true)]
async fn a_short_delay_follow_waits_for_an_untimed_keyframe_beside_baseline_video() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let mut export = open_export(
		crate::source::resolved(&origin, "live").await,
		Duration::from_millis(50),
	)
	.await
	.unwrap();
	let start = kio::clock::now();
	let at = |ms: u64| kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms)));
	let mut out = Vec::new();
	for ms in (0..400).step_by(20) {
		at(ms).await;
		write_aac(&mut old_audio, ms);
		out.extend(poll_frames(&mut export));
	}

	// The replacement: untimed 720p High, and a Baseline rendition of the same pictures.
	let (new, mut new_catalog) = publish_live::<()>(&origin, route());
	let mut high = h264_rendition(&mut new.broadcast().clone(), &mut new_catalog, "high.avc1");
	let mut baseline = h264_rendition(&mut new.broadcast().clone(), &mut new_catalog, "base.avc1");
	{
		let mut snapshot = new_catalog.modify(None).unwrap();
		let video = snapshot.video.renditions.get_mut("high.avc1").unwrap();
		video.codec = H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		}
		.into();
		video.coded_width = Some(1280);
		video.coded_height = Some(720);
	}
	let replacement = origin.consume().request("live", None).await.unwrap();
	let stream = crate::catalog::Consumer::new(&replacement, Default::default())
		.await
		.unwrap();
	let mut export = export.follow(replacement, stream).unwrap();
	let resumed = 400;
	let offset = (60_000 + resumed) * 1_000;
	const PICTURES: u64 = 2 * GOP;
	for tick in 0..PICTURES {
		at(resumed + tick * VIDEO_US / 1_000).await;
		high.write(untimed_frame(offset, tick)).unwrap();
		let keyframe = tick.is_multiple_of(GOP);
		let slice = if keyframe { [0x65u8; 400] } else { [0x41u8; 400] };
		baseline
			.write(Frame {
				timestamp: Timestamp::from_micros(offset + (tick + 1) * VIDEO_US).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe,
			})
			.unwrap();
		out.extend(poll_frames(&mut export));
	}
	let _finished = high.finish().unwrap();
	let _finished = baseline.finish().unwrap();
	new_catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	out.extend(rest);
	end.unwrap();

	let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let video = video_pes_timing(&bytes);
	assert_eq!(
		video.len() as u64,
		2 * PICTURES,
		"every picture of both renditions went out, {} dropped",
		export.dropped()
	);
	assert!(video.iter().all(|&(pts, dts)| dts <= pts), "{video:?}");
}

/// The same with the media starting at zero, so the clock gives the opening pictures decode
/// times before the timeline's start: they keep their picture spacing, and every one goes out.
#[tokio::test(start_paused = true)]
async fn untimed_video_starting_at_zero_keeps_its_opening_pictures() {
	for delay in [Duration::ZERO, Duration::from_millis(50), Duration::from_millis(100)] {
		untimed_keyframe_held_for_reordering(
			delay,
			Untimed {
				plain: true,
				zero: true,
				..Default::default()
			},
		)
		.await;
	}
}

/// What [`untimed_keyframe_held_for_reordering`] writes beside the untimed 720p High video.
#[derive(Default)]
struct Untimed {
	/// A Baseline rendition of the same pictures.
	plain: bool,
	/// A second untimed High rendition at 360p, which the level lets reorder deeper.
	deep: bool,
	/// End each GOP cleanly, reading the output before the next keyframe.
	cut: bool,
	/// Start the media at zero rather than a minute in, so the opening pictures decode before
	/// the timeline's start.
	zero: bool,
}

/// Video that stalls with its untimed keyframe still held for reordering, beside continuous audio
/// and a sparse Baseline rendition with one picture queued early and the next seconds later: once
/// the audio outlasts the hold's span, what is queued goes in decode order across the tracks, so
/// the audio never carries the PCR past the Baseline picture still waiting. Padded to a multiplex
/// rate too, where a zero delay sheds nothing that waits.
#[tokio::test(start_paused = true)]
async fn zero_delay_stall_escape_keeps_decode_order_across_tracks() {
	for rate in [None, Some(20_000_000)] {
		zero_delay_stall_escape(rate).await;
	}
}

async fn zero_delay_stall_escape(rate: Option<u64>) {
	let mut rig = untimed_high().await;
	let track = rig
		._broadcast
		.create_track(
			rig._broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let mut cfg = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	cfg.container = Container::Legacy;
	cfg.description =
		Some(crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
	rig._catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(track.name().to_string(), cfg);
	let mut baseline = Producer::new(track, HangWire::legacy(crate::container::Kind::Video));
	let mut export = rig.export(Duration::ZERO).await;
	if let Some(rate) = rate {
		export = export.with_mux_rate(rate).unwrap();
	}
	let mut out = Vec::new();
	let offset = rig.offset;
	let picture = |tick: u64, keyframe: bool| Frame {
		timestamp: Timestamp::from_micros(offset + (tick + 1) * VIDEO_US).unwrap(),
		decode: None,
		duration: None,
		payload: length_prefixed(&[&[if keyframe { 0x65u8 } else { 0x41 }; 400]]),
		keyframe,
	};
	// The keyframe and two pictures after it, short of the five that settle it.
	for tick in 0..3 {
		rig.at(tick * VIDEO_US).await;
		untimed_picture(&mut rig, tick);
		if tick == 0 {
			baseline.write(picture(tick, true)).unwrap();
		}
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	// Three seconds of audio, past the hold's two, then the Baseline's next picture.
	const TICKS: u64 = 75;
	for tick in 3..TICKS {
		rig.at(tick * VIDEO_US).await;
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	baseline.write(picture(TICKS, false)).unwrap();
	for tick in TICKS..TICKS + 10 {
		rig.at(tick * VIDEO_US).await;
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	assert!(
		!video_pes_timing(&bytes).is_empty(),
		"{rate:?}: the Baseline picture went out"
	);
	// What has not gone out still waits within the hold's span behind the stalled video.
	assert_eq!(export.dropped(), 0, "{rate:?}: nothing waiting is shed");
	assert_decodes_after_the_clock(&out);
}

/// Video that stalls with its untimed keyframe still held for reordering, beside audio that
/// keeps every frame at one presentation time, so its span never releases the hold: the audio
/// waits in the jitter buffer, charged against its track's byte budget, and is read no further
/// once that is spent.
#[tokio::test(start_paused = true)]
async fn zero_delay_audio_behind_stalled_untimed_video_keeps_its_byte_budget() {
	let mut rig = untimed_high().await;
	let mut export = rig.export(Duration::ZERO).await;
	let mut out = Vec::new();
	// The keyframe and two pictures after it, short of the five that settle it.
	const PICTURES: u64 = 3;
	for tick in 0..PICTURES {
		rig.at(tick * VIDEO_US).await;
		untimed_picture(&mut rig, tick);
		out.extend(poll_frames(&mut export));
	}
	// Twice the budget, each frame near the largest ADTS frame, all presented with the keyframe.
	const PAYLOAD: usize = 8_000;
	let budget = crate::jitter::MAX_BYTES;
	for index in 0..2 * budget / PAYLOAD {
		rig.audio
			.write(Frame {
				timestamp: Timestamp::from_micros(rig.offset + VIDEO_US).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from(vec![index as u8; PAYLOAD]),
				keyframe: (index as u64).is_multiple_of(AUDIO_GROUP),
			})
			.unwrap();
		if index % 64 == 0 {
			out.extend(poll_frames(&mut export));
		}
	}
	out.extend(poll_frames(&mut export));

	let held = export.buffered() - PICTURES as usize;
	// Each frame costs its payload and a little more, so the budget holds a few less than it
	// fits payloads.
	assert!(held * PAYLOAD <= budget + PAYLOAD, "{held} frames held past the budget");
	assert!(
		held * (PAYLOAD + 1_024) >= budget,
		"{held} frames held, short of the budget"
	);
	assert_decodes_after_the_clock(&out);
}

/// The rig's video as 720p H.264 High at level 3.1 that declares no reordering or timing, a
/// minute in, so the first pictures can decode the reordering ahead of their presentation.
async fn untimed_high() -> Interleave {
	let mut rig = Interleave::new().await;
	rig.offset = 60_000_000;
	let mut snapshot = rig._catalog.modify(None).unwrap();
	let video = snapshot.video.renditions.values_mut().next().unwrap();
	video.codec = H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
		in_band: false,
	}
	.into();
	video.coded_width = Some(1280);
	video.coded_height = Some(720);
	drop(snapshot);
	rig
}

/// Write the untimed High rendition's picture of `tick`, in decode order.
fn untimed_picture(rig: &mut Interleave, tick: u64) {
	let frame = untimed_frame(rig.offset, tick);
	rig.video.write(frame).unwrap();
}

async fn untimed_keyframe_held_for_reordering(delay: Duration, untimed: Untimed) {
	let Untimed { plain, deep, cut, zero } = untimed;
	let mut rig = untimed_high().await;
	if zero {
		rig.offset = 0;
	}
	let mut deep = deep.then(|| {
		let track = rig
			._broadcast
			.create_track(
				rig._broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let mut snapshot = rig._catalog.modify(None).unwrap();
		let mut cfg = snapshot.video.renditions.values().next().unwrap().clone();
		cfg.coded_width = Some(640);
		cfg.coded_height = Some(360);
		snapshot.video.renditions.insert(track.name().to_string(), cfg);
		drop(snapshot);
		Producer::new(track, HangWire::legacy(crate::container::Kind::Video))
	});
	// A Baseline rendition beside it, presenting the same pictures in order.
	let mut baseline = plain.then(|| {
		let track = rig
			._broadcast
			.create_track(
				rig._broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
		rig._catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
		Producer::new(track, HangWire::legacy(crate::container::Kind::Video))
	});
	let mut export = rig.export(delay).await;
	let mut out = Vec::new();
	for tick in 0..TICKS / 2 {
		rig.at(tick * VIDEO_US).await;
		untimed_picture(&mut rig, tick);
		if cut && tick % GOP == GOP - 1 {
			rig.video.cut(None).unwrap();
		}
		if let Some(deep) = &mut deep {
			deep.write(untimed_frame(rig.offset, tick)).unwrap();
		}
		if let Some(baseline) = &mut baseline {
			let keyframe = tick.is_multiple_of(GOP);
			let slice = if keyframe { [0x65u8; 400] } else { [0x41u8; 400] };
			baseline
				.write(Frame {
					timestamp: Timestamp::from_micros(rig.offset + (tick + 1) * VIDEO_US).unwrap(),
					decode: None,
					duration: None,
					payload: length_prefixed(&[&slice]),
					keyframe,
				})
				.unwrap();
		}
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	rig.finish();
	if let Some(baseline) = &mut baseline {
		baseline.finish_in_place().unwrap();
	}
	if let Some(deep) = &mut deep {
		deep.finish_in_place().unwrap();
	}
	out.extend(drain_frames(&mut export).await);

	let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let video = video_pes_timing(&bytes);
	let renditions = 1 + u64::from(plain) + u64::from(deep.is_some());
	assert_eq!(video.len() as u64, renditions * TICKS / 2, "{delay:?}");
	// The renditions interleave, each in its own decode order.
	if renditions == 1 {
		for pair in video.windows(2) {
			assert!(after(pair[1].1, pair[0].1), "{video:?}");
		}
	}
	// A DTS before zero wraps.
	assert!(video.iter().all(|&(pts, dts)| !after(dts, pts)), "{video:?}");
	// The audio from the first keyframe's presentation on.
	let kept = (0..rig.audio_index)
		.filter(|index| index * AUDIO_US >= VIDEO_US)
		.count();
	assert_eq!(
		access_units(&out) - video.len(),
		kept,
		"{delay:?}: {} dropped",
		export.dropped()
	);
	// No unit goes out after the clock has passed its decode time: the audio read while the
	// decode clock held the keyframe waits for it rather than carrying the clock past it.
	assert_decodes_after_the_clock(&out);
	if !delay.is_zero() {
		assert_on_time(&out);
	}
}

/// The untimed High video paced at 25 fps, its export woken through each gap between pictures,
/// then silent: the keyframe, read alone before a second picture shows the picture period, waits
/// as long as any reordering spans for the pictures after it rather than falling overdue at once,
/// which would leave the B-frames after it decoding after they present. Once the video goes
/// silent, the pictures its clock still holds go out on the clock's timer, none of them late.
#[tokio::test(start_paused = true)]
async fn paced_untimed_video_keeps_every_picture_through_silence() {
	for delay in [Duration::ZERO, Duration::from_millis(100)] {
		let (mut export, mut video, _keep) = untimed_live(delay).await;
		let start = kio::clock::now();
		let mut bytes = Vec::new();
		const PICTURES: u64 = 2 * GOP;
		for tick in 0..PICTURES {
			video.write(untimed_frame(60_000_000, tick)).unwrap();
			let next = start.saturating_add(Duration::from_micros((tick + 1) * VIDEO_US));
			let _ =
				kio::clock::timeout_at(next, until_pictures(&mut export, &mut bytes, usize::MAX, Duration::MAX)).await;
		}
		// Held at most as long as any reordering spans, past which the clock finds it overdue.
		let silence = crate::container::decode::MAX_REORDER_SPAN + 2 * delay;
		let _ = until_pictures(&mut export, &mut bytes, usize::MAX, silence).await;
		assert_eq!(
			export.buffered(),
			0,
			"{delay:?}: pictures still held through the silence"
		);
		let _finished = video.finish().unwrap();
		for frame in drain_frames(&mut export).await {
			bytes.extend_from_slice(&frame.payload);
		}
		let pictures = video_pes_timing(&bytes);
		assert_eq!(
			pictures.len() as u64,
			PICTURES,
			"{delay:?}: {} dropped",
			export.dropped()
		);
		assert!(
			pictures.iter().all(|&(pts, dts)| !after(dts, pts)),
			"{delay:?}: {pictures:?}"
		);
	}
}

/// An export delay shorter than one picture period (10 ms at 25 fps) must not expire each opening
/// untimed picture before the next can arrive: the decode clock waits long enough to learn their
/// spacing so opening B-frames still decode at or before they present.
#[tokio::test(start_paused = true)]
async fn untimed_video_at_short_delay_learns_picture_spacing() {
	let delay = Duration::from_millis(10);
	let (mut export, mut video, _keep) = untimed_live(delay).await;
	let start = kio::clock::now();
	let mut bytes = Vec::new();
	for tick in 0..GOP {
		video.write(untimed_frame(60_000_000, tick)).unwrap();
		let next = start.saturating_add(Duration::from_micros((tick + 1) * VIDEO_US));
		let _ = kio::clock::timeout_at(next, until_pictures(&mut export, &mut bytes, usize::MAX, Duration::MAX)).await;
	}
	let silence = crate::container::decode::MAX_REORDER_SPAN + 2 * delay;
	let _ = until_pictures(&mut export, &mut bytes, usize::MAX, silence).await;
	assert_eq!(export.buffered(), 0, "pictures still held through the silence");
	let _finished = video.finish().unwrap();
	for frame in drain_frames(&mut export).await {
		bytes.extend_from_slice(&frame.payload);
	}
	let pictures = video_pes_timing(&bytes);
	assert_eq!(pictures.len() as u64, GOP, "{} dropped", export.dropped());
	assert!(pictures.iter().all(|&(pts, dts)| !after(dts, pts)), "{pictures:?}");
}

/// The untimed High video beside audio, its first keyframe alone or two GOPs of it at 25 fps,
/// then silent while the audio runs on for longer than any reordering spans: the pictures its
/// clock still holds go out on the clock's timer, as read when the pictures that would have
/// settled them would have been, so the jitter clock judges none of them late and sees no lag,
/// and the audio around them keeps every frame.
#[tokio::test(start_paused = true)]
async fn untimed_video_going_silent_beside_audio_drops_nothing() {
	for pictures in [1, 2 * GOP] {
		for delay in [Duration::ZERO, Duration::from_millis(100), Duration::from_millis(500)] {
			let mut rig = untimed_high().await;
			let mut export = rig.export(delay).await;
			let mut out = Vec::new();
			for tick in 0..pictures {
				rig.at(tick * VIDEO_US).await;
				untimed_picture(&mut rig, tick);
				out.extend(poll_frames(&mut export));
				rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
			}
			// Three seconds of audio, past the longest any decode clock holds a picture.
			let (silent, until) = (pictures * VIDEO_US, pictures * VIDEO_US + 3_000_000);
			for at in (silent..=until).step_by(AUDIO_US as usize) {
				rig.at(at).await;
				rig.audio_until(at, &mut export, &mut out);
			}
			let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
			let video = video_pes_timing(&bytes);
			let case = format!("{pictures} pictures, {delay:?}");
			assert_eq!(video.len() as u64, pictures, "{case}: {} dropped", export.dropped());
			assert_eq!(export.dropped(), 0, "{case}");
			assert!(video.iter().all(|&(pts, dts)| !after(dts, pts)), "{case}: {video:?}");
		}
	}
}

/// Two exporters that see the same frames arrive with different skew, every frame inside
/// its deadline in both, render the same bytes: one polls after every frame (video ahead
/// of its audio), the other only once each tick's frames have all landed.
#[tokio::test(start_paused = true)]
async fn arrival_order_does_not_change_the_output() {
	let mut rig = Interleave::new().await;
	let delay = Duration::from_millis(500);
	let (mut eager, mut batched) = (rig.export(delay).await, rig.export(delay).await);
	let (mut out_eager, mut out_batched) = (Vec::new(), Vec::new());
	for tick in 0..TICKS / 2 {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		out_eager.extend(poll_frames(&mut eager));
		rig.audio_until(tick * VIDEO_US, &mut eager, &mut out_eager);
		out_batched.extend(poll_frames(&mut batched));
	}
	rig.finish();
	out_eager.extend(drain_frames(&mut eager).await);
	out_batched.extend(drain_frames(&mut batched).await);

	let eager: Vec<u8> = out_eager.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let batched: Vec<u8> = out_batched.iter().flat_map(|f| f.payload.iter().copied()).collect();
	assert!(eager.len() > 100 * 188, "too little output to compare: {}", eager.len());
	assert!(eager == batched, "arrival order changed the rendering");
}

/// Audio that arrives past its deadline is dropped and counted, and everything else still
/// goes out on time.
#[tokio::test(start_paused = true)]
async fn a_late_frame_is_dropped_and_the_rest_keep_their_order() {
	let delay = Duration::from_millis(100);
	let mut rig = Interleave::new().await;
	let mut export = rig.export(delay).await;
	let mut out = Vec::new();
	for tick in 0..TICKS / 2 {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		out.extend(poll_frames(&mut export));
		// Audio stalls for 400ms, then its backlog lands at once.
		if !(20..30).contains(&tick) {
			rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
		}
	}
	rig.finish();
	out.extend(drain_frames(&mut export).await);

	let written = rig.audio_index + TICKS / 2;
	assert!(export.dropped() > 0, "the stalled audio missed its deadline");
	assert_eq!(
		access_units(&out) as u64,
		written - export.dropped(),
		"only the late frames were dropped"
	);
	assert_on_time(&out);
}

/// Audio dropped for leading the first keyframe does not stall the interleave.
#[tokio::test(start_paused = true)]
async fn tune_in_does_not_wait_on_dropped_audio() {
	let delay = Duration::from_millis(500);
	let mut rig = Interleave::new().await;
	let mut export = rig.export(delay).await;
	let mut out = Vec::new();
	rig.audio_until(3 * GOP * VIDEO_US, &mut export, &mut out);
	// Under a delay's worth of the group, read at once: the whole group would leave its
	// keyframe stale, and the audio would wait on the next.
	for tick in GOP..GOP + 6 {
		rig.video(tick);
	}
	out.extend(poll_frames(&mut export));
	// Past the audio's deadline, a delay on from the video's since audio is not sent ahead,
	// and far enough on that a later frame settles its slot.
	tokio::time::advance(2 * delay + Duration::from_micros(4 * VIDEO_US)).await;
	out.extend(poll_frames(&mut export));
	assert!(!out.is_empty(), "the tune-in waited on audio it had dropped");
}

/// A join whose first group the publisher cuts short (moq-dev/moq#5565) starts on it all the
/// same: what arrived of it goes out from its keyframe, ahead of the hole, then the rest is
/// intact. A path narrower than the media cuts every group, so waiting for a whole one might
/// never start the export.
#[tokio::test(start_paused = true)]
async fn a_start_group_cut_short_goes_out() {
	use crate::container::Container as _;

	let delay = Duration::from_secs(1);
	let mut rig = Interleave::new().await;
	let mut export = rig.export(delay).await;
	let track = rig.video.track().clone();
	let wire = HangWire::legacy(crate::container::Kind::Video);
	let picture = |tick: u64| {
		let keyframe = tick.is_multiple_of(GOP);
		let slice = vec![if keyframe { 0x65u8 } else { 0x41 }; 400];
		Frame {
			timestamp: Timestamp::from_micros(tick * VIDEO_US).unwrap(),
			decode: None,
			duration: None,
			payload: length_prefixed(&[&slice]),
			keyframe,
		}
	};
	let mut out = Vec::new();

	// The first group delivers five pictures before the next group lands and the publisher
	// resets it.
	let mut cut = Lazy::new(&track);
	for tick in 0..5 {
		rig.at(tick * VIDEO_US).await;
		wire.write(&mut cut.writer(), &[picture(tick)]).unwrap();
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	let mut group = Lazy::new(&track);
	wire.write(&mut group.writer(), &[picture(GOP)]).unwrap();
	cut.abort();
	for tick in 5..GOP {
		rig.at(tick * VIDEO_US).await;
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	for tick in GOP + 1..4 * GOP {
		rig.at(tick * VIDEO_US).await;
		if tick.is_multiple_of(GOP) {
			group.finish().unwrap();
			group = Lazy::new(&track);
		}
		wire.write(&mut group.writer(), &[picture(tick)]).unwrap();
		out.extend(poll_frames(&mut export));
		rig.audio_until(tick * VIDEO_US, &mut export, &mut out);
	}
	group.finish().unwrap();
	rig.finish();
	out.extend(drain_frames(&mut export).await);

	let ts: Vec<u8> = out.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let (video, audio) = collect_pes_pts(&ts);
	let pts = |tick: u64| tick * VIDEO_US * 90 / 1_000;
	assert_eq!(
		video,
		(0..5).chain(GOP..4 * GOP).map(pts).collect::<Vec<_>>(),
		"the export starts on the cut-off group, then resumes at the next"
	);
	assert!(
		audio.iter().all(|&p| p >= pts(0)),
		"no audio leads the keyframe the export starts at: {audio:?}"
	);
	let stats = export.stats().release;
	assert_eq!(stats.dropped, 0, "nothing that went out lost a frame");
	assert_eq!(stats.gaps, 1, "the cut is counted");
	assert!(export.gapped(), "the release clock never heard of the cut");
	assert_eq!(stats.trimmed, 0, "nothing of the cut-off start is trimmed");
}

/// Audio released while the video's start moves to its next group is dropped ahead of the
/// keyframe, and its track has still sent nothing: audio that then misses its deadline is
/// trimmed with it, not counted as lost from the output.
#[tokio::test(start_paused = true)]
async fn audio_dropped_ahead_of_a_moved_start_is_not_started() {
	let delay = Duration::from_millis(100);
	let mut rig = Interleave::new().await;
	rig.audio_group = 1;
	// Join 160 ms into the first group, older than the delay, so the start moves to the next.
	let join = 4;
	for tick in 0..join {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		while rig.audio_index * AUDIO_US < (tick + 1) * VIDEO_US {
			rig.audio_frame();
		}
	}
	let mut export = open_export(rig.source.clone(), delay).await.unwrap();
	let mut out = Vec::new();
	for tick in join..3 * GOP {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		out.extend(poll_frames(&mut export));
		// The audio flows long enough for some of it to go out and be dropped ahead of the
		// keyframe, then stalls past its deadline.
		if !(6..10).contains(&tick) {
			rig.audio_until((tick + 1) * VIDEO_US, &mut export, &mut out);
		}
	}
	rig.finish();
	out.extend(drain_frames(&mut export).await);

	let ts: Vec<u8> = out.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let (video, audio) = collect_pes_pts(&ts);
	let pts = |tick: u64| tick * VIDEO_US * 90 / 1_000;
	assert_eq!(video.first(), Some(&pts(GOP)), "the export starts at the next group");
	assert!(
		audio.iter().all(|&p| p >= pts(GOP)),
		"no audio leads the keyframe: {audio:?}"
	);
	let stats = export.stats().release;
	assert_eq!(stats.dropped, 0, "nothing was lost from the output");
	assert!(stats.trimmed > 0);
}

/// A joiner's start group older than the delay goes stale at acquisition and is dropped
/// whole, so the video holds nothing until its next keyframe lands. The audio due meanwhile
/// presents after the dropped keyframe but before the next one, and is dropped rather than
/// leading it.
#[tokio::test(start_paused = true)]
async fn a_stale_start_group_holds_the_audio_behind_the_next_keyframe() {
	let delay = Duration::from_millis(100);
	let mut rig = Interleave::new().await;
	// A group per audio frame, so the joiner's audio starts at the live edge, fresher than the
	// video's start group.
	rig.audio_group = 1;
	// Join 160 ms into the first group: older than the delay, with most of it still to come.
	let join = 4;
	for tick in 0..join {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		while rig.audio_index * AUDIO_US < (tick + 1) * VIDEO_US {
			rig.audio_frame();
		}
	}
	let mut export = open_export(rig.source.clone(), delay).await.unwrap();
	let mut out = Vec::new();
	for tick in join..3 * GOP {
		rig.at(tick * VIDEO_US).await;
		rig.video(tick);
		out.extend(poll_frames(&mut export));
		rig.audio_until((tick + 1) * VIDEO_US, &mut export, &mut out);
	}
	rig.finish();
	out.extend(drain_frames(&mut export).await);

	let ts: Vec<u8> = out.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let (video, audio) = collect_pes_pts(&ts);
	let pts = |tick: u64| tick * VIDEO_US * 90 / 1_000;
	assert_eq!(video.first(), Some(&pts(GOP)), "the stale start group is dropped");
	assert!(
		audio.iter().all(|&p| p >= pts(GOP)),
		"no audio leads the keyframe the export starts at: {audio:?}"
	);
	let stats = export.stats().release;
	assert_eq!(stats.dropped, 0, "nothing was lost from the output");
	assert!(stats.trimmed > 0);
}

/// A blocked reader still owes the media it already buffered before catching up the PCR grid.
#[tokio::test(start_paused = true)]
async fn a_blocked_sink_keeps_buffered_audio_ahead_of_its_decode_clock() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	let mut export = open_export(crate::source::announced(&consumer).await, Duration::from_millis(500))
		.await
		.unwrap()
		.with_replay();
	let start = kio::clock::now();
	for ms in (0..200).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut frames = drain_frames(&mut export).await;
	assert_eq!(pes_count(&frames), 10);

	let ms = start.elapsed().as_millis() as u64;
	write_aac(&mut audio, ms);
	frames.extend(poll_frames(&mut export));
	assert_eq!(pes_count(&frames), 10, "the new PES is still buffered");
	let due = export.next_due().expect("the new PES waits in the jitter buffer");
	kio::clock::sleep_until(due.saturating_add(Duration::from_millis(200))).await;
	frames.extend(drain_frames(&mut export).await);
	assert_eq!(pes_count(&frames), 11);
	assert_eq!(assert_on_time(&frames), 11);
}

/// A sink stall leaves arrived media in its source rather than draining it into the jitter buffer.
#[tokio::test(start_paused = true)]
async fn a_backlog_stays_in_the_source_until_due() {
	use crate::container::test_util::{Live, raw_frame};

	for delay in [Duration::ZERO, Duration::from_millis(100)] {
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		let mut live = Live::audio(config);
		let mut export = open_export(live.source().await, delay).await.unwrap();
		let start = kio::clock::now();
		live.track.write(raw_frame(0, b"first", true)).unwrap();
		// A zero-delay slot needs a later frame to prove it is complete.
		live.track.write(raw_frame(40_000, b"warm", false)).unwrap();
		while !export
			.next()
			.await
			.unwrap()
			.unwrap()
			.payload
			.windows(5)
			.any(|part| part == b"first")
		{}
		// Acquiring the first clock advances mock time; the publisher keeps capturing on it.
		let base = 40_000 + start.elapsed().as_micros() as u64;
		for index in 1..=50 {
			tokio::time::advance(Duration::from_millis(20)).await;
			live.track
				.write(raw_frame(base + index * 20_000, b"backlog", false))
				.unwrap();
		}
		// Settle the final zero-delay slot while the publication stays live.
		live.track.write(raw_frame(base + 1_040_000, b"tail", false)).unwrap();
		// Keep the sink stalled until every backlog frame has reached its deadline: the delay past
		// its media time, which runs the warm frame's 40 ms ahead of its arrival.
		tokio::time::advance(delay + Duration::from_millis(40)).await;
		let mut frames = 0;
		while frames < 50 {
			let frame = kio::clock::timeout(DRAIN, export.next())
				.await
				.unwrap_or_else(|_| {
					panic!(
						"{delay:?}: {frames}/50 frames released, {} buffered, {} dropped",
						export.buffered(),
						export.dropped()
					)
				})
				.unwrap()
				.unwrap();
			frames += frame.payload.windows(7).filter(|part| *part == b"backlog").count();
			assert!(
				export.buffered() <= 1,
				"{delay:?}: {} frames buffered",
				export.buffered()
			);
		}
		assert_eq!(frames, 50);
		assert_eq!(export.dropped(), 0, "the sink's stall does not make arrived media late");
	}
}

/// Video whose PTS stops advancing past the reorder lookahead in an open group: the export
/// holds no more than what arrives within the lookahead and the delay. Flat PTS waits the
/// SPS's depth in time; PTS running backward reads as reordering up to the deepest supported.
#[tokio::test(start_paused = true)]
async fn stalled_presentation_time_keeps_the_export_bounded() {
	use crate::container::test_util::{Live, sps_frame};

	let step = Duration::from_millis(20);
	let delay = Duration::from_millis(100);
	let declared = Duration::from_millis(160);
	let deepest = Duration::from_secs(2);
	let flat: fn(u64) -> u64 = |_| 10_000_000;
	let backward: fn(u64) -> u64 = |index| 10_000_000 - index * 10_000;
	for (name, pts, lookahead) in [("flat", flat, declared), ("backward", backward, deepest)] {
		let mut live = Live::avc3();
		let mut export = open_export(live.source().await, delay).await.unwrap();
		live.track.write(sps_frame(SPS_PYRAMID, pts(0), true)).unwrap();
		let mut most = 0;
		for index in 1..500 {
			tokio::time::advance(step).await;
			live.track.write(sps_frame(SPS_PYRAMID, pts(index), false)).unwrap();
			poll_frames(&mut export);
			most = most.max(export.buffered());
		}
		// What arrived within the wait, the frame just read, and one due to go out.
		let bound = ((lookahead + delay).as_millis() / step.as_millis()) as usize + 2;
		assert!(most <= bound, "{name}: {most} frames buffered, over {bound}");
	}
}

/// Construction-time pacing keeps buffered PES ahead of the decoder clock.
#[tokio::test(start_paused = true)]
async fn fixed_delay_keeps_buffered_pes_ahead_of_the_clock() {
	let origin = crate::source::produce_origin();
	let (live, mut catalog) = publish_live::<()>(&origin, Default::default());
	let mut audio = aac_rendition(&mut live.broadcast().clone(), &mut catalog, "a.aac");
	let mut export = open_export(crate::source::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap()
		.with_replay();
	for ms in (0..5000).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut all = vec![export.next().await.unwrap().unwrap()];
	assert!(export.buffered() > 1, "several PES remain buffered");

	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	let (frames, end) = drain_to_end(&mut export).await;
	end.unwrap();
	all.extend(frames);
	assert_decodes_after_the_clock(&all);
	// Joining retains the whole delay plus its boundary frame.
	assert_eq!(pes_count(&all), 151);
	assert_skip_discontinuity(&all, 0);
}

/// A frame waiting to go out counts the config record it was read under against the track's byte
/// budget.
#[tokio::test(start_paused = true)]
async fn waiting_frames_are_charged_their_config_records() {
	use crate::container::record_test::{LARGE_SPS, changing_records};
	for reorder in [Some(0), None] {
		let live = changing_records(reorder);
		let mut export = open_export(live.source().await, RECORDING_MAX_AGE)
			.await
			.unwrap()
			.with_replay();
		poll_frames(&mut export);
		// The record and the Annex-B prefix built from it.
		let held = export.buffered() * 2 * LARGE_SPS;
		let budget = crate::jitter::MAX_BYTES;
		assert!(held <= budget + 2 * LARGE_SPS, "{reorder:?}: {held} bytes held");
		assert!(held >= budget / 2, "{reorder:?}: {held} bytes held");
	}
}
