use super::*;
use crate::coding::{Decode, Decoder};
use crate::frame::Frame;
use crate::lite::test_transport::{Log, ScriptedSession};
use crate::model::ProduceTest;

const VERSION: Version = Version::Draft18;

/// A relay whose upstream for `room/video` is a copy the test feeds.
struct Relay {
	publisher: Publisher,
	session: ScriptedSession,
	log: Log,
	requests: crate::broadcast::Requests,
	origin: origin::Producer,
}

type Fetching = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>>>>;

impl Relay {
	fn new() -> Self {
		Self::on(VERSION)
	}

	fn on(version: Version) -> Self {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		// Reached through another hop, as a peer's broadcast is: a local one is never parked.
		let mut hops = crate::Hops::new();
		hops.push(crate::Hop::new(2).unwrap()).unwrap();
		let claim = origin
			.forward("room", crate::origin::RouteInfo::new().with_hops(hops))
			.unwrap();
		let broadcast = crate::broadcast::Info::new().produce();
		let requests = broadcast.requests();
		kio::clock::sim::spawn(async move {
			while let Some(request) = claim.requested().await {
				request.serve(&broadcast);
			}
		});
		let session = ScriptedSession::per_stream(vec![Vec::new(); 8]);
		let publisher = Publisher::new(PublisherConfig::test(
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			version,
		));
		Self {
			publisher,
			log: session.log.clone(),
			session,
			requests,
			origin,
		}
	}

	/// FETCH groups `start..=end` whole.
	async fn fetch(&self, start: u64, end: u64) -> Fetching {
		self.through(start, Location { group: end, object: 0 }, ietf::GroupOrder::Ascending)
			.await
	}

	async fn through(&self, start: u64, end: Location, group_order: ietf::GroupOrder) -> Fetching {
		let stream = Stream::open(
			&crate::driver::Transport::new(self.session.clone()),
			self.publisher.version,
		)
		.await
		.unwrap();
		let serving = kio::clock::sim::spawn(self.publisher.clone().run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: RequestId(0x2C),
				subscriber_priority: 128,
				group_order,
				fetch_type: FetchType::Standalone {
					namespace: crate::Path::from_static("room"),
					track: "video".into(),
					start: Location {
						group: start,
						object: 0,
					},
					end,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		));
		Box::pin(async move { serving.await.unwrap() })
	}

	/// Accept the front's request for the track, as a lite-07 copy its upstream feeds.
	async fn upstream(&mut self) -> track::Producer {
		let request = kio::clock::timeout(Duration::from_secs(1), self.requests.requested_track())
			.await
			.expect("the relay asks upstream")
			.unwrap();
		let copy = request
			.request_start(None)
			.stage(crate::track::Info::timed().with_max_age(None));
		copy.received();
		copy.await_edge();
		copy.anchored();
		copy.proven();
		copy.commit()
	}

	/// What was written since `mark`.
	fn wrote(&self, mark: usize) -> String {
		String::from_utf8_lossy(&self.log.writes.lock().unwrap()[mark..]).into_owned()
	}

	fn mark(&self) -> usize {
		self.log.writes.lock().unwrap().len()
	}

	/// The refusal written since `mark`.
	fn refusal(&self, mark: usize) -> Option<String> {
		let wire = self.log.writes.lock().unwrap()[mark..].to_vec();
		let mut r = Decoder::new(&wire, self.publisher.version.into());
		(r.varint().ok()? == ietf::RequestError::ID).then(|| {
			ietf::RequestError::decode(&mut r, self.publisher.version)
				.unwrap()
				.reason_phrase
				.into_owned()
		})
	}
}

/// Open group `key` holding object `{key}-0`.
fn open(track: &track::Producer, key: u64) -> group::Producer {
	let mut group = track.create_empty(group::Info { start: key }).unwrap();
	write(&mut group, 0);
	group
}

fn write(group: &mut group::Producer, object: u64) {
	let payload = format!("<{}-{object}>", group.start).into_bytes();
	group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
}

async fn settle() {
	kio::clock::sleep(Duration::from_millis(10)).await;
}

async fn pending(fetch: &mut Fetching) {
	for _ in 0..4 {
		assert!(
			futures_util::poll!(fetch.as_mut()).is_pending(),
			"the FETCH ended early"
		);
		settle().await;
	}
}

async fn done(fetch: Fetching) {
	kio::clock::timeout(Duration::from_secs(5), fetch)
		.await
		.expect("the FETCH ends")
		.unwrap();
}

/// A range held whole is read off the relay's copy one group at a time, so the relay keeps that
/// copy until the last of them is written, however long a group in the middle takes.
#[kio::test]
async fn a_cached_range_keeps_its_copy_until_written() {
	let mut relay = Relay::new();
	let mark = relay.mark();
	let mut fetch = relay.fetch(0, 3).await;
	let track = relay.upstream().await;
	let mut slow = None;
	for key in 0..=4 {
		let mut group = open(&track, key);
		match key {
			1 => slow = Some(group),
			4 => drop(group),
			_ => {
				write(&mut group, 1);
				group.finish().unwrap();
			}
		}
	}
	pending(&mut fetch).await;
	let mut slow = slow.unwrap();
	write(&mut slow, 1);
	slow.finish().unwrap();
	done(fetch).await;
	let wrote = relay.wrote(mark);
	for object in ["<0-0>", "<0-1>", "<1-0>", "<1-1>", "<2-0>", "<2-1>", "<3-0>", "<3-1>"] {
		assert!(wrote.contains(object), "{object} is missing");
	}
}

/// A relay lets go of a copy nobody reads but keeps the track's info, so a FETCH returning to the
/// track waits for the next copy rather than being judged with none.
#[kio::test]
async fn a_range_waits_for_a_copy_of_an_idle_track() {
	let mut relay = Relay::new();
	let room = relay.origin.consume().request("room", None).await.unwrap();
	let fetch = relay.fetch(0, 1).await;
	let track = relay.upstream().await;
	for key in 0..=1 {
		open(&track, key).finish().unwrap();
	}
	done(fetch).await;
	kio::clock::timeout(Duration::from_secs(1), track.demand().until(|wanted| !wanted))
		.await
		.expect("the copy goes idle")
		.unwrap();
	settle().await;

	// Judged before the relay's own task runs again, as it can be on another thread. The range
	// goes past what the parked copy holds, so only one serving again can answer.
	let reader = room.track("video").unwrap();
	let range = FetchRange {
		start: Location { group: 1, object: 0 },
		end: Location { group: 2, object: 0 },
	};
	let mut prepare = PrepareFetch::new(&reader, range, None, false, 0, false);
	assert!(
		prepare.poll(&kio::Waiter::noop(), &reader).is_pending(),
		"judged with no copy"
	);
	let prepared = kio::clock::timeout(Duration::from_secs(5), async {
		settle().await;
		open(&track, 2).finish().unwrap();
		kio::wait(|waiter| prepare.poll(waiter, &reader)).await
	});
	let prepared = prepared.await.expect("the FETCH is judged");
	assert!(prepared.is_ok_and(|prepared| prepared.last.start == 2));
}

/// The last group is found before it has all arrived. The read that found it is what the upstream
/// is feeding it for, so it lasts until that group is written: an idle copy's upstream subscription
/// is cancelled, which resets the group.
#[kio::test]
async fn a_range_keeps_the_read_bringing_its_last_group() {
	let mut relay = Relay::new();
	let mark = relay.mark();
	let mut fetch = relay.fetch(0, 1).await;
	let track = relay.upstream().await;
	pending(&mut fetch).await;
	assert!(track.subscription().is_some(), "the range is asked of the upstream");
	open(&track, 0).finish().unwrap();
	let mut last = open(&track, 1);
	pending(&mut fetch).await;
	assert!(
		track.subscription().is_some(),
		"the upstream is still sending the last group"
	);
	write(&mut last, 1);
	last.finish().unwrap();
	done(fetch).await;
	let wrote = relay.wrote(mark);
	for object in ["<0-0>", "<1-0>", "<1-1>"] {
		assert!(wrote.contains(object), "{object} is missing");
	}
}

/// The last group is found by asking newest first. Everything below it is written oldest first, so
/// that is how the upstream is asked for it.
#[kio::test]
async fn a_range_is_asked_oldest_first_below_its_last_group() {
	let mut relay = Relay::new();
	let mut fetch = relay.fetch(0, 4).await;
	let track = relay.upstream().await;
	pending(&mut fetch).await;
	let asked = || {
		let ranges = track.subscription().expect("the relay reads its copy").ranges;
		ranges.iter().map(|range| (range.order, range.end)).collect::<Vec<_>>()
	};
	assert_eq!(asked(), [(Order::Descending, Some(4))]);
	open(&track, 4).finish().unwrap();
	pending(&mut fetch).await;
	let asked = asked();
	assert!(
		asked.iter().all(|(order, _)| *order == Order::Ascending),
		"still asked newest first: {asked:?}"
	);
	for key in 0..4 {
		open(&track, key).finish().unwrap();
	}
	done(fetch).await;
}

/// A FETCH of groups the track already passed is left to its fills, so the upstream feeding a live
/// viewer is asked for nothing more, not even once only the last group is still read.
#[kio::test]
async fn a_range_below_a_live_viewer_asks_its_upstream_nothing() {
	let mut relay = Relay::new();
	let room = relay.origin.consume().request("room", None).await.unwrap();
	let viewing = room.track("video").unwrap().subscribe(None);
	let mut track = relay.upstream().await;
	for key in 2..=4 {
		open(&track, key).finish().unwrap();
	}
	let _live = open(&track, 10);
	let largest = track::Position { group: 10, frame: 0 };
	track.set_live(Some(largest), Some(false), Some(10)).unwrap();
	track.report_edge(10);
	track.answer_edge();
	let mut viewer = kio::clock::timeout(Duration::from_secs(1), viewing)
		.await
		.expect("the viewer joins")
		.unwrap();
	let _ = futures_util::poll!(std::pin::pin!(viewer.recv_group()));
	let asked = track.subscription();
	assert!(
		asked.as_ref().is_some_and(|asked| asked.ranges.len() == 1),
		"only the viewer's join"
	);

	let mut fetch = relay.fetch(2, 5).await;
	pending(&mut fetch).await;
	assert_eq!(track.subscription(), asked, "finding the last group asked the upstream");
	let mut last = open(&track, 5);
	pending(&mut fetch).await;
	assert_eq!(track.subscription(), asked, "reading the last group asked the upstream");
	write(&mut last, 1);
	last.finish().unwrap();
	done(fetch).await;
}

/// An upstream relay can answer the range without knowing where the live edge is, and says no more
/// about it, so a FETCH ending at the open group joins the live feed to be told.
#[kio::test]
async fn a_range_asks_for_an_edge_its_upstream_left_unknown() {
	let mut relay = Relay::new();
	let mark = relay.mark();
	let mut fetch = relay.fetch(2, 3).await;
	let mut track = relay.upstream().await;
	pending(&mut fetch).await;
	let live = |track: &track::Producer| {
		let ranges = track.subscription().map(|asked| asked.ranges).unwrap_or_default();
		ranges.iter().any(|range| range.end.is_none())
	};
	assert!(!live(&track), "the range alone asks for history");
	open(&track, 2).finish().unwrap();
	let _last = open(&track, 3);
	track.set_live_ahead(None, None, Some(2)).unwrap();
	pending(&mut fetch).await;
	assert!(live(&track), "nothing asks for the edge {:?}", track.subscription());
	track.report_edge(3);
	track.report_largest(track::Position { group: 3, frame: 0 }, false);
	track.answer_edge();
	done(fetch).await;
	assert_eq!(
		relay.refusal(mark).as_deref(),
		Some("FETCH of a live group must end below its live edge")
	);
	settle().await;
	assert!(!live(&track), "the join outlives its answer");
}

/// What a relay's copy knows of the live edge while the group a FETCH names is its newest.
#[derive(Clone, Copy, Debug)]
enum Edge {
	/// Its upstream has yet to say.
	Unknown,
	/// A later group, still on its way.
	Later,
	/// The group itself.
	Here,
	/// The group itself, which its upstream says only once the FETCH waits on it.
	HereLate,
}

/// Only a group known to be the live edge is refused. Any other one still arriving finishes, so the
/// FETCH waits for it.
#[kio::test]
async fn a_group_is_live_only_once_the_upstream_says_so() {
	for edge in [Edge::Unknown, Edge::Later, Edge::Here, Edge::HereLate] {
		let mut relay = Relay::new();
		let mark = relay.mark();
		let mut fetch = relay.fetch(2, 2).await;
		let track = relay.upstream().await;
		let mut group = open(&track, 2);
		let largest = match edge {
			Edge::Unknown => None,
			Edge::Later => Some(4),
			Edge::Here => Some(2),
			Edge::HereLate => {
				pending(&mut fetch).await;
				Some(2)
			}
		};
		if let Some(group) = largest {
			track.report_edge(group);
			track.report_largest(track::Position { group, frame: 0 }, false);
			track.answer_edge();
		}
		match edge {
			Edge::Unknown | Edge::Later => {
				pending(&mut fetch).await;
				assert_eq!(relay.refusal(mark), None, "{edge:?}");
				write(&mut group, 1);
				group.finish().unwrap();
				done(fetch).await;
				assert!(relay.wrote(mark).contains("<2-1>"), "{edge:?}");
			}
			Edge::Here | Edge::HereLate => {
				done(fetch).await;
				assert_eq!(
					relay.refusal(mark).as_deref(),
					Some("FETCH of a live group must end below its live edge")
				);
			}
		}
	}
}

/// The absence of a key is not a skip. A single outstanding key holds the answer open.
#[kio::test]
async fn sparse_fetch_waits_for_an_outstanding_group() {
	let mut relay = Relay::new();
	let mut fetch = relay.fetch(60_600, 60_799).await;
	let track = relay.upstream().await;
	open(&track, 60_600).finish().unwrap();
	track.skip_groups(60_601..60_700);
	track.skip_groups(60_701..60_800);
	pending(&mut fetch).await;
	open(&track, 60_700).finish().unwrap();
	done(fetch).await;
	assert!(relay.wrote(0).contains("<60700-0>"));
}

#[kio::test]
async fn sparse_fetch_marks_only_a_covered_tail() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		use ietf::GroupOrder::{Ascending, Descending};
		for (start, object, order) in [
			(0, 0, Ascending),
			(7, 0, Ascending),
			(2, 0, Ascending),
			(2, 6, Ascending),
			(7, 0, Descending),
		] {
			let mut relay = Relay::on(version);
			let end = Location { group: 9, object };
			let fetch = relay.through(start, end, order).await;
			let track = relay.upstream().await;
			let keys = match start {
				0 => (0..=7).collect::<Vec<_>>(),
				2 => vec![2, 7],
				_ => vec![7],
			};
			for &key in &keys {
				open(&track, key).finish().unwrap();
			}
			open(&track, 10).finish().unwrap();
			if start == 2 {
				track.skip_groups(3..7);
			}
			track.skip_groups(8..10);
			done(fetch).await;

			let wire = relay.log.writes.lock().unwrap();
			let mut r = Decoder::new(&wire, version.into());
			assert_eq!(r.varint().unwrap(), ietf::FetchOk::id(version));
			let ok = ietf::FetchOk::decode(&mut r, version).unwrap();
			match version {
				Version::Draft18 => assert_eq!(ok.end_location, end),
				// The exclusive bound must still fit a JS safe integer for @moq/net 0.22.3.
				Version::Draft20 | Version::Draft22 => assert_eq!(ok.end_location, Location { group: 7, object: 0 }),
				_ => assert!(ok.largest.is_none()),
			}
			assert_eq!(r.varint().unwrap(), FetchHeader::TYPE);
			FetchHeader::decode(&mut r, version).unwrap();
			let mut prior = None;
			let mut seen = Vec::new();
			let mut skips = Vec::new();
			while !r.is_empty() {
				match ietf::FetchObject::decode(&mut r, version).unwrap() {
					ietf::FetchObject::Object {
						group: Some(group),
						object: Some(0),
						properties,
						..
					} => {
						let key = prior.map_or(group, |prior| prior + 1 + group);
						assert_eq!(r.bytes().unwrap(), format!("<{key}-0>").as_bytes());
						let decoded = super::object::read(&properties.unwrap_or_default().into(), version).unwrap();
						assert_eq!(decoded.group_gap, (start == 2 && key == 7).then_some(4));
						seen.push(key);
						prior = Some(key);
						if version == Version::Draft23 {
							assert_eq!(
								ietf::FetchObject::decode(&mut r, version).unwrap(),
								ietf::FetchObject::EndOfGroup { track: false }
							);
						}
					}
					ietf::FetchObject::EndOfRange { reason, group, object } => {
						assert_eq!(reason, ietf::FetchObject::END_OF_NON_EXISTENT_RANGE);
						let key = if version == Version::Draft23 {
							prior.unwrap() + group
						} else {
							group
						};
						skips.push((key, object));
						prior = Some(key);
					}
					other => panic!("unexpected entry: {other:?}"),
				}
			}
			assert_eq!(seen, keys);
			let mut expected = Vec::new();
			if start == 2 {
				expected.push((6, ietf::FetchObject::WHOLE_GROUP));
			}
			if (version == Version::Draft23 && order == Ascending) || (version == Version::Draft18 && start == 2) {
				expected.push((9, object.checked_sub(1).unwrap_or(ietf::FetchObject::WHOLE_GROUP)));
			}
			assert_eq!(skips, expected, "{version} from {start}");
			assert!(relay.log.closes().is_empty());
		}
	}
}
