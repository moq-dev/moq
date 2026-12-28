//! Segments cut into parts: served while open, and the same bytes on every edge.

use std::collections::BTreeMap;

use super::*;

/// A segment's parts: each `moof` and the `mdat` after it.
fn split(segment: &[u8]) -> Vec<bytes::Bytes> {
	let mut parts = Vec::new();
	let mut at = 0;
	let mut start = 0;
	while at < segment.len() {
		let size = u32::from_be_bytes(segment[at..at + 4].try_into().unwrap()) as usize;
		let kind = &segment[at + 4..at + 8];
		at += size;
		if kind == b"mdat" {
			parts.push(bytes::Bytes::copy_from_slice(&segment[start..at]));
			start = at;
		}
	}
	assert_eq!(start, segment.len(), "a segment is whole parts");
	parts
}

/// The samples a part holds.
fn samples(part: &[u8]) -> usize {
	sample_durations(&bytes::Bytes::copy_from_slice(part)).len()
}

fn id(rendition: &Rendition, segment: u64) -> segments::Id {
	segments::Id {
		generation: None,
		tag: rendition.tag().to_string(),
		at: segments::At::Sequence(segment),
	}
}

/// Write a delta frame at `ms` into `group`.
fn delta(group: &mut moq_net::group::Producer, ms: u64) {
	let frame = vp8_frame(ms * 1_000, false);
	hang::container::Frame {
		timestamp: frame.timestamp,
		payload: frame.payload,
	}
	.write_to(group)
	.unwrap();
}

/// Wait until `rendition` serves parts of `segment`.
async fn served(rendition: &Arc<Rendition>, segment: u64) -> segments::Parts {
	kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			if let Some(parts) = rendition.parts(&id(rendition, segment)).unwrap() {
				return parts;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the segment is served")
}

// A segment whose start the grid proved serves each part once it is cut, before the segment is
// listed, and its parts back to back are the segment once it is.
#[tokio::test(start_paused = true)]
async fn an_open_segment_serves_its_parts_before_it_is_listed() {
	let test = Groups::with(&["video0"], &[]);
	let rendition = test.rendition("video0");
	let mut video = test.publish("video0");
	// Five frames a second, so 600 ms parts: the step is 500 ms.
	video.group(0, 10);
	let mut open = video.open(2_000);
	let mut parts = served(&rendition, 1).await;
	for ms in [2_200, 2_400] {
		delta(&mut open, ms);
	}
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(
		parts.poll_next(&kio::Waiter::noop()).is_pending(),
		"the frame at 2.4s waits for the frame after it to time it"
	);
	delta(&mut open, 2_600);
	let first = kio::clock::timeout(Duration::from_secs(1), parts.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(samples(&first.bytes), 3, "2.0, 2.2, and 2.4");
	assert!(first.independent);
	assert_eq!(first.duration, Duration::from_millis(600));
	assert_eq!(
		rendition.rows().iter().map(|row| row.segment).collect::<Vec<_>>(),
		[0],
		"served before it is listed"
	);

	for ms in [2_800, 3_000, 3_200, 3_400, 3_600, 3_800] {
		delta(&mut open, ms);
	}
	open.finish().unwrap();
	video.gop(2);
	let mut cut = vec![first.bytes];
	while let Some(part) = parts.next().await.unwrap() {
		cut.push(part.bytes);
	}
	let durations: Vec<_> = cut.iter().map(|part| sample_durations(part).len()).collect();
	assert_eq!(durations, [3, 2, 3, 2]);
	let whole = rendition.segment(&id(&rendition, 1)).await.unwrap().expect("listed");
	assert_eq!(split(&whole), cut, "the listed segment is the parts it served");
}

// An edge joining mid-segment may have missed a group of that segment another edge saw, even
// when the first group it sees starts within the slack after the line, so it serves none of it;
// the next segment's line it sees.
#[tokio::test(start_paused = true)]
async fn a_segment_joined_past_its_line_serves_no_parts() {
	let warm = Groups::with(&["video0"], &[]);
	// The same media as an edge subscribing after the group at 2s sees it.
	let cold = Groups::with(&["video0"], &[]);
	let mut feeds = [warm.publish("video0"), cold.publish("video0")].map(|gops| Feed { gops, group: None });
	feeds[0].keyframe(0);
	feeds[0].keyframe(2_000);
	feeds.iter_mut().for_each(|feed| feed.keyframe(2_060));
	for ms in (2_100..=3_000).step_by(100) {
		feeds.iter_mut().for_each(|feed| feed.delta(ms));
	}
	let rendition = warm.rendition("video0");
	let mut parts = served(&rendition, 1).await;
	assert!(
		parts.next().await.unwrap().is_some(),
		"every group of segment 1 is known here"
	);
	let rendition = cold.rendition("video0");
	kio::clock::sleep(Duration::from_millis(200)).await;
	assert_eq!(rendition.rows().len(), 0);
	assert_eq!(rendition.open_segment(), None, "segment 1 isn't whole here");
	assert!(rendition.parts(&id(&rendition, 1)).unwrap().is_none());
	feeds.iter_mut().for_each(|feed| feed.keyframe(4_000));
	feeds.iter_mut().for_each(|feed| feed.delta(4_100));
	served(&rendition, 2).await;
	assert!(rendition.parts(&id(&rendition, 1)).unwrap().is_none(), "nor listed");
}

/// A deterministic generator for the property tests.
struct Lcg(u64);

impl Lcg {
	fn next(&mut self, below: u64) -> u64 {
		self.0 = self
			.0
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		(self.0 >> 33) % below
	}
}

/// What an edge read of each segment: its parts, read while it was open or once listed, or
/// `None` once it was unavailable.
type Cuts = BTreeMap<u64, Option<Vec<bytes::Bytes>>>;

/// Read every segment `rendition` serves, in order, as each opens, until it ends, checking each
/// against the listed segment; and how many it read while open.
async fn follow(rendition: Arc<Rendition>) -> (Cuts, usize) {
	follow_from(rendition, None).await
}

/// Follow only segments at or after `floor`, as a late edge starts at its current segment rather
/// than replaying rows that predate its join.
async fn follow_from(rendition: Arc<Rendition>, floor: Option<u64>) -> (Cuts, usize) {
	let mut cuts = Cuts::new();
	let mut open = 0;
	let mut next = None;
	loop {
		let listed: Vec<_> = rendition.rows().iter().map(|row| row.segment).collect();
		let start = *next.get_or_insert_with(|| {
			listed
				.iter()
				.copied()
				.find(|segment| floor.is_none_or(|floor| *segment >= floor))
				.or_else(|| {
					rendition
						.open_segment()
						.filter(|segment| floor.is_none_or(|floor| *segment >= floor))
				})
		});
		let Some(segment) = start else {
			kio::clock::sleep(Duration::from_millis(5)).await;
			next = None;
			continue;
		};
		match rendition.parts(&id(&rendition, segment)).unwrap() {
			Some(mut parts) => {
				open += usize::from(!listed.contains(&segment));
				let mut cut = Vec::new();
				let read = loop {
					match parts.next().await {
						Ok(Some(part)) => cut.push(part.bytes),
						Ok(None) => break Some(cut),
						Err(crate::Error::SegmentUnavailable { .. }) => break None,
						Err(err) => panic!("{err}"),
					}
				};
				// Fetched again whole, it is the parts read.
				let whole = rendition.segment(&id(&rendition, segment)).await.unwrap();
				assert_eq!(whole.map(|whole| split(&whole)), read, "segment {segment} whole");
				cuts.insert(segment, read);
				next = Some(Some(segment + 1));
			}
			None if listed.last().is_some_and(|last| *last > segment)
				|| rendition.open_segment().is_some_and(|open| open > segment) =>
			{
				next = Some(Some(segment + 1));
			}
			None if rendition.snapshot().finished => return (cuts, open),
			None => kio::clock::sleep(Duration::from_millis(5)).await,
		}
	}
}

/// One track's media as a schedule writes it, group by group.
struct Feed {
	gops: Gops,
	group: Option<moq_net::group::Producer>,
}

impl Feed {
	fn keyframe(&mut self, ms: u64) {
		if let Some(group) = self.group.take() {
			group.finish().unwrap();
		}
		self.group = Some(self.gops.open(ms));
	}

	fn delta(&mut self, ms: u64) {
		// A cold edge's track starts at the first keyframe after it joined.
		if let Some(group) = self.group.as_mut() {
			delta(group, ms);
		}
	}

	fn pause(&mut self) {
		if let Some(group) = self.group.take() {
			group.finish().unwrap();
		}
	}
}

/// Publish a random schedule: a frame rate, GOPs on or off the grid, dropped frames, and a
/// pause. A warm edge joins over the same track, which keeps its history, and a cold one over a
/// track starting at the first keyframe after it joined, as an edge subscribing at the live
/// edge mid-segment sees it.
async fn schedule(seed: u64) {
	let mut rng = Lcg(seed);
	let fps = [5, 24, 30, 60][rng.next(4) as usize];
	let spacing = 1_000 / fps;
	// Groups closer than the slack, so an edge may join between two in one slot's slack.
	let gop = [100, 1_000, 2_000, 2_002, 3_000][rng.next(5) as usize];
	// On a line, within the slack after it, or past it.
	let offset = [0, 30, 300, 1_100][rng.next(4) as usize];
	let pause = (2 + rng.next(6)) * 1_000;
	let join = 1_000 + rng.next(12_000);
	let context = format!("seed {seed}: {fps} fps, {gop} ms GOPs {offset} ms off the grid, joined at {join} ms");

	let early = Groups::with(&["video0"], &[]);
	let cold = Groups::with(&["video0"], &[]);
	let mut feeds = [early.publish("video0"), cold.publish("video0")].map(|gops| Feed { gops, group: None });
	let mut edges = vec![tokio::spawn(follow(early.rendition("video0")))];
	let mut warm = None;
	let mut ms = offset;
	let mut group_start = None;
	let paused = 8_000 + offset;
	while ms < paused + pause + 8_000 {
		if ms >= paused && ms < paused + pause {
			// The content stops, and resumes with a keyframe.
			feeds.iter_mut().for_each(Feed::pause);
			ms = paused + pause;
			group_start = None;
		}
		if warm.is_none() && ms >= join {
			let edge = early.join();
			edges.push(tokio::spawn(follow_from(edge.rendition("video0"), Some(ms / 2_000))));
			edges.push(tokio::spawn(follow_from(cold.rendition("video0"), Some(ms / 2_000))));
			warm = Some(edge);
		}
		let joined = usize::from(warm.is_some()) + 1;
		if group_start.is_none_or(|start| ms >= start + gop) {
			feeds[..joined].iter_mut().for_each(|feed| feed.keyframe(ms));
			group_start = Some(ms);
		} else if rng.next(10) != 0 {
			feeds[..joined].iter_mut().for_each(|feed| feed.delta(ms));
		}
		kio::clock::sleep(Duration::from_millis(spacing)).await;
		ms += spacing;
	}
	for feed in &mut feeds {
		feed.pause();
		feed.gops.finish();
	}

	let mut cuts = Vec::new();
	for edge in edges {
		let joined = kio::clock::timeout(Duration::from_secs(30), edge).await;
		cuts.push(joined.unwrap().unwrap_or_else(|err| panic!("{context}: {err}")));
	}
	assert!(cuts[0].1 > 0, "{context}: the first edge read open segments");
	let mut compared = 0;
	for (other, _) in &cuts[1..] {
		for (segment, parts) in other {
			let Some(parts) = parts else { continue };
			let Some(Some(first)) = cuts[0].0.get(segment) else {
				panic!("{context}: segment {segment} served only on a later edge");
			};
			assert_eq!(
				parts,
				first,
				"{context}: segment {segment}, other {:?}, first {:?}",
				parts.iter().map(|part| (part.len(), samples(part))).collect::<Vec<_>>(),
				first.iter().map(|part| (part.len(), samples(part))).collect::<Vec<_>>(),
			);
			compared += 1;
		}
	}
	assert!(compared > 0, "{context}: the edges shared no segment");
}

// Edges joining at any point, mid-segment past its line, across off-grid GOPs and a pause, cut
// every segment they serve into the same parts, whether they read it while open or once listed.
#[tokio::test(start_paused = true)]
async fn edges_cut_the_same_parts_whenever_they_join() {
	for seed in 0..16 {
		schedule(seed).await;
	}
}

// An untimed copy over moq-lite-06, a timed one over moq-lite-07, and the origin's own track cut
// the same parts.
#[tokio::test(start_paused = true)]
async fn protocols_cut_the_same_parts() {
	let origin = produce_origin();
	let relays = ["moq-lite-06", "moq-lite-07"].map(|version| (version, produce_origin()));
	let mut sessions = Vec::new();
	for (version, relay) in &relays {
		sessions.push(relay_publisher(&origin, relay, version).await);
	}
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
	catalog
		.mutate(
			|catalog| {
				catalog.video.renditions.insert("video0".into(), video_config());
			},
			None,
		)
		.unwrap();
	let video = broadcast.broadcast().create_track("video0", timed()).unwrap();
	let mut renditions = Vec::new();
	let mut broadcasters = Vec::new();
	for consuming in [&origin, &relays[0].1, &relays[1].1] {
		let broadcaster = Broadcaster::spawned(crate::resolved(consuming, "live").await, Config::default());
		let Some(renditions::Event::Added(rendition)) = broadcaster.renditions().next().await.unwrap() else {
			panic!("the catalog did not list the rendition");
		};
		renditions.push(rendition);
		broadcasters.push(broadcaster);
	}
	let followers: Vec<_> = renditions
		.iter()
		.map(|rendition| tokio::spawn(follow(rendition.clone())))
		.collect();
	let mut demand = video.demand();
	while !demand.wanted_changed().await.unwrap() {}
	// Every edge subscribes before the media starts.
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Thirty frames a second, a GOP a second, each group keyed by its start in milliseconds.
	for gop in 0..9u64 {
		let start = gop * 1_000;
		let frames = (0..30u64).map(|index| {
			let micros = start * 1_000 + index * 33_333;
			let sample = vp8_frame(micros, index == 0);
			let frame = hang::container::Frame {
				timestamp: sample.timestamp,
				payload: sample.payload,
			};
			let mut bytes = bytes::BytesMut::new();
			frame.encode(&mut bytes).unwrap();
			moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(micros / 1_000).unwrap(), bytes.freeze())
		});
		let mut frames = frames.peekable();
		let mut group = video.append_group(frames.next().unwrap()).unwrap();
		for frame in frames {
			kio::clock::sleep(Duration::from_micros(33_333)).await;
			group.write_frame(frame).unwrap();
		}
		group.finish().unwrap();
		kio::clock::sleep(Duration::from_micros(33_333)).await;
	}
	drop(video.finish().unwrap());
	let mut cuts = Vec::new();
	for follower in followers {
		cuts.push(
			kio::clock::timeout(Duration::from_secs(30), follower)
				.await
				.unwrap()
				.unwrap()
				.0,
		);
	}
	let [local, lite06, lite07] = [&cuts[0], &cuts[1], &cuts[2]];
	assert!(local.values().filter(|parts| parts.is_some()).count() >= 4);
	for (segment, parts) in local {
		assert_eq!(lite07.get(segment), Some(parts), "lite-07 segment {segment}");
		assert_eq!(lite06.get(segment), Some(parts), "lite-06 segment {segment}");
	}
	drop((sessions, broadcasters, catalog));
}

// A recording reads a segment across polls that wait, as a coop budget or a group still on its
// way makes them, and records every part cut before the wait.
#[tokio::test(start_paused = true)]
async fn a_recording_keeps_the_parts_cut_before_a_wait() {
	let test = Groups::with(&[], &["audio0"]);
	let rendition = test.rendition("audio0");
	let mut audio = test.publish("audio0");
	// A 20 ms packet a group: more groups a segment than one poll reads before it yields.
	for ms in (0..=4_000).step_by(20) {
		audio.open(ms).finish_at(ms + 20).unwrap();
	}
	test.listed("audio0", 1).await;
	let mut cursor = rendition.segments();
	let mut polls = 0;
	let recorded = kio::wait(|waiter| {
		polls += 1;
		cursor.poll_next(waiter)
	})
	.await
	.unwrap()
	.unwrap();
	assert!(polls > 1, "the read waits partway");
	let whole = rendition
		.segment(&id(&rendition, recorded.segment))
		.await
		.unwrap()
		.expect("listed");
	assert!(split(&whole).len() > 2, "cut into parts");
	assert_eq!(recorded.media.expect("media"), whole, "every part recorded");
}

// Readers of one listed segment share one cut and one copy of its bytes.
#[tokio::test(start_paused = true)]
async fn whole_readers_share_one_copy() {
	let test = Groups::with(&["video0"], &[]);
	let rendition = test.rendition("video0");
	let mut video = test.publish("video0");
	video.group(0, 10);
	video.gop(1);
	test.listed("video0", 0).await;
	let id = id(&rendition, 0);
	let mut readers = [0; 3].map(|_| rendition.start_segment(&id).unwrap().expect("listed"));
	let mut bodies = Vec::new();
	for reader in &mut readers {
		bodies.push(
			kio::wait(|waiter| reader.poll_whole(waiter))
				.await
				.unwrap()
				.expect("whole"),
		);
	}
	assert_eq!(split(&bodies[0]).len(), 4);
	for body in &bodies[1..] {
		assert_eq!(body.as_ptr(), bodies[0].as_ptr(), "one copy");
		assert_eq!(body, &bodies[0]);
	}
}

/// Write an H.264 picture at `ms`, opening a group on `track` when it is a keyframe.
fn picture(track: &moq_net::track::Producer, group: &mut Option<moq_net::group::Producer>, ms: u64, key: bool) {
	let frame = hang::container::Frame {
		timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
		payload: bytes::Bytes::from_static(if key { &[0, 0, 0, 2, 0x65, 0x88] } else { &[1] }),
	};
	match (key, group.as_mut()) {
		(false, Some(group)) => frame.write_to(group).unwrap(),
		_ => {
			if let Some(group) = group.take() {
				group.finish().unwrap();
			}
			*group = Some(create_with(track, frame));
		}
	}
}

// Reordered video cuts the same parts read a frame at a time as it arrives as read once its
// segment ended: each B-frame waits for the frames that time it, whenever they arrive.
#[tokio::test(start_paused = true)]
async fn reordered_video_cuts_the_same_parts_live_and_after() {
	// An IDR every two seconds, then IBBP at 25 fps in decode order: each P three slots on, its
	// two Bs between.
	let mut schedule = vec![(0, true), (2_000, true)];
	for p in (3..=48).step_by(3) {
		schedule.extend([
			(2_000 + p * 40, false),
			(2_000 + (p - 2) * 40, false),
			(2_000 + (p - 1) * 40, false),
		]);
	}
	schedule.push((4_000, true));
	let [live, after] = [(), ()].map(|_| {
		let mut test = Groups::with(&[], &[]);
		test.catalog.video.renditions.insert("video".into(), avc::avc1());
		test.sync();
		test
	});
	let rendition = live.rendition("video");
	let mut videos = [live.publish("video"), after.publish("video")];
	let mut groups = [None, None];
	let mut early = Vec::new();
	let mut parts = None;
	for &(ms, key) in &schedule {
		for (video, group) in videos.iter().zip(&mut groups) {
			picture(&video.track, group, ms, key);
		}
		// Its second frame says the group is no pause.
		if ms == 2_120 {
			parts = Some(served(&rendition, 1).await);
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
		if let Some(parts) = parts.as_mut()
			&& ms != 4_000
		{
			while let Poll::Ready(part) = parts.poll_next(&kio::Waiter::noop()) {
				early.push(part.unwrap().expect("a part").bytes);
			}
		}
	}
	for (video, group) in videos.iter_mut().zip(&mut groups) {
		group.take().unwrap().finish().unwrap();
		video.finish();
	}
	let mut parts = parts.unwrap();
	let mut cut = early.clone();
	while let Some(part) = parts.next().await.unwrap() {
		cut.push(part.bytes);
	}
	assert!(early.len() > 1, "parts went out while the segment was open");

	let mut parts = served(&after.rendition("video"), 1).await;
	let mut whole = Vec::new();
	while let Some(part) = parts.next().await.unwrap() {
		whole.push(part.bytes);
	}
	assert_eq!(cut, whole);
	assert_eq!(cut.iter().map(|part| samples(part)).sum::<usize>(), 49);
}

// A recording cursor and a parts handle stay unwind-safe, as before segments were cut into parts.
#[test]
fn cursors_stay_unwind_safe() {
	fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	unwind_safe::<segments::Consumer>();
	unwind_safe::<segments::Parts>();
}
