//! The parts a playlist lists from timing alone are the parts a request cuts.

use std::collections::BTreeMap;

use super::*;

/// The part step of a segment [`INTERVAL`] long.
const STEP: u128 = 500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
	/// Placed by headers, in decode order with B-frames.
	Avc,
	/// Its payloads are read, for its picture size.
	Vp8,
	/// Several samples a frame, each at a time of its own.
	Cmaf,
	/// Placed by headers, often a packet a group.
	Opus,
}

/// A group as its publisher writes it.
#[derive(Clone, Debug)]
struct Group {
	/// Each frame's presentation time in microseconds, in decode order.
	frames: Vec<u64>,
	/// Its GROUP_END in milliseconds, if stated.
	end: Option<u64>,
	/// It marks a pause, holding no media.
	pause: bool,
}

/// A deterministic generator.
struct Rng(u64);

impl Rng {
	fn below(&mut self, below: u64) -> u64 {
		self.0 = (self.0)
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		(self.0 >> 33) % below
	}

	fn one_in(&mut self, odds: u64) -> bool {
		self.below(odds) == 0
	}
}

/// A random stream about 14 seconds long: a cadence with jitter and stalls, groups on and off the
/// grid or far past it, B-frames, and pauses stated by a marker or by the end before them.
fn stream(rng: &mut Rng, codec: Codec) -> Vec<Group> {
	// 1 fps, 25, 30, and 29.97 fps, or 20 ms packets.
	let cadence = match codec {
		Codec::Opus => 20_000,
		_ => [1_000_000, 40_000, 33_333, 33_367][rng.below(4) as usize],
	};
	let count = match codec {
		Codec::Opus => [1, 5, 50][rng.below(3) as usize],
		_ => ([1_000_000, 2_000_000, 2_002_000, 5_300_000][rng.below(4) as usize] / cadence).max(1),
	};
	let reordered = codec == Codec::Avc && rng.one_in(2);
	let jitter = codec != Codec::Opus && rng.one_in(2);
	let ends = rng.one_in(2);

	let mut groups = Vec::new();
	let mut at = 0;
	while at < 14_000_000 {
		let mut frames = Vec::new();
		for index in 0..count {
			if index > 0 && rng.one_in(40) {
				// The encoder stalls.
				at += cadence * (1 + rng.below(30));
			}
			let shift = match jitter && index > 0 {
				true => rng.below(cadence / 4),
				false => 0,
			};
			frames.push(at + shift);
			at += cadence;
		}
		if reordered {
			// Each picture leads the two it is predicted across.
			for run in frames[1..].as_chunks_mut::<3>().0 {
				run.rotate_right(1);
			}
		}
		let newest = frames.iter().max().unwrap() / 1_000;
		// On timing alone, a lone frame needs an end to be no pause.
		let mut end = (ends || count == 1).then_some(at / 1_000);
		let paused = rng.one_in(6);
		if paused && rng.one_in(2) {
			end = Some(newest + 1);
		}
		groups.push(Group {
			frames,
			end,
			pause: false,
		});
		if paused {
			if end != Some(newest + 1) {
				groups.push(Group {
					frames: vec![at],
					end: None,
					pause: true,
				});
			}
			at += 700_000 + rng.below(5_000_000);
		}
	}
	groups
}

/// How far past its first sample a fragment presents each one, in nanoseconds.
fn offsets(fragment: &bytes::Bytes, scale: moq_net::Timescale) -> Vec<u128> {
	use mp4_atom::DecodeMaybe;

	let mut cursor = std::io::Cursor::new(fragment.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		let mp4_atom::Any::Moof(moof) = atom else { continue };
		let mut ticks = 0;
		return (moof.traf[0].trun[0].samples.iter())
			.map(|sample| {
				let at = moq_net::Timestamp::new(ticks, scale).unwrap();
				ticks += u64::from(sample.duration.unwrap());
				at.as_nanos().unwrap()
			})
			.collect();
	}
	panic!("no moof in fragment");
}

/// How many frames each part of a segment from `start` for `duration` holds, and whether it opens
/// on a group, by placing every frame; and how much of the segment is left from the last part's
/// window on.
fn windows(groups: &[Vec<u128>], start: u128, duration: u128) -> (Vec<(usize, bool)>, u128) {
	let mut latest = 0;
	let mut placed = Vec::new();
	for group in groups {
		for (index, at) in group.iter().enumerate() {
			latest = at.saturating_sub(start).max(latest);
			placed.push((latest, index == 0));
		}
	}
	let last = latest.max(duration).saturating_sub(STEP / 16 + 1) / STEP;
	let mut parts: Vec<(u128, usize, bool)> = Vec::new();
	for (at, opens) in placed {
		let window = (at / STEP).min(last);
		match parts.last_mut().filter(|part| part.0 == window) {
			Some(part) => part.1 += 1,
			None => parts.push((window, 1, opens)),
		}
	}
	let left = duration.saturating_sub(parts.last().unwrap().0 * STEP);
	(
		parts.into_iter().map(|(_, frames, opens)| (frames, opens)).collect(),
		left,
	)
}

/// The parts of segment `segment` that `rendition` cuts, one request each, until none answers.
pub(super) async fn cut(rendition: &Arc<Rendition>, tag: &str, segment: u64) -> Vec<bytes::Bytes> {
	let id = segments::Id {
		generation: None,
		tag: tag.to_string(),
		at: segments::At::Sequence(segment),
	};
	let mut parts = Vec::new();
	while let Some((part, _)) = within(rendition.part_with_sources(&id, parts.len())).await.unwrap() {
		parts.push(part);
	}
	parts
}

/// Every segment `rendition` lists has a part for each one cut, which join into the segment.
/// Returns each segment's.
pub(super) async fn listed_as_cut(rendition: &Arc<Rendition>, context: &str) -> BTreeMap<u64, Vec<bytes::Bytes>> {
	let mut segments = BTreeMap::new();
	for row in rendition.rows() {
		let context = format!("{context}: segment {}", row.segment);
		if row.stop {
			assert!(row.parts.is_empty(), "{context}: a gap lists no part");
			continue;
		}
		let cut = cut(rendition, &row.tag, row.segment).await;
		assert_eq!(row.parts.len(), cut.len(), "{context}: parts listed and cut");
		let whole = rendition.numbered(&row.tag, row.segment).await.unwrap();
		assert_eq!(whole.as_deref(), Some(&*cut.concat()), "{context}: its parts joined");
		segments.insert(row.segment, cut);
	}
	segments
}

/// Returns how many parts were listed while their segment was open.
async fn listed_windows_are_cut_parts(seed: u64, codec: Codec) -> usize {
	let context = format!("seed {seed}, {codec:?}");
	let mut rng = Rng(seed);
	let groups = stream(&mut rng, codec);
	let kind = match codec {
		Codec::Opus => Kind::Audio,
		_ => Kind::Video,
	};

	let mut test = Groups::with(&[], &[]);
	let muxer = moq_mux::container::fmp4::Muxer::video(&video_config()).unwrap();
	let mut video = match codec {
		Codec::Avc => avc::avc1(),
		_ => video_config(),
	};
	if codec == Codec::Cmaf {
		video.container = hang::catalog::Container::Cmaf {
			init: muxer.init().unwrap().unwrap(),
		};
	}
	match kind {
		Kind::Audio => drop(test.catalog.audio.renditions.insert("media".into(), opus())),
		Kind::Video => drop(test.catalog.video.renditions.insert("media".into(), video)),
		Kind::Text => unreachable!("text is not part of the media part-window test"),
	}
	test.sync();
	let track = test.broadcast.create_track("media", timed()).unwrap();
	let early = test.renditions.get(kind, "media").unwrap();

	// What the open segment listed as it grew, and the requests players made for it at once.
	let mut opened: BTreeMap<u64, Vec<playlist::Part>> = BTreeMap::new();
	let mut requests = Vec::new();
	let mut watch = |context: &str| {
		let Some((segment, parts)) = early.open_parts() else {
			return;
		};
		let seen = opened.entry(segment).or_default();
		assert!(
			parts.starts_with(seen),
			"{context}: segment {segment} kept what it listed"
		);
		for index in seen.len()..parts.len() {
			let id = segments::Id {
				generation: None,
				tag: early.tag().to_string(),
				at: segments::At::Sequence(segment),
			};
			let rendition = early.clone();
			let request = tokio::spawn(async move { rendition.part_with_sources(&id, index).await });
			requests.push((segment, index, request));
		}
		*seen = parts;
	};
	// The time each frame presents at, in nanoseconds: the track's milliseconds, which a fragment's
	// samples count from.
	let mut arrivals: BTreeMap<u64, Vec<u128>> = BTreeMap::new();
	for group in &groups {
		let arrivals = arrivals.entry(group.frames[0] / 1_000).or_default();
		let mut open: Option<moq_net::group::Producer> = None;
		// A fragment may hold a frame, a few, or its whole group.
		let run = match codec {
			Codec::Cmaf => [1, 7, usize::MAX][rng.below(3) as usize],
			_ => 1,
		};
		for (index, frames) in group.frames.chunks(run.min(group.frames.len())).enumerate() {
			let samples: Vec<_> = (frames.iter().enumerate())
				.map(|(offset, at)| match kind {
					Kind::Audio => payload_frame(*at, true, &[0xf8, 0xff, 0xfe]),
					Kind::Video if codec == Codec::Avc => {
						let key = index == 0;
						payload_frame(*at, key, if key { &[0, 0, 0, 2, 0x65, 0x88] } else { &[1] })
					}
					Kind::Video => vp8_frame(*at, index + offset == 0),
					Kind::Text => unreachable!("text is not part of the media part-window test"),
				})
				.collect();
			let frame = match codec {
				Codec::Cmaf if !group.pause => {
					let fragment = muxer.fragment(index as u32, &samples, None).unwrap();
					let first = u128::from(frames[0] / 1_000) * 1_000_000;
					arrivals.extend(
						offsets(&fragment, muxer.timescale())
							.iter()
							.map(|offset| first + offset),
					);
					Frame::new(samples[0].timestamp, fragment)
				}
				_ => {
					arrivals.extend(frames.iter().map(|at| u128::from(at / 1_000) * 1_000_000));
					let frame = hang::container::Frame {
						timestamp: samples[0].timestamp,
						payload: match group.pause {
							true => bytes::Bytes::new(),
							false => samples[0].payload.clone(),
						},
					};
					match &mut open {
						Some(open) => frame.write_to(open).unwrap(),
						None => open = Some(create_with(&track, frame)),
					}
					settle().await;
					watch(&context);
					continue;
				}
			};
			match &mut open {
				Some(open) => open.write_frame(frame).unwrap(),
				None => open = Some(track.append_group(frame).unwrap()),
			}
			settle().await;
			watch(&context);
		}
		let open = open.unwrap();
		match group.end {
			Some(end) => open.finish_at(end).unwrap(),
			None => open.finish().unwrap(),
		};
	}
	let _finished = track.finish().unwrap();
	until_finished(&early).await;

	let segments = listed_as_cut(&early, &context).await;
	let mut placed = 0;
	for row in early.rows().iter().filter(|row| !row.stop) {
		let context = format!("{context}: segment {}", row.segment);
		let held: Vec<_> = (row.groups.prefix(usize::MAX).iter())
			.map(|start| {
				let group = groups.iter().find(|group| group.frames[0] / 1_000 == *start).unwrap();
				assert!(!group.pause, "{context}: a pause holds nothing");
				arrivals[start].clone()
			})
			.collect();
		let start = row.pts.as_nanos().unwrap();
		let (want, left) = windows(&held, start, row.duration.as_nanos());
		let got: Vec<_> = (segments[&row.segment].iter().zip(&row.parts))
			.map(|(part, listed)| {
				let samples = sample_durations(part).len();
				(samples, listed.independent && kind == Kind::Video)
			})
			.collect();
		let want: Vec<_> = (want.into_iter())
			.map(|(frames, opens)| (frames, opens && kind == Kind::Video))
			.collect();
		assert_eq!(got, want, "{context}: each frame in its window");
		placed += want.iter().map(|(frames, _)| frames).sum::<usize>();

		let (last, whole) = row.parts.split_last().unwrap();
		let step = Duration::from_nanos_u128(STEP);
		assert!(whole.iter().all(|part| part.duration == step), "{context}");
		// What is left, unless its media outran the segment by a window or stopped one short of it.
		let left = Duration::from_nanos_u128(left);
		let want = match left.is_zero() || left > early.part_target() {
			true => step,
			false => left,
		};
		assert_eq!(last.duration, want, "{context}");
		if kind == Kind::Audio {
			assert!(row.parts.iter().all(|part| part.independent), "{context}");
		}
		if let Some(opened) = opened.get(&row.segment) {
			assert!(
				row.parts.starts_with(opened),
				"{context}: it keeps what it listed while open"
			);
		}
	}
	// The window has slid past what a pause left behind.
	let oldest = early.rows()[0].pts.as_micros().unwrap();
	let media = (groups.iter()).filter(|group| !group.pause && u128::from(group.frames[0]) >= oldest);
	let published: usize = media.map(|group| group.frames.len()).sum();
	assert_eq!(placed, published, "{context}: every frame");

	// Arriving as it plays, or all at once: a part is the same bytes.
	let open = requests.len();
	for (segment, index, request) in requests {
		let (part, _) = within(request).await.unwrap().unwrap().expect("a listed part answers");
		// The window may have slid past it since.
		if let Some(parts) = segments.get(&segment) {
			assert_eq!(part, parts[index], "{context}: segment {segment} part {index}");
		}
	}
	let late = test.join().renditions.get(kind, "media").unwrap();
	until_finished(&late).await;
	let listing = |rendition: &Rendition| -> Vec<_> {
		(rendition.rows().into_iter())
			.map(|row| (row.segment, row.duration, row.parts))
			.collect()
	};
	assert_eq!(listing(&late), listing(&early), "{context}");
	assert_eq!(listed_as_cut(&late, &context).await, segments, "{context}");
	open
}

/// Each seed in turn, some of which must list parts while a segment is open.
async fn sweep(codec: Codec, seeds: u64) {
	let mut open = 0;
	for seed in 0..seeds {
		open += listed_windows_are_cut_parts(seed, codec).await;
	}
	assert!(open > seeds as usize, "{open} parts listed early");
}

#[tokio::test(start_paused = true)]
async fn avc_windows_are_cut_parts() {
	sweep(Codec::Avc, 24).await;
}

#[tokio::test(start_paused = true)]
async fn vp8_windows_are_cut_parts() {
	sweep(Codec::Vp8, 24).await;
}

#[tokio::test(start_paused = true)]
async fn cmaf_windows_are_cut_parts() {
	sweep(Codec::Cmaf, 24).await;
}

#[tokio::test(start_paused = true)]
async fn opus_windows_are_cut_parts() {
	sweep(Codec::Opus, 12).await;
}
