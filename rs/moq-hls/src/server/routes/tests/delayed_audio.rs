//! An audio rendition trailing the rest by seconds, as a translation does (#14621), served beside
//! one at the live edge: each playlist follows its own track, and a player moves between them.

use std::collections::BTreeMap;

use super::*;

/// The segment length [`hls_config`] declares, in milliseconds.
const SEGMENT: u64 = 2_000;
/// Media written at a time: a video frame, and an audio group.
const STEP: u64 = 200;
const VIDEO: &str = "video/video0";
const PRIMARY: &str = "audio/primary";
const SECONDARY: &str = "audio/secondary";

fn legacy(ms: u64, payload: Bytes) -> moq_net::frame::Frame {
	let timestamp = moq_net::Timestamp::from_millis(ms).unwrap();
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
	moq_net::frame::Frame::new(timestamp, buf.freeze())
}

/// One listed segment.
struct Listed {
	uri: String,
	gap: bool,
}

/// What a media playlist lists.
struct Playlist {
	body: String,
	segments: BTreeMap<u64, Listed>,
	/// The init and every part.
	others: Vec<String>,
}

impl Playlist {
	fn parse(body: String) -> Self {
		let sequence = |line: &str| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:")?.parse::<u64>().ok();
		let mut next = body.lines().find_map(sequence).unwrap();
		let mut segments = BTreeMap::new();
		let mut others = Vec::new();
		let mut gap = false;
		for line in body.lines() {
			if line == "#EXT-X-GAP" {
				gap = true;
			} else if line.starts_with("#EXT-X-MAP:") || line.starts_with("#EXT-X-PART:") {
				let (_, uri) = line.split_once("URI=\"").unwrap();
				others.push(uri.split_once('"').unwrap().0.to_string());
			} else if !line.starts_with('#') && !line.is_empty() {
				let uri = line.to_string();
				segments.insert(next, Listed { uri, gap });
				gap = false;
				next += 1;
			}
		}
		Self { body, segments, others }
	}

	fn first(&self) -> u64 {
		*self.segments.keys().next().unwrap()
	}

	fn last(&self) -> u64 {
		*self.segments.keys().last().unwrap()
	}
}

/// A live broadcast whose `secondary` audio carries what `primary` does, `lag` later.
struct Room {
	_origin: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	_catalog: moq_mux::catalog::Producer,
	_server: Server,
	app: axum::Router,
	video: moq_net::track::Producer,
	picture: Option<moq_net::group::Producer>,
	primary: moq_net::track::Producer,
	secondary: moq_net::track::Producer,
	lag: u64,
	/// Where the live edge is.
	now: u64,
	/// What the secondary's publisher sends next, and until when it is stuck.
	sent: u64,
	stuck: u64,
}

impl Room {
	fn new(lag: u64) -> Self {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), hls_config()).unwrap();
		// What container::track_info declares.
		let track = |name: &str| {
			let info = timed().with_max_age(Some(Duration::from_secs(30)));
			broadcast.broadcast().create_track(name, info).unwrap()
		};
		let (video, primary, secondary) = (track("video0"), track("primary"), track("secondary"));
		let audio = |delay| {
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			config.delay = delay;
			config
		};
		let mut config = video_config();
		config.framerate = Some(1_000.0 / STEP as f64);
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.insert("video0".into(), config);
					let renditions = &mut catalog.audio.renditions;
					renditions.insert("primary".into(), audio(None));
					renditions.insert("secondary".into(), audio(Some(Duration::from_millis(lag))));
				},
				None,
			)
			.unwrap();
		let server = Server::spawned(origin.consume(), low_latency());
		Self {
			_origin: origin,
			_broadcast: broadcast,
			_catalog: catalog,
			app: server.router(),
			_server: server,
			video,
			picture: None,
			primary,
			secondary,
			lag,
			now: 0,
			sent: 0,
			stuck: 0,
		}
	}

	/// Publish `length` more milliseconds in real time.
	async fn play(&mut self, length: u64) {
		let end = self.now + length;
		while self.now < end {
			let ms = self.now;
			let frame = vp8_frame(ms * 1_000, ms.is_multiple_of(SEGMENT));
			let picture = legacy(ms, frame.payload);
			if ms.is_multiple_of(SEGMENT) {
				if let Some(open) = self.picture.take() {
					open.finish_at(ms).unwrap();
				}
				self.picture = Some(self.video.append_group(picture).unwrap());
			} else {
				self.picture.as_mut().unwrap().write_frame(picture).unwrap();
			}
			speak(&self.primary, ms);
			while ms >= self.stuck && self.sent + self.lag <= ms {
				speak(&self.secondary, self.sent);
				self.sent += STEP;
			}
			kio::clock::sleep(Duration::from_millis(STEP)).await;
			self.now += STEP;
		}
	}

	async fn fetch(&self, uri: &str) -> (StatusCode, Bytes) {
		let response = oneshot(self.app.clone(), uri).await;
		let status = response.status();
		(
			status,
			axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
		)
	}

	/// `rendition`'s playlist, which is never broken by a gap or a discontinuity.
	async fn playlist(&self, rendition: &str) -> Playlist {
		let (status, body) = self.fetch(&format!("/live/@{AT}/{rendition}/media.m3u8")).await;
		assert_eq!(status, StatusCode::OK, "{rendition} at {} ms: {body:?}", self.now);
		let playlist = Playlist::parse(String::from_utf8(body.to_vec()).unwrap());
		assert!(
			playlist.segments.values().all(|segment| !segment.gap),
			"{}",
			playlist.body
		);
		assert!(!playlist.body.contains("#EXT-X-DISCONTINUITY\n"), "{}", playlist.body);
		playlist
	}

	/// [`playlist`](Self::playlist), having fetched everything it lists.
	async fn served(&self, rendition: &str) -> Playlist {
		let playlist = self.playlist(rendition).await;
		let segments = playlist.segments.values().map(|segment| &segment.uri);
		for uri in segments.chain(&playlist.others) {
			let (status, body) = self.fetch(&format!("/live/@{AT}/{rendition}/{uri}")).await;
			assert_eq!(status, StatusCode::OK, "{rendition} {uri} at {} ms", self.now);
			assert!(!body.is_empty(), "{rendition} {uri} at {} ms", self.now);
		}
		playlist
	}

	/// The media of segment `segment`, which `playlist` lists.
	async fn segment(&self, rendition: &str, playlist: &Playlist, segment: u64) -> Bytes {
		let uri = &playlist.segments[&segment].uri;
		self.fetch(&format!("/live/@{AT}/{rendition}/{uri}")).await.1
	}
}

/// Publish the audio group at `ms`.
fn speak(track: &moq_net::track::Producer, ms: u64) {
	// The media says when it is, so a segment tells what it holds.
	let packet = |ms: u64| legacy(ms, Bytes::from([&[0x78], &ms.to_be_bytes()[..]].concat()));
	let mut group = track.append_group(packet(ms)).unwrap();
	for ms in (ms..ms + STEP).step_by(20).skip(1) {
		group.write_frame(packet(ms)).unwrap();
	}
	group.finish_at(ms + STEP).unwrap();
}

/// The newest whole segment once media up to `edge` arrived.
fn newest(edge: u64) -> u64 {
	edge / SEGMENT - 1
}

/// A player of one audio playlist at a time, playing in real time.
struct Viewer {
	rendition: &'static str,
	/// The segment it needs next.
	next: u64,
	/// How long it waited for a segment.
	stalled: u64,
}

impl Viewer {
	/// Start three target durations behind the end, as RFC 8216 6.3.3 asks.
	async fn join(room: &Room, rendition: &'static str) -> Self {
		let next = room.playlist(rendition).await.last() - 2;
		Self {
			rendition,
			next,
			stalled: 0,
		}
	}

	/// Play `segments` more, each the same media the other rendition would have played.
	async fn play(&mut self, room: &mut Room, segments: u64) {
		for _ in 0..segments {
			let playlist = loop {
				let playlist = room.playlist(self.rendition).await;
				assert!(
					playlist.first() <= self.next,
					"segment {} left {}: {}",
					self.next,
					self.rendition,
					playlist.body
				);
				if playlist.segments.contains_key(&self.next) {
					break playlist;
				}
				assert_eq!(playlist.last() + 1, self.next, "{}", playlist.body);
				room.play(STEP).await;
				self.stalled += STEP;
			};
			let media = room.segment(self.rendition, &playlist, self.next).await;
			let at = (self.next * SEGMENT..(self.next + 1) * SEGMENT).step_by(20);
			for ms in at {
				let packet = ms.to_be_bytes();
				assert!(media.windows(8).any(|window| window == packet), "no {ms} ms");
			}
			self.next += 1;
			room.play(SEGMENT).await;
		}
	}
}

#[tokio::test(start_paused = true)]
async fn each_playlist_follows_its_own_track() {
	for lag in [3_000, 4_000, 5_000] {
		let mut room = Room::new(lag);
		room.play(lag + 5_000).await;
		while room.now < 30_000 {
			for (rendition, edge) in [(VIDEO, room.now), (PRIMARY, room.now), (SECONDARY, room.now - lag)] {
				let playlist = room.served(rendition).await;
				// A segment lists once a frame past its end says so.
				let last = newest(edge - STEP);
				assert_eq!(playlist.last(), last, "{rendition} at {edge} ms: {}", playlist.body);
				// The window holds 16 s before its end.
				assert_eq!(playlist.first(), (last + 1).saturating_sub(8), "{}", playlist.body);
			}
			room.play(2_600).await;
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_player_moves_between_the_renditions_without_missing_a_segment() {
	for lag in [3_000, 5_000] {
		// The move the player pauses for, if any.
		for paused in [None, Some(0), Some(1)] {
			let mut room = Room::new(lag);
			room.play(20_000).await;
			let mut viewer = Viewer::join(&room, PRIMARY).await;
			viewer.play(&mut room, 2).await;
			assert_eq!(viewer.stalled, 0);
			for (index, rendition) in [SECONDARY, PRIMARY, SECONDARY].into_iter().enumerate() {
				viewer.rendition = rendition;
				if paused == Some(index) {
					room.play(4_000).await;
				}
				room.served(rendition).await;
				viewer.play(&mut room, 3).await;
			}
			// It falls behind by what the secondary trails past its buffer, and only once.
			assert!(viewer.stalled <= lag, "{lag} ms late, {paused:?}: {}", viewer.stalled);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_stalled_secondary_resumes_where_it_stopped() {
	let mut room = Room::new(4_000);
	room.play(20_000).await;
	let mut viewer = Viewer::join(&room, SECONDARY).await;
	viewer.play(&mut room, 2).await;
	let before = room.playlist(SECONDARY).await.last();
	room.stuck = room.now + 6_000;
	room.play(5_000).await;
	// Nothing new came, which is no gap, and holds nothing else back.
	assert!(room.served(SECONDARY).await.last() <= before + 1);
	for rendition in [VIDEO, PRIMARY] {
		assert_eq!(
			room.playlist(rendition).await.last(),
			newest(room.now - STEP),
			"{rendition}"
		);
	}
	viewer.play(&mut room, 6).await;
	room.served(SECONDARY).await;
	viewer.rendition = PRIMARY;
	viewer.play(&mut room, 3).await;
	assert_eq!(
		room.playlist(SECONDARY).await.last(),
		newest(room.now - room.lag - STEP)
	);
}
