//! Playlist delta updates: a player merging them holds exactly what the full playlist lists.

use super::*;

const MEDIA: &str = "video/video0/media.m3u8";
/// What `CAN-SKIP-UNTIL` promises: six target durations of twice the 2 s segment.
const BOUNDARY: Duration = Duration::from_secs(24);
/// Long enough for deltas to skip several segments.
const WINDOW: Duration = Duration::from_secs(40);

/// One listed segment, with every tag that applies to it resolved.
#[derive(Clone, Debug, PartialEq)]
struct Item {
	uri: String,
	map: String,
	duration: Duration,
	gap: bool,
	/// Whether its own `EXT-X-DISCONTINUITY` tag is listed.
	discontinuity: bool,
	/// Its wall clock in milliseconds, stated or derived from the segment before it.
	wall: Option<i64>,
	parts: Vec<String>,
}

/// A parsed media playlist.
#[derive(Clone, Debug, PartialEq)]
struct Playlist {
	/// The tags describing the playlist, in order.
	header: Vec<String>,
	sequence: u64,
	/// How many segments its `EXT-X-SKIP` replaced.
	skipped: usize,
	segments: Vec<Item>,
	/// Everything after the last whole segment: the open one's parts, hint and reports.
	tail: Vec<String>,
}

impl Playlist {
	fn parse(body: &str) -> Self {
		let mut playlist = Self {
			header: Vec::new(),
			sequence: 0,
			skipped: 0,
			segments: Vec::new(),
			tail: Vec::new(),
		};
		let mut map = None;
		let mut wall = None;
		let mut item = Item {
			uri: String::new(),
			map: String::new(),
			duration: Duration::ZERO,
			gap: false,
			discontinuity: false,
			wall: None,
			parts: Vec::new(),
		};
		let blank = item.clone();
		let last = body
			.lines()
			.enumerate()
			.filter_map(|(at, line)| (!line.starts_with('#')).then_some(at))
			.last()
			.expect("a segment");
		for (at, line) in body.lines().enumerate() {
			if at > last {
				playlist.tail.push(line.to_string());
			} else if let Some(count) = line.strip_prefix("#EXT-X-SKIP:SKIPPED-SEGMENTS=") {
				assert_eq!((playlist.skipped, playlist.segments.len()), (0, 0), "{body}");
				assert!(map.is_none(), "a map before the skipped segments: {body}");
				playlist.skipped = count.parse().unwrap();
			} else if let Some(uri) = line.strip_prefix("#EXT-X-MAP:") {
				map = Some(uri.to_string());
			} else if let Some(at) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
				let at = humantime::parse_rfc3339(at).unwrap();
				let at = at.duration_since(std::time::UNIX_EPOCH).unwrap();
				wall = Some(i64::try_from(at.as_millis()).unwrap());
			} else if line == "#EXT-X-DISCONTINUITY" {
				item.discontinuity = true;
			} else if line == "#EXT-X-GAP" {
				item.gap = true;
			} else if line.starts_with("#EXT-X-PART:") {
				item.parts.push(line.to_string());
			} else if let Some(duration) = line.strip_prefix("#EXTINF:") {
				item.duration = Duration::from_secs_f64(duration.trim_end_matches(',').parse().unwrap());
			} else if !line.starts_with('#') {
				item.uri = line.to_string();
				item.map = map.clone().expect("a map before the first segment listed");
				item.wall = wall;
				wall = wall.map(|wall| wall + i64::try_from(item.duration.as_millis()).unwrap());
				playlist.segments.push(std::mem::replace(&mut item, blank.clone()));
			} else {
				if let Some(sequence) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
					playlist.sequence = sequence.parse().unwrap();
				}
				playlist.header.push(line.to_string());
			}
		}
		playlist
	}

	/// What a player holding `self` has once `update` replaces it, RFC 8216bis 6.3.7: the
	/// segments skipped are its own, with every tag it knew them by.
	fn merge(&self, mut update: Self) -> Self {
		let skipped = std::mem::take(&mut update.skipped);
		let first = (update.sequence - self.sequence) as usize;
		let mut segments: Vec<_> = self.segments[first..first + skipped].to_vec();
		for segment in &mut segments {
			// Older than the boundary, so a playlist may no longer list its parts.
			segment.parts.clear();
		}
		segments.append(&mut update.segments);
		Self { segments, ..update }
	}
}

async fn body(app: &axum::Router, query: &str) -> String {
	let response = oneshot(app.clone(), &format!("/live/@{AT}/{MEDIA}?jwt=x{query}")).await;
	assert_eq!(response.status(), StatusCode::OK, "{query}");
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	String::from_utf8(body.to_vec()).unwrap()
}

/// A linear congruential generator, so each seed names one schedule.
struct Lcg(u64);

impl Lcg {
	fn next(&mut self, below: u64) -> u64 {
		self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
		(self.0 >> 33) % below
	}
}

struct Live {
	_origin: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	media: moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
	app: axum::Router,
	large: bool,
}

impl Live {
	fn new() -> Self {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (catalog, _, _track, media) = publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		let export = crate::export::Config {
			window: WINDOW,
			..Default::default()
		};
		let config = crate::server::Config {
			export,
			..low_latency()
		};
		let app = Server::spawned(origin.consume(), config).router();
		Self {
			_origin: origin,
			_broadcast: broadcast,
			catalog,
			media,
			app,
			large: false,
		}
	}

	fn frame(&mut self, ms: u64, keyframe: bool) {
		let mut frame = vp8_frame(ms * 1_000, keyframe);
		if keyframe && self.large {
			let mut payload = frame.payload.to_vec();
			payload[6..8].copy_from_slice(&640u16.to_le_bytes());
			payload[8..10].copy_from_slice(&480u16.to_le_bytes());
			frame.payload = payload.into();
		}
		self.media.write(frame).unwrap();
	}

	/// The next keyframe's picture changes size, in the catalog too: a new init after a
	/// discontinuity.
	fn resize(&mut self) {
		self.large = !self.large;
		let (width, height) = if self.large { (640, 480) } else { (320, 240) };
		self.catalog
			.mutate(
				|catalog| {
					let config = catalog.video.renditions.get_mut("video0").unwrap();
					config.coded_width = Some(width);
					config.coded_height = Some(height);
				},
				None,
			)
			.unwrap();
	}

	/// Two-second GOPs at five frames a second from `from` ms up to `to` ms.
	async fn write(&mut self, from: u64, to: u64) {
		for ms in (from..to).step_by(200) {
			self.frame(ms, ms % 2_000 == 0);
			kio::clock::sleep(Duration::from_millis(200)).await;
		}
	}
}

/// What a run exercised, so a schedule that stops covering a case fails.
#[derive(Debug, Default)]
struct Covered {
	deltas: usize,
	/// Players that merged a delta after the window slid since their last playlist.
	slid: usize,
	gaps: usize,
	discontinuities: usize,
	maps: usize,
	/// Requests answered in full while a discontinuity led the window.
	leading: usize,
}

async fn live(seed: u64, covered: &mut Covered) {
	let mut rng = Lcg(seed);
	let mut live = Live::new();
	// Each player reloads this many 200 ms frames apart, at most half the skip boundary.
	let mut players = [1, 3, 7, 59].map(|every| (every, None::<Playlist>));
	let mut full = None::<Playlist>;
	// A pause ends the content for a while, media time passing as wall time does.
	let mut paused = 0;
	for gop in 0..60 {
		match rng.next(6) {
			_ if paused > 0 => paused -= 1,
			0 if gop > 2 => live.resize(),
			1 if gop > 2 => {
				live.media.discontinuity().unwrap();
				paused = 1 + rng.next(3);
			}
			_ => {}
		}
		for frame in 0..10 {
			if paused == 0 {
				live.frame((gop * 10 + frame) * 200, frame == 0);
			}
			kio::clock::sleep(Duration::from_millis(200)).await;
			// Nothing is listed before the second GOP opens.
			if gop < 2 {
				continue;
			}
			let step = gop * 10 + frame;
			let context = format!("seed {seed} step {step}");
			let listed = body(&live.app, "").await;
			assert!(listed.contains("CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=24,"), "{listed}");
			assert!(!listed.contains("EXT-X-SKIP"), "{listed}");
			let now = Playlist::parse(&listed);
			let update = body(&live.app, "&_HLS_skip=YES").await;
			assert_eq!(body(&live.app, "&_HLS_skip=v2").await, update, "{context}");
			assert!(!update.contains("_HLS_"), "{update}");

			let delta = Playlist::parse(&update);
			let skipped = &now.segments[..delta.skipped];
			let from_end = |at: usize| now.segments[at..].iter().map(|s| s.duration).sum::<Duration>();
			if delta.skipped > 0 {
				covered.deltas += 1;
				covered.gaps += usize::from(skipped.iter().any(|s| s.gap));
				covered.discontinuities += usize::from(skipped.iter().any(|s| s.discontinuity));
				covered.maps += usize::from(skipped.iter().any(|s| s.map != delta.segments[0].map));
				assert!(
					from_end(delta.skipped - 1) > BOUNDARY,
					"{context} skips too much\n{listed}"
				);
				assert!(
					from_end(delta.skipped) <= BOUNDARY,
					"{context} skips too little\n{listed}"
				);
			} else {
				assert_eq!(update, listed, "{context}");
				covered.leading += usize::from(from_end(0) > BOUNDARY);
			}
			assert!(
				skipped.iter().all(|s| s.parts.is_empty()),
				"{context} skips parts\n{listed}"
			);

			for (every, held) in &mut players {
				if step % *every != 0 {
					continue;
				}
				let merged = match held.as_ref() {
					Some(held) => {
						covered.slid += usize::from(delta.skipped > 0 && held.sequence < now.sequence);
						held.merge(delta.clone())
					}
					None => now.clone(),
				};
				assert_eq!(merged, now, "{context} every {every}\n{update}\n{listed}");
				*held = Some(merged);
			}
			full = Some(now);
		}
	}
	assert!(full.unwrap().segments.iter().all(|s| s.wall.is_some()), "a wall clock");
}

// A delta update merged into the player's last playlist is the full playlist, tag for tag, across
// resizes, pauses, and the window sliding.
#[tokio::test(start_paused = true)]
async fn a_merged_delta_is_the_full_playlist() {
	let mut covered = Covered::default();
	for seed in 0..6 {
		live(seed, &mut covered).await;
	}
	let Covered {
		deltas,
		slid,
		gaps,
		discontinuities,
		maps,
		leading,
	} = covered;
	assert!(
		[deltas, slid, gaps, discontinuities, maps, leading]
			.iter()
			.all(|count| *count > 20),
		"{covered:?}"
	);
}

// A held reload answers a delta once its part is cut, and an ended playlist answers in full.
#[tokio::test(start_paused = true)]
async fn a_held_delta_answers_and_an_ended_playlist_is_full() {
	let mut live = Live::new();
	live.write(0, 32_200).await;
	let held = Playlist::parse(&body(&live.app, "").await);
	let next = format!(
		"&_HLS_msn={}&_HLS_part=0&_HLS_skip=YES",
		held.sequence + held.segments.len() as u64 + 1
	);
	let app = live.app.clone();
	let reload = tokio::spawn(async move { body(&app, &next).await });
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!reload.is_finished(), "the part isn't cut yet");
	live.write(32_200, 34_800).await;
	let update = Playlist::parse(&reload.await.unwrap());
	assert!(update.skipped > 0, "{update:?}");
	assert_eq!(update.sequence + (update.skipped + update.segments.len()) as u64, 17);
	assert_eq!(
		held.merge(update.clone()).segments.len(),
		update.skipped + update.segments.len()
	);

	let _finished = live.media.finish().unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	let ended = body(&live.app, "").await;
	assert!(ended.ends_with("#EXT-X-ENDLIST\n"), "{ended}");
	assert!(!ended.contains("CAN-SKIP-UNTIL"), "{ended}");
	assert_eq!(body(&live.app, "&_HLS_skip=YES").await, ended);
	assert_eq!(body(&live.app, "&_HLS_msn=99&_HLS_part=0&_HLS_skip=v2").await, ended);
}
