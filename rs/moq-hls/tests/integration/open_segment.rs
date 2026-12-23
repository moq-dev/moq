//! An open LL-HLS segment is read through one upstream subscription, whatever its groups do:
//! asking for each group costs a round trip each, so a playlist falls behind once the round trip
//! outlasts a group.

use std::time::Duration;

use axum::http::StatusCode;
use bytes::Bytes;

use crate::support::*;

/// The segments [`catalog_config`]'s interval cuts, in milliseconds.
const SEGMENT: u64 = 4_000;

/// An Opus packet's length, in milliseconds.
const PACKET: u64 = 20;

/// The payload of the packet at `ms`, unlike any other.
fn payload(ms: u64) -> [u8; 9] {
	let mut payload = [0xf8; 9];
	payload[1..].copy_from_slice(&(ms | 0xabcd << 48).to_be_bytes());
	payload
}

/// A publisher of one audio track whose groups are written by hand.
struct Audio {
	route: moq_net::origin::Route,
	_catalog: moq_mux::catalog::Producer,
	track: moq_net::track::Producer,
}

impl Audio {
	fn new(pair: &Pair) -> Self {
		let route = pair.publisher.route("live", Default::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), catalog_config()).unwrap();
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
		let track = route.broadcast().create_track("audio0", info).unwrap();
		let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		catalog
			.mutate(
				|catalog| {
					catalog.audio.renditions.insert("audio0".into(), config);
				},
				None,
			)
			.unwrap();
		Self {
			route,
			_catalog: catalog,
			track,
		}
	}

	fn packet(ms: u64) -> moq_net::frame::Frame {
		let timestamp = moq_net::Timestamp::from_micros(ms * 1_000).unwrap();
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: Bytes::copy_from_slice(&payload(ms)),
		}
		.encode(&mut buf)
		.unwrap();
		moq_net::frame::Frame::new(timestamp, buf.freeze())
	}

	/// Fill `group`, whose first packet is written, with the packets of `start..end`.
	fn fill(mut group: moq_net::group::Producer, start: u64, end: u64) {
		for ms in (start + PACKET..end).step_by(PACKET as usize) {
			group.write_frame(Self::packet(ms)).unwrap();
		}
		group.finish_at(end * 1_000).unwrap();
	}

	/// Write the group of `start..end` after every other.
	fn append(&self, start: u64, end: u64) {
		Self::fill(self.track.append_group(Self::packet(start)).unwrap(), start, end);
	}

	/// Write the group of `start..end` wherever it falls, as a relay does one that arrives late.
	fn insert(&self, start: u64, end: u64) {
		let group = self.track.requests().create_group(Self::packet(start)).unwrap();
		Self::fill(group, start, end);
	}
}

/// What a player polling the playlist saw.
#[derive(Default)]
struct Watched {
	/// The longest a playlist request took.
	slowest: Duration,
	/// The segments listed, each with how long after its end.
	listed: Vec<(u64, Duration)>,
}

/// Where the player's playlist is, once the master lists it.
async fn playlist_uri(app: &axum::Router) -> String {
	let master = listed(app, "/live/master.m3u8", "audio0/media.m3u8").await;
	let uri = master
		.split(['\n', '"'])
		.find(|uri| uri.ends_with("audio0/media.m3u8"))
		.unwrap();
	format!("/live/{uri}")
}

/// Poll the playlist until it lists segment `last`, timing media from `start`.
async fn watch(app: axum::Router, start: kio::clock::Instant, last: u64) -> Watched {
	let uri = playlist_uri(&app).await;
	let mut watched = Watched::default();
	while watched.listed.last().is_none_or(|(newest, _)| *newest < last) {
		let asked = kio::clock::now();
		let response = get(&app, &uri).await;
		watched.slowest = watched.slowest.max(asked.elapsed());
		for number in numbers(&String::from_utf8_lossy(response.body())) {
			if watched.listed.last().is_none_or(|(newest, _)| *newest < number) {
				let late = start
					.elapsed()
					.saturating_sub(Duration::from_millis((number + 1) * SEGMENT));
				watched.listed.push((number, late));
			}
		}
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	watched
}

/// Stream each open segment whole as the playlist hints at it, as a low-latency player does.
async fn stream(app: axum::Router) {
	let uri = playlist_uri(&app).await;
	let mut newest = String::new();
	loop {
		let playlist = get(&app, &uri).await;
		let playlist = String::from_utf8_lossy(playlist.body()).into_owned();
		let hint = playlist.lines().find_map(|line| {
			line.strip_prefix("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"")?
				.split('"')
				.next()
		});
		match hint {
			Some(hint) if hint != newest => {
				newest = hint.to_string();
				let response = get(&app, &uri.replace("media.m3u8", hint)).await;
				assert_eq!(response.status(), StatusCode::OK, "{hint}");
			}
			_ => kio::clock::sleep(Duration::from_millis(20)).await,
		}
	}
}

/// Publish `segments` segments of `length` ms groups in real time over a link with a round trip
/// of `rtt` ms, watched by one player.
async fn stays_timely(rtt: u64, length: u64) {
	const SEGMENTS: u64 = 5;
	let context = format!("rtt {rtt} ms, groups {length} ms");
	let rtt = Duration::from_millis(rtt);
	let pair = Pair::distant(rtt).await;
	let audio = Audio::new(&pair);
	let app = pair.server().router();
	let start = kio::clock::now();
	let player = tokio::spawn(watch(app.clone(), start, SEGMENTS - 1));
	let streamer = tokio::spawn(stream(app));

	let end = SEGMENTS * SEGMENT + 1_000;
	for ms in (0..end).step_by(length as usize) {
		// A group is written once its media has played out.
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms + length))).await;
		audio.append(ms, ms + length);
	}
	let watched = kio::clock::timeout(TIMEOUT, player).await.expect(&context).unwrap();
	assert!(!streamer.is_finished(), "{context}: the open segments streamed");
	streamer.abort();
	let served = pair.served();

	// The catalog, the timeline, and one subscription a segment, each with room for one more.
	let asked = served.subscriptions_started + served.fetches;
	assert!(
		asked <= 2 * (SEGMENTS + 2),
		"{context}: asked {asked} times for {SEGMENTS} segments"
	);
	// Each cut segment's subscription is gone, leaving the open segment's.
	let active = served.subscriptions_started - served.subscriptions_ended;
	assert!(active <= 4, "{context}: {active} subscriptions still open");

	// The group past the segment, which ends it, takes a trip here. A request may ask for more.
	let trip = rtt * 2 + Duration::from_millis(2 * length);
	assert!(
		watched.slowest <= trip,
		"{context}: a playlist took {:?}",
		watched.slowest
	);
	for (number, late) in &watched.listed {
		assert!(
			*late <= trip + Duration::from_millis(100),
			"{context}: segment {number} listed {late:?} late"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn long_groups_stay_timely() {
	stays_timely(0, 100).await;
}

#[tokio::test(start_paused = true)]
async fn long_groups_stay_timely_over_50ms() {
	stays_timely(50, 100).await;
}

#[tokio::test(start_paused = true)]
async fn long_groups_stay_timely_over_150ms() {
	stays_timely(150, 100).await;
}

#[tokio::test(start_paused = true)]
async fn short_groups_stay_timely() {
	stays_timely(0, 20).await;
}

#[tokio::test(start_paused = true)]
async fn short_groups_stay_timely_over_50ms() {
	stays_timely(50, 20).await;
}

#[tokio::test(start_paused = true)]
async fn short_groups_stay_timely_over_150ms() {
	stays_timely(150, 20).await;
}

/// What befalls the group at [`ODD`], inside the second segment while it is open.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Odd {
	/// It arrives after the two groups that follow it.
	Late,
	/// The publisher pauses instead of writing it.
	Paused,
	/// The publisher drops it.
	Dropped,
}

const ODD: u64 = SEGMENT + 1_000;

/// Whatever happens to one group of an open segment, every segment is listed on time and those
/// around it hold every packet written, in order.
async fn rides_out(odd: Odd) {
	const LENGTH: u64 = 100;
	let pair = Pair::distant(Duration::from_millis(150)).await;
	let audio = Audio::new(&pair);
	// Held, so a missing group may still land.
	let requests = audio.track.requests();
	let app = pair.server().router();
	let start = kio::clock::now();
	let player = tokio::spawn(watch(app.clone(), start, 3));

	for ms in (0..17_000).step_by(LENGTH as usize) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms + LENGTH))).await;
		match (ms, odd) {
			(ODD, Odd::Late | Odd::Paused) => continue,
			(ODD, Odd::Dropped) => requests.drop_groups(ODD * 1_000..(ODD + LENGTH) * 1_000).unwrap(),
			_ => audio.insert(ms, ms + LENGTH),
		}
		if ms == ODD + 2 * LENGTH {
			match odd {
				Odd::Late => audio.insert(ODD, ODD + LENGTH),
				Odd::Paused => requests.skip_groups(ODD * 1_000..(ODD + LENGTH) * 1_000),
				Odd::Dropped => {}
			}
		}
	}
	let watched = kio::clock::timeout(TIMEOUT, player).await.expect("listed").unwrap();
	assert!(
		watched.slowest < Duration::from_secs(1),
		"{odd:?}: {:?}",
		watched.slowest
	);
	for (number, late) in &watched.listed {
		assert!(
			*late < Duration::from_secs(1),
			"{odd:?}: segment {number} {late:?} late"
		);
	}
	let served = pair.served();
	let asked = served.subscriptions_started + served.fetches;
	assert!(asked <= 16, "{odd:?}: asked {asked} times");

	let uri = playlist_uri(&app).await;
	let playlist = String::from_utf8(get(&app, &uri).await.into_body().to_vec()).unwrap();
	// Losing a group breaks its segment, which every edge must list alike, so it is a gap.
	assert_eq!(
		playlist.contains("#EXT-X-GAP"),
		odd == Odd::Dropped,
		"{odd:?}: {playlist}"
	);
	// Only what follows the loss is read back: moq-net no longer serves what precedes it.
	let first = if odd == Odd::Dropped { ODD / SEGMENT + 1 } else { 0 };
	for number in first..4 {
		let response = get(&app, &uri.replace("media.m3u8", &segment(&playlist, number))).await;
		assert_eq!(response.status(), StatusCode::OK, "{odd:?}: segment {number}");
		let mut at = 0;
		for ms in (number * SEGMENT..(number + 1) * SEGMENT).step_by(PACKET as usize) {
			if odd == Odd::Paused && (ODD..ODD + LENGTH).contains(&ms) {
				continue;
			}
			let found = response.body()[at..].windows(9).position(|bytes| bytes == payload(ms));
			at += found.unwrap_or_else(|| panic!("{odd:?}: segment {number} lacks the packet at {ms} ms")) + 9;
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_late_group_keeps_its_place() {
	rides_out(Odd::Late).await;
}

#[tokio::test(start_paused = true)]
async fn a_pause_is_read_past() {
	rides_out(Odd::Paused).await;
}

#[tokio::test(start_paused = true)]
async fn a_dropped_group_does_not_hold_later_segments() {
	rides_out(Odd::Dropped).await;
}

/// A publisher taking the path over mid-segment ends the replaced run's subscription to its open
/// segment, and the new run is listed and served whole.
#[tokio::test(start_paused = true)]
async fn a_takeover_ends_the_open_subscription() {
	let pair = Pair::distant(Duration::from_millis(50)).await;
	let server = pair.server();
	let app = server.router();
	let old = Audio::new(&pair);
	let start = kio::clock::now();
	for ms in (0..6_000).step_by(100) {
		old.append(ms, ms + 100);
	}
	watch(app.clone(), start, 0).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(old.track.subscription().is_some(), "the open segment is followed");
	let old_uri = playlist_uri(&app).await;

	let new = Audio::new(&pair);
	for ms in (0..9_000).step_by(100) {
		new.append(ms, ms + 100);
	}
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	while playlist_uri(&app).await == old_uri {
		assert!(kio::clock::now() < deadline, "the new run never took over");
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	let watched = watch(app.clone(), kio::clock::now(), 1).await;
	assert!(watched.slowest < Duration::from_secs(1), "{:?}", watched.slowest);
	let uri = playlist_uri(&app).await;
	let playlist = listed(&app, &uri, ".1.m4s").await;
	let response = get(&app, &uri.replace("media.m3u8", &segment(&playlist, 1))).await;
	assert_eq!(response.status(), StatusCode::OK);

	// The replaced run drains until idle, and nothing follows its open segment past that.
	let deadline = kio::clock::now().saturating_add(6 * TIMEOUT);
	while old.track.subscription().is_some() {
		assert!(
			kio::clock::now() < deadline,
			"still asked: {:?}",
			old.track.subscription()
		);
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	drop((old.route, new));
}
