use super::*;
use crate::frame::Frame;
use crate::{
	Timestamp,
	coding::{Encode as _, Encoder},
	lite::test_transport::ScriptedSession,
	model::ProduceTest,
	util::{TaskSet, Tasks},
};

const VERSION: Version = Version::Draft22;
const ALIAS: u64 = 7;
const REQUEST: RequestId = RequestId(1);
const KEY: u64 = 4;

/// A distinct timestamp per object, so a stitched group's frames can be told apart.
/// The Timestamp property a publisher puts on object `index`, which nothing reads.
fn timestamp(index: usize) -> Timestamp {
	Timestamp::from_micros(1000 + index as u64).expect("in range")
}

/// What a received frame of group `key` is stamped with on a microsecond track.
fn key_time(key: u64) -> Timestamp {
	Timestamp::new(key, Timescale::MICRO).expect("in range")
}

/// A publisher's fill fetch stream: a FETCH_HEADER, then one object per payload
/// numbered from the group's first.
fn fill_stream(key: u64, payloads: &[&[u8]]) -> Vec<u8> {
	fill_stream_for(REQUEST, &[(key, payloads)])
}

/// A joining FETCH stream named by its own request id, possibly spanning groups. The
/// track is timed, so every object carries a Timestamp.
fn fill_stream_for<B: AsRef<[u8]>>(request_id: RequestId, groups: &[(u64, &[B])]) -> Vec<u8> {
	let mut buf = Vec::new();
	crate::coding::Encoder::new(&mut buf, VERSION.into())
		.varint(ietf::FetchHeader::TYPE)
		.unwrap();
	ietf::FetchHeader { request_id }
		.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();

	let mut object_index = 0usize;
	let mut prev_group = None;
	for &(key, payloads) in groups {
		for (index, payload) in payloads.iter().enumerate() {
			let payload = payload.as_ref();
			let mut properties = Vec::new();
			let w = &mut Encoder::new(&mut properties, VERSION.into());
			ietf::encode_object_time(w, timestamp(object_index), Timescale::MICRO).unwrap();
			let properties = Some(properties);

			// The first object of the stream carries the absolute Group ID. From
			// draft-18 on, the first object of a later group carries the ascending
			// Group ID Delta (new = prior + delta + 1), so 7 then 8 is delta 0.
			let first = index == 0;
			let group = match (first, prev_group) {
				(false, _) => None,
				(true, None) => Some(key),
				(true, Some(prev)) => Some(key.checked_sub(prev + 1).expect("ascending groups")),
			};
			ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group,
				object: first.then_some(0),
				priority: first.then_some(0),
				properties,
			}
			.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
			.unwrap();

			crate::coding::Encoder::new(&mut buf, VERSION.into())
				.varint(payload.len() as u64)
				.unwrap();
			buf.extend_from_slice(payload);
			object_index += 1;
		}
		prev_group = Some(key);
	}

	buf.to_vec()
}

/// The subscription's own subgroup stream, starting at `start` because a strict
/// publisher delivers nothing before it: that head is the fill's job. Each object
/// carries the Timestamp of its Object ID.
pub(super) fn tail_stream(key: u64, start: u64, payloads: &[&[u8]]) -> Vec<u8> {
	subgroup_stream(key, start == 0, start, payloads)
}

/// [`tail_stream`], claiming FIRST_OBJECT as `first_object` says.
pub(super) fn subgroup_stream(key: u64, first_object: bool, start: u64, payloads: &[&[u8]]) -> Vec<u8> {
	let mut buf = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: key,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			first_object,
			has_extensions: true,
			..Default::default()
		},
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
	.unwrap();

	for (index, payload) in payloads.iter().enumerate() {
		// The first object's delta is its absolute Object ID; every later one counts
		// the objects skipped, so zero is the next one.
		let delta = match index {
			0 => start,
			_ => 0,
		};
		crate::coding::Encoder::new(&mut buf, VERSION.into())
			.varint(delta)
			.unwrap();
		let mut ext = Vec::new();
		let object = usize::try_from(start).unwrap() + index;
		ietf::encode_object_time(
			&mut Encoder::new(&mut ext, VERSION.into()),
			timestamp(object),
			Timescale::MICRO,
		)
		.unwrap();
		let w = &mut crate::coding::Encoder::new(&mut buf, VERSION.into());
		w.varint(ext.len() as u64).unwrap();
		buf.extend_from_slice(&ext);
		crate::coding::Encoder::new(&mut buf, VERSION.into())
			.varint(payload.len() as u64)
			.unwrap();
		buf.extend_from_slice(payload);
	}

	buf.to_vec()
}

/// A draft-18 subgroup stream whose FIRST_OBJECT bit is independent of the first
/// object's absolute ID. A strict publisher sets the bit exactly when `start` is 0;
/// one that is out of spec can leave it clear and still start there. Each object
/// carries the Timestamp of its Object ID, which the harness's timed track requires.
fn draft18_subgroup(key: u64, first_object: bool, start: u64, payloads: &[&[u8]]) -> Vec<u8> {
	let version = Version::Draft18;
	let mut buf = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: key,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			first_object,
			has_extensions: true,
			..Default::default()
		},
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
	.unwrap();

	for (index, payload) in payloads.iter().enumerate() {
		// The first object's delta is its absolute Object ID; every later one counts
		// the objects skipped, so zero is the next one.
		let delta = match index {
			0 => start,
			_ => 0,
		};
		crate::coding::Encoder::new(&mut buf, version.into())
			.varint(delta)
			.unwrap();
		let mut ext = Vec::new();
		let object = usize::try_from(start).unwrap() + index;
		ietf::encode_object_time(
			&mut Encoder::new(&mut ext, version.into()),
			timestamp(object),
			Timescale::MICRO,
		)
		.unwrap();
		crate::coding::Encoder::new(&mut buf, version.into())
			.varint(ext.len() as u64)
			.unwrap();
		buf.extend_from_slice(&ext);
		crate::coding::Encoder::new(&mut buf, version.into())
			.varint(payload.len() as u64)
			.unwrap();
		buf.extend_from_slice(payload);
	}

	buf
}

/// A reader over the next scripted stream, decoded as draft-18.
async fn read_draft18(session: &ScriptedSession) -> Reader<crate::transport::boxed::RecvStream, Version> {
	let session = session.clone();
	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	Reader::new(crate::transport::boxed::RecvStream::new(recv), Version::Draft18)
}

/// A subscriber holding one draft-22 subscription, as its SUBSCRIBE_OK left it: the
/// alias bound, the timescale declared, and `fill` waiting on its fetch stream.
struct Harness {
	subscriber: Subscriber,
	session: ScriptedSession,
	track: track::Producer,
	fill: kio::Producer<Fill>,
	_tasks: (Tasks, TaskSet),
}

impl Harness {
	fn new(fill: Fill, scripts: Vec<Vec<u8>>) -> Self {
		Self::with_timescale(fill, scripts, Some(Timescale::MICRO))
	}

	/// A subscription whose SUBSCRIBE_OK declared `timescale`, or none for an untimed
	/// track.
	fn with_timescale(fill: Fill, scripts: Vec<Vec<u8>>, timescale: Option<Timescale>) -> Self {
		Self::with_session(fill, ScriptedSession::per_stream_eof(scripts), timescale)
	}

	/// A subscription reading the streams `session` scripts.
	fn with_session(fill: Fill, session: ScriptedSession, timescale: Option<Timescale>) -> Self {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let tasks = TaskSet::new();

		let subscriber = Subscriber::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin,
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer::PeerSetup::default(),
			crate::Hop::new(1).unwrap(),
			None,
			VERSION,
			tasks.0.clone(),
			Default::default(),
		);

		// The subscriber accepts a timed track at microseconds, matching `run_subscribe`.
		let info = accepted_info(
			&ietf::Properties {
				timescale: timescale.map(|_| Timescale::MICRO),
				..Default::default()
			},
			VERSION,
		);
		let track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "video", info);
		let timing = match &fill {
			Fill::Serving(timing) => *timing,
			_ => timescale,
		};
		let fill = kio::Producer::new(fill);

		{
			let mut state = subscriber.state.lock();
			state.subscribes.insert(
				REQUEST,
				TrackState {
					alias: Some(ALIAS),
					timing,
					..TrackState::new(track.clone(), Path::from_static("broadcast"), fill.clone())
				},
			);
			insert_track_alias(&state.aliases, ALIAS, REQUEST).unwrap();
		}

		Self {
			subscriber,
			session,
			track,
			fill,
			_tasks: tasks,
		}
	}

	/// Bind a draft-18 joining FETCH onto this subscription, so `recv_fill` looks
	/// the stream up by the FETCH's own request id.
	fn with_joining(self, fetch_id: RequestId) -> Self {
		{
			let mut state = self.subscriber.state.lock();
			state.fetches.insert(fetch_id, FillRequest::Joining(REQUEST));
			if let Some(track) = state.subscribes.get_mut(&REQUEST) {
				track.fetch_id = Some(fetch_id);
			}
		}
		self
	}

	/// Name `key` as the Largest Group the fill answers, so it owes that group's head.
	fn with_largest(self, key: u64) -> Self {
		self.subscriber
			.state
			.lock()
			.subscribes
			.get_mut(&REQUEST)
			.unwrap()
			.fill_largest = Some(key);
		self
	}

	fn with_update(self, request_id: RequestId) -> Self {
		let mut state = self.subscriber.state.lock();
		state.fetches.insert(request_id, FillRequest::Update(REQUEST));
		state.subscribes.get_mut(&REQUEST).unwrap().fetch_id = Some(request_id);
		drop(state);
		self
	}

	/// Run the next scripted stream through `recv_group` and the dispatcher's handling of
	/// its result, asserting that stream alone was refused with STOP_SENDING.
	async fn dispatch_refused(&self) {
		let mut stream = self.stream().await;
		let res = self.subscriber.clone().recv_group(&mut stream).await;
		let detail = format!("{res:?}");
		super::super::session::stop_on_error(&mut stream, res).expect("the session survives");
		assert_eq!(
			self.session.log.stops().len(),
			1,
			"the stream was not refused: {detail}"
		);
		assert!(self.session.log.closes().is_empty());
	}

	/// A reader over the next scripted stream, standing in for one the peer opened.
	async fn stream(&self) -> Reader<crate::transport::boxed::RecvStream, Version> {
		let session = self.session.clone();
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		Reader::new(crate::transport::boxed::RecvStream::new(recv), VERSION)
	}
}

/// Every frame of the next group, once it finishes.
async fn read_group(subscriber: &mut track::Subscriber) -> (u64, Vec<(Timestamp, Vec<u8>)>) {
	let mut group = subscriber
		.recv_group()
		.await
		.expect("track aborted")
		.expect("track finished");

	let key = group.start;
	let mut frames = Vec::new();
	while let Some(frame) = group.read_frame().await.expect("group aborted") {
		frames.push((frame.timestamp, frame.payload.to_vec()));
	}

	(key, frames)
}

/// Only the stream's end may follow an END_OF_GROUP or END_OF_TRACK status: an object
/// past the final one makes the track malformed, rather than ending it or its group clean.
#[kio::test]
async fn an_object_after_an_end_status_ends_the_track() {
	use futures::FutureExt;

	let header = tail_stream(KEY, 0, &[]).len();
	let object = &tail_stream(KEY, 0, &[b"past"])[header..];
	for (payloads, status) in [
		(&[&b"last"[..]][..], END_OF_GROUP),
		(&[&b"last"[..]][..], END_OF_TRACK),
		// A standalone END_OF_TRACK, which opens no group.
		(&[][..], END_OF_TRACK),
	] {
		let mut bytes = end_marker(tail_stream(KEY, 0, payloads), status);
		bytes.extend_from_slice(object);

		let h = Harness::new(Fill::Done, vec![bytes]);
		let mut stream = h.stream().await;
		let res = h.subscriber.clone().recv_group(&mut stream).await;
		assert!(matches!(res, Err(Error::MalformedTrack)), "{status}: {res:?}");
		assert!(
			matches!(h.track.closed().now_or_never(), Some(Err(Error::MalformedTrack))),
			"{status}"
		);
	}
}

/// The canonical join: the fill carries the objects published before we subscribed and
/// the subscription the ones after, and they land in one group in order.
///
/// The tail is read first, so it has to wait for the head rather than start a group of
/// its own: with newest-first group order the publisher can prioritize the tail's stream
/// ahead of the fill's.
#[kio::test]
async fn a_fill_and_its_tail_stitch_into_one_group() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream(KEY, &[b"head-0", b"head-1"]),
			tail_stream(KEY, 2, &[b"tail-2"]),
		],
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	let mut serve_tail = h.subscriber.clone();
	let mut serve_fill = h.subscriber.clone();
	let (tail, head) = futures::join!(serve_tail.recv_group(&mut tail), serve_fill.recv_fill(&mut fill));
	head.expect("fill");
	tail.expect("tail");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(
		frames,
		vec![
			(key_time(KEY), b"head-0".to_vec()),
			(key_time(KEY + 1), b"head-1".to_vec()),
			(key_time(KEY + 2), b"tail-2".to_vec()),
		]
	);
	assert!(matches!(*h.fill.read(), Fill::Done), "the head was claimed");
}

/// History groups finish at the next group's header; only the newest head waits
/// for the live tail. A gap in group numbering is not a missing object.
#[kio::test]
async fn a_multi_group_fill_finishes_history_before_stitching_the_tail() {
	let history: &[&[u8]] = &[b"history"];
	let head: &[&[u8]] = &[b"head"];
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream_for(REQUEST, &[(KEY - 2, history), (KEY, head)]),
			tail_stream(KEY, 1, &[b"tail"]),
		],
	);
	let mut consumer = h
		.track
		.subscribe(Some(
			track::Subscription::default()
				.ordered(crate::track::Order::Ascending)
				.with_max(None),
		))
		.with_range(..);
	let mut fill = h.stream().await;
	let mut tail = h.stream().await;
	let mut receiving = h.subscriber.clone();
	let mut tailing = h.subscriber.clone();
	let (head, tail) = futures::join!(receiving.recv_fill(&mut fill), tailing.recv_group(&mut tail));
	head.expect("fill");
	tail.expect("tail");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY - 2);
	assert_eq!(frames, vec![(key_time(KEY - 2), b"history".to_vec())]);
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(
		frames,
		vec![(key_time(KEY), b"head".to_vec()), (key_time(KEY + 1), b"tail".to_vec())]
	);
	assert!(matches!(*h.fill.read(), Fill::Done));
}

/// Cancelling an update fill in a partial payload releases its tail without
/// cancelling the live subscription: its next whole group still arrives.
#[kio::test]
async fn cancelling_an_update_fill_does_not_park_the_live_tail() {
	const UPDATE: RequestId = RequestId(99);
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			tail_stream(KEY, 0, &[b"initial"]),
			tail_stream(KEY + 1, 1, &[b"tail"]),
			// Past the tail's object 1, which sits at KEY + 2 on the microsecond track.
			tail_stream(KEY + 3, 0, &[b"next"]),
		],
	)
	.with_update(UPDATE);
	let mut initial = h.stream().await;
	h.subscriber.clone().recv_group(&mut initial).await.unwrap();
	let mut bytes = fill_stream_for(UPDATE, &[(KEY + 1, &[b"unfinished".as_slice()])]);
	bytes.pop();
	let pending = ScriptedSession::new(bytes);
	let (_, recv) = pending.open_bi(Default::default()).await.unwrap();
	let mut stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), VERSION);
	let mut receiving = h.subscriber.clone();
	{
		let mut filling = std::pin::pin!(receiving.recv_fill(&mut stream));
		assert!(futures::poll!(filling.as_mut()).is_pending());
	}
	let mut tail = h.stream().await;
	let result = kio::clock::timeout(Duration::from_secs(1), h.subscriber.clone().recv_group(&mut tail))
		.await
		.expect("cancelled fill left its tail parked");
	result.expect("the live tail still supports passthrough delivery");
	let mut next = h.stream().await;
	h.subscriber.clone().recv_group(&mut next).await.unwrap();
	let mut reader = h.track.subscribe(None);
	let (key, frames) = read_group(&mut reader).await;
	assert_eq!(key, KEY + 3);
	assert_eq!(frames[0].1, b"next");
	assert!(h.session.log.closes().is_empty());
}

/// A tail parked on its head stops holding the end open, so the finished fill does until
/// the head is claimed: otherwise the subscription looks settled between the fill
/// finishing and the tail waking, and ends before the tail is read.
#[kio::test]
async fn an_unclaimed_fill_holds_the_end_open() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream(KEY, &[b"head-0", b"head-1"]),
			tail_stream(KEY, 2, &[b"tail-2"]),
		],
	);
	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	let mut serve_tail = h.subscriber.clone();
	let mut tailing = std::pin::pin!(serve_tail.recv_group(&mut tail));
	assert!(
		futures::poll!(tailing.as_mut()).is_pending(),
		"the tail waits for its head"
	);
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");

	let state = h.subscriber.state.lock().subscribes[&REQUEST].tail.consume();
	let count = state.read().streams();
	let mut settle = Settle::new(&crate::clock::sim(), state);
	let mut settled = std::pin::pin!(kio::wait(|waiter| poll_settled(&mut settle, waiter, &h.fill, count)));
	assert!(
		futures::poll!(settled.as_mut()).is_pending(),
		"the head is still owed to the tail"
	);

	tailing.await.expect("tail");
	settled.await;
}

/// Relay `script` through an untimed track.
///
/// Also relays it through a second relay behind a moq-lite hop with the `ietf`
/// extension, over a connection or a Kixel link, which must not change a byte. Object numbering is relay metadata; plain
/// readers still see consecutive frames.
async fn relay_passthrough(
	script: Vec<u8>,
	ingress: Version,
	egress: Version,
	fetch: Option<(u64, u64)>,
) -> (Vec<u8>, crate::lite::test_transport::Log) {
	let direct = relay_passthrough_via(script.clone(), ingress, egress, fetch, None, None).await;
	for link in [false, true] {
		let hopped = relay_passthrough_via(script.clone(), ingress, egress, fetch, None, Some(link)).await;
		assert_unchanged(&direct, &hopped, egress, &format!("{ingress} -> {egress}, link={link}"));
	}
	direct
}

/// Assert that the hop `case` names answers a `egress` peer with what `direct` does.
fn assert_unchanged(
	direct: &(Vec<u8>, crate::lite::test_transport::Log),
	hopped: &(Vec<u8>, crate::lite::test_transport::Log),
	egress: Version,
	case: &str,
) {
	// The bytes alone would pass a hop that wrote them and then reset the stream.
	assert_eq!(
		hopped.1.resets(),
		direct.1.resets(),
		"{case}: the moq-lite hop changed the resets"
	);
	let fetch_ok = |bytes: &[u8]| {
		let mut decoder = Decoder::new(bytes, egress.into());
		(decoder.varint().ok()? == ietf::FetchOk::id(egress)).then_some(())?;
		let ok = ietf::FetchOk::decode(&mut decoder, egress).ok()?;
		Some((ok, bytes[bytes.len() - decoder.remaining()..].to_vec()))
	};
	// Draft-23 says where the track ends on the fetch stream, after the last object, so
	// that is where the hop's answer may differ: End of Group for End of Track.
	let indicator = |track| {
		let mut bytes = Vec::new();
		ietf::FetchObject::EndOfGroup { track }
			.encode(&mut Encoder::new(&mut bytes, egress.into()), egress)
			.map(|()| bytes)
	};
	if let (Ok(end_of_track), Ok(end_of_group)) = (indicator(true), indicator(false))
		&& direct.0.ends_with(&end_of_track)
		&& hopped.0.ends_with(&end_of_group)
		&& fetch_ok(&direct.0).is_some()
	{
		let cut = |bytes: &[u8], tail: &[u8]| bytes[..bytes.len() - tail.len()].to_vec();
		assert_eq!(
			cut(&hopped.0, &end_of_group),
			cut(&direct.0, &end_of_track),
			"{case}: only End of Track may differ"
		);
		return;
	}
	match (fetch_ok(&direct.0), fetch_ok(&hopped.0)) {
		// A moq-lite FETCH says nothing of the track, so only a subscription tells the
		// second relay that the track ended. Everything else must match.
		(Some((direct_ok, direct_rest)), Some((hopped_ok, hopped_rest)))
			if direct_ok.end_of_track && !hopped_ok.end_of_track =>
		{
			// Without End of Track, the End Location is the requested end rather than the
			// track's, which can only reach further.
			assert!(
				(hopped_ok.end_location.group, hopped_ok.end_location.object)
					>= (direct_ok.end_location.group, direct_ok.end_location.object),
				"{case}"
			);
			assert_eq!(
				hopped_ok,
				ietf::FetchOk {
					end_of_track: false,
					end_location: hopped_ok.end_location,
					..direct_ok
				},
				"{case}: only End of Track and its End Location may differ"
			);
			assert_eq!(hopped_rest, direct_rest, "{case}: the hop changed the objects");
		}
		_ => assert_eq!(
			hopped.0, direct.0,
			"{case}: the moq-lite hop changed the relayed objects"
		),
	}
}

/// Relay `script` through a track the ingress times in `timescale`, which the cache
/// retains on the publisher's grid like [`accepted_info`], via one relay or two joined by a
/// moq-lite `hop`, over a Kixel link or not.
async fn relay_passthrough_via(
	script: Vec<u8>,
	ingress: Version,
	egress: Version,
	fetch: Option<(u64, u64)>,
	timescale: Option<Timescale>,
	hop: Option<bool>,
) -> (Vec<u8>, crate::lite::test_transport::Log) {
	use crate::lite::test_transport::Sent;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.received_track(
			"video",
			accepted_info(
				&ietf::Properties {
					timescale,
					..Default::default()
				},
				ingress,
			),
		)
		.unwrap();
	let mut h = Harness::with_timescale(Fill::Done, vec![script], timescale);
	h.subscriber.version = ingress;
	h.subscriber.state.lock().subscribes.get_mut(&REQUEST).unwrap().producer = Some(track.clone());
	let mut stream = h.stream().await.with_version(ingress);
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	let _track = track.finish().unwrap();
	let (served, _sessions) = match hop {
		Some(link) => {
			let (served, sessions) = crate::lite::ietf::test_hop(&origin, "room", link, [true, true]).await;
			(served, Some(sessions))
		}
		None => (origin, None),
	};

	let downstream = ScriptedSession::per_stream(vec![vec![]]);
	let peer = peer::PeerSetup::default();
	peer.set(peer::Peer::default());
	let publisher = crate::ietf::Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(downstream.clone()),
		served.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer,
		egress,
	);
	let mut body = Vec::new();
	let id = if let Some((start, end)) = fetch {
		let fetch_type = if Filter::is_draft20(egress) {
			ietf::FetchType::Filtered {
				namespace: Path::from_static("room"),
				track: "video".into(),
				filter: Filter::Absolute {
					start: ietf::Location {
						group: KEY,
						object: start,
					},
					end: Some(ietf::EndLocation {
						group: KEY,
						object: Some(end - 1),
					}),
				},
			}
		} else {
			ietf::FetchType::Standalone {
				namespace: Path::from_static("room"),
				track: "video".into(),
				start: ietf::Location {
					group: KEY,
					object: start,
				},
				end: ietf::Location {
					group: KEY,
					object: end,
				},
			}
		};
		ietf::Fetch {
			authorization_token: None,
			request_id: RequestId(3),
			subscriber_priority: 128,
			group_order: ietf::GroupOrder::Ascending,
			fetch_type,
			range_filters: false,
			fill_timeout: false,
			properties_wanted: true,
		}
		.encode_msg(&mut Encoder::new(&mut body, egress.into()), egress)
		.unwrap();
		ietf::Fetch::ID
	} else {
		ietf::Subscribe {
			new_group: None,
			request_id: RequestId(3),
			track_namespace: Path::from_static("room"),
			track_name: "video".into(),
			subscriber_priority: 128,
			group_order: ietf::GroupOrder::Ascending,
			filter: Filter::Unfiltered,
			fill: None,
			properties_wanted: true,
			forward: true,
			rendezvous: false,
			range_filters: false,
			authorization_token: None,
		}
		.encode_msg(&mut Encoder::new(&mut body, egress.into()), egress)
		.unwrap();
		ietf::Subscribe::ID
	};
	let stream = Stream::open(&crate::driver::Transport::new(downstream.clone()), egress)
		.await
		.unwrap();
	kio::wait(publisher.handle_stream(id, ietf::Body(body.into()), stream).unwrap()).await;
	let mut streams = std::collections::BTreeMap::<usize, Vec<u8>>::new();
	for (id, event) in downstream.log.trail() {
		if let Sent::Write(bytes) = event {
			streams.entry(id).or_default().extend(bytes);
		}
	}
	let bytes = if fetch.is_some() {
		streams.into_values().flatten().collect()
	} else {
		streams
			.into_values()
			.find(|bytes| {
				ietf::GroupHeader::decode(&mut Decoder::new(bytes, egress.into()), egress)
					.is_ok_and(|header| header.group_id == KEY)
			})
			.expect("the relay emitted the group")
	};
	(bytes, downstream.log)
}

async fn relay_passthrough_stream(
	script: Vec<u8>,
	ingress: Version,
	egress: Version,
) -> (Vec<u8>, crate::lite::test_transport::Log) {
	relay_passthrough(script, ingress, egress, None).await
}

/// A subscribed moq-transport group crosses two relays joined by a moq-lite hop with the
/// `ietf` extension byte for byte, as it crosses one: its Object IDs, the gaps between
/// them and their marks, its properties, and its END_OF_GROUP status object.
#[kio::test]
async fn passthrough_keeps_gaps_properties_and_the_end_across_two_relays() {
	// Object 9 follows an unmarked gap and carries a property the relay doesn't know.
	let objects: [(u64, &[u8], Option<u64>); 5] = [
		(6, &[0x3e, 6, 0x22, 1], None),
		(7, &[], None),
		(9, &[2, 7, 3, 1, 42], None),
		(10, &[], None),
		(12, &[], Some(super::super::object::END_OF_GROUP)),
	];
	for version in [Version::Draft22, Version::Draft23] {
		for first in [false, true] {
			let script = object_stream(version, first, &objects);
			let (bytes, log) = relay_passthrough_stream(script, version, version).await;
			assert!(log.resets().is_empty());
			let mut decoder = Decoder::new(&bytes, version.into());
			let header = ietf::GroupHeader::decode(&mut decoder, version).unwrap();
			assert_eq!(header.flags.first_object, first, "{version}");
			assert!(header.flags.has_extensions, "{version}: properties were dropped");
			let mut previous = None;
			for (id, properties, status) in objects {
				let delta = previous.map_or(id, |previous: u64| id - previous - 1);
				previous = Some(id);
				assert_eq!(decoder.varint().unwrap(), delta, "{version}: Object {id}");
				assert_eq!(decoder.bytes().unwrap(), properties, "{version}: Object {id}");
				match status {
					Some(status) => {
						assert_eq!(decoder.varint().unwrap(), 0, "{version}: Object {id}");
						assert_eq!(decoder.varint().unwrap(), status, "{version}: Object {id}");
					}
					None => {
						assert_eq!(decoder.varint().unwrap(), 1, "{version}: Object {id}");
						assert_eq!(decoder.slice(1).unwrap(), &[99], "{version}: Object {id}");
					}
				}
			}
			assert!(decoder.is_empty(), "{version}");
		}
	}
}

/// A publisher's Timestamp and Prior Group ID Gap are properties like any other, which
/// reach the next moq-transport peer byte for byte, including across a moq-lite hop that
/// negotiated the `ietf` extension.
#[kio::test]
async fn passthrough_keeps_the_publishers_properties() {
	let version = Version::Draft22;
	// Timestamp 42 (ms), a Prior Group ID Gap of 1, then an unknown property.
	let properties = [0x10, 42, 0x3c - 0x10, 1, 0x70 - 0x3c, 7];
	let script = object_stream(version, true, &[(0, &properties, None)]);
	for hop in [None, Some(false), Some(true)] {
		let (bytes, log) =
			relay_passthrough_via(script.clone(), version, version, None, Some(Timescale::MILLI), hop).await;
		assert!(log.resets().is_empty(), "hop: {hop:?}");
		let mut decoder = Decoder::new(&bytes, version.into());
		ietf::GroupHeader::decode(&mut decoder, version).unwrap();
		assert_eq!(decoder.varint().unwrap(), 0);
		assert_eq!(decoder.bytes().unwrap(), properties, "hop: {hop:?}");
	}
}

/// A Prior Group ID Gap skips the keys just below its group on the track, so a reader
/// moves past them at once. One reaching below key 0 makes the track malformed.
#[kio::test]
async fn a_prior_group_id_gap_skips_the_keys_below() {
	use futures::FutureExt;

	let h = Harness::new(Fill::Done, vec![object_stream(VERSION, true, &[(0, &[0x3c, 2], None)])]);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	let track = h.track.consume();
	assert_eq!(track.skipped_below(KEY), 2);
	assert_eq!(track.skipped_below(KEY - 1), 1);
	assert_eq!(track.skipped_below(KEY - 2), 0, "a gap names only the keys it covers");
	let mut group = track.peek_group(KEY).unwrap();
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.timestamp, key_time(KEY));

	let past = [0x3c, KEY as u8 + 1];
	let h = Harness::new(Fill::Done, vec![object_stream(VERSION, true, &[(0, &past, None)])]);
	let mut stream = h.stream().await;
	let res = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(matches!(res, Err(Error::MalformedTrack)), "{res:?}");

	// A status object may not carry properties, so one refused for them skips nothing.
	let h = Harness::new(
		Fill::Done,
		vec![object_stream(VERSION, true, &[(0, &[0x3c, 2], Some(END_OF_GROUP))])],
	);
	let mut stream = h.stream().await;
	let res = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(res.is_err(), "{res:?}");
	assert_eq!(h.track.consume().skipped_below(KEY), 0);
}

fn object_stream(version: Version, first: bool, objects: &[(u64, &[u8], Option<u64>)]) -> Vec<u8> {
	let mut bytes = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: KEY,
		sub_group_id: 0,
		publisher_priority: 128,
		flags: ietf::GroupFlags {
			first_object: first,
			has_extensions: true,
			has_end: true,
			..Default::default()
		},
	}
	.encode(&mut Encoder::new(&mut bytes, version.into()), version)
	.unwrap();
	let mut previous = None;
	for &(id, properties, status) in objects {
		let delta = previous.map_or(id, |previous| id - previous - 1);
		previous = Some(id);
		let mut encoder = Encoder::new(&mut bytes, version.into());
		encoder.varint(delta).unwrap();
		encoder.bytes(properties).unwrap();
		encoder.varint(u64::from(status.is_none())).unwrap();
		if let Some(status) = status {
			encoder.varint(status).unwrap();
		} else {
			bytes.push(99);
		}
	}
	bytes
}

/// A standalone tail can end cleanly, but its GROUP_FIN cannot supply the missing head.
#[kio::test]
async fn group_fin_closes_a_standalone_tail_without_claiming_a_whole_group() {
	let mut props = Vec::new();
	let mut writer = Encoder::new(&mut props, VERSION.into());
	writer.varint(0x40b74).unwrap();
	writer.varint(0).unwrap();
	let script = object_stream(VERSION, false, &[(3, &[], None), (40, &props, Some(0))]);
	let h = Harness::new(Fill::Done, vec![script]);
	let mut consumer = h.track.subscribe(None);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	let mut group = consumer.recv_group().await.unwrap().unwrap();
	assert_eq!(group.read_frame().await.unwrap().unwrap().timestamp, key_time(KEY + 3));
	assert!(group.read_frame().await.unwrap().is_none());
	assert_eq!(group.end(), None);
}

#[kio::test]
async fn a_marker_only_group_ends_the_track_after_its_key() {
	let mut props = Vec::new();
	let mut writer = Encoder::new(&mut props, VERSION.into());
	writer.varint(0x40b74).unwrap();
	writer.varint(0).unwrap();
	for first in [false, true] {
		let script = object_stream(VERSION, first, &[(40, &props, Some(0)), (41, &[], Some(END_OF_TRACK))]);
		let h = Harness::new(Fill::Done, vec![script]);
		let mut stream = h.stream().await;
		h.subscriber.clone().recv_group(&mut stream).await.unwrap();
		assert_eq!(h.track.finished(), Some(track::Position::group(KEY + 1)));
	}
}

/// A stock server caches the last normal object opaquely. Replay that same block on a
/// subgroup and in FETCH, both directly and through a relay using lite object records.
#[kio::test]
async fn group_fin_survives_opaque_replay_and_cached_fetch() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut props = Vec::new();
		let mut writer = Encoder::new(&mut props, version.into());
		writer.varint(0x40b74).unwrap();
		writer.varint(0).unwrap();
		writer.varint(2).unwrap(); // An unrelated property must also survive.
		writer.varint(42).unwrap();
		let script = object_stream(
			version,
			true,
			&[(0, &[], None), (1, &[], Some(0)), (40, &props, Some(0))],
		);
		for hop in [None, Some(false), Some(true)] {
			for fetch in [None, Some((0, 41)), Some((0, 2)), Some((40, 41))] {
				let (bytes, log) =
					relay_passthrough_via(script.clone(), version, version, fetch, Some(Timescale::MILLI), hop).await;
				assert!(log.resets().is_empty(), "{version} {hop:?} {fetch:?}");
				let mut r = Decoder::new(&bytes, version.into());
				if let Some((start, end)) = fetch {
					assert_eq!(r.varint().unwrap(), ietf::FetchOk::id(version));
					let ok = ietf::FetchOk::decode(&mut r, version).unwrap();
					if version == Version::Draft23 {
						assert_eq!(ok.largest.map(|at| at.object), (end > 40).then_some(40));
					}
					assert_eq!(r.varint().unwrap(), ietf::FetchHeader::TYPE);
					ietf::FetchHeader::decode(&mut r, version).unwrap();
					for id in [0, 1, 40].into_iter().filter(|id| (start..end).contains(id)) {
						let ietf::FetchObject::Object { properties, .. } =
							ietf::FetchObject::decode(&mut r, version).unwrap()
						else {
							panic!("missing object {id}")
						};
						assert_eq!(properties.as_ref(), (id == 40).then_some(&props));
						assert_eq!(r.bytes().unwrap(), if id == 0 { &[99][..] } else { &[] });
					}
					if version == Version::Draft23 && end > 40 {
						assert!(matches!(
							ietf::FetchObject::decode(&mut r, version).unwrap(),
							ietf::FetchObject::EndOfGroup { .. }
						));
					}
				} else {
					ietf::GroupHeader::decode(&mut r, version).unwrap();
					assert_eq!(r.varint().unwrap(), 0);
					assert!(r.bytes().unwrap().is_empty());
					assert_eq!(r.bytes().unwrap(), &[99]);
					for (delta, block) in [(0, &[][..]), (38, &props[..])] {
						assert_eq!(r.varint().unwrap(), delta);
						assert_eq!(r.bytes().unwrap(), block);
						assert_eq!((r.varint().unwrap(), r.varint().unwrap()), (0, 0));
					}
				}
				assert!(r.is_empty());
			}
		}
	}
}

#[kio::test]
async fn passthrough_fetch_requires_marked_gaps_and_preserves_fields() {
	for version in [Version::Draft22, Version::Draft23] {
		for marked in [false, true] {
			let properties = if marked { vec![0x3e, 6] } else { vec![] };
			let second = if marked { vec![0x3e, 1] } else { vec![] };
			for start in [0, 2, 7] {
				let script = object_stream(version, true, &[(6, &properties, None), (8, &second, None)]);
				let (bytes, log) = relay_passthrough(script, version, version, Some((start, 9))).await;
				let mut decoder = Decoder::new(&bytes, version.into());
				if !marked {
					assert_eq!(decoder.varint().unwrap(), ietf::RequestError::ID);
					assert_eq!(ietf::RequestError::decode(&mut decoder, version).unwrap().error_code, 3);
					assert!(decoder.is_empty());
					continue;
				}
				assert_eq!(decoder.varint().unwrap(), ietf::FetchOk::id(version));
				let ok = ietf::FetchOk::decode(&mut decoder, version).unwrap();
				assert_eq!(
					ok.end_location.object,
					if Filter::is_draft20(version) { 8 } else { 9 },
					"{version} start={start}"
				);
				// Draft-23 names the Largest Object the range reaches instead of an End Location.
				assert_eq!(ok.largest.is_some(), version == Version::Draft23, "{version}");
				assert_eq!(decoder.varint().unwrap(), ietf::FetchHeader::TYPE);
				ietf::FetchHeader::decode(&mut decoder, version).unwrap();
				let mut prior = None;
				for (id, properties) in [(6, &properties), (8, &second)]
					.into_iter()
					.filter(|(id, _)| *id >= start)
				{
					let ietf::FetchObject::Object {
						object,
						properties: actual,
						..
					} = ietf::FetchObject::decode(&mut decoder, version).unwrap()
					else {
						panic!("object");
					};
					// Within a group the delta is the step, less two from draft-23 on.
					let wire = match version {
						Version::Draft22 => prior.map_or(id, |prior| id - prior),
						Version::Draft23 => prior.map_or(id, |prior| id - prior - 2),
						_ => id,
					};
					assert_eq!(object, Some(wire), "{version}");
					assert_eq!(actual.as_ref(), Some(properties));
					assert_eq!(decoder.varint().unwrap(), 1);
					assert_eq!(decoder.slice(1).unwrap(), &[99]);
					prior = Some(id);
				}
				// Draft-23 follows the group's last object with End of Group, or End of Track.
				if ietf::FetchObject::has_group_end(version) {
					assert!(
						matches!(
							ietf::FetchObject::decode(&mut decoder, version).unwrap(),
							ietf::FetchObject::EndOfGroup { .. }
						),
						"{version} start={start}"
					);
				}
				assert!(decoder.is_empty());
				assert!(log.resets().is_empty());
			}
		}
	}
}

/// A relayed FETCH ends its answer at the last frame rather than carrying the
/// END_OF_GROUP object, and the next relay fills its cache from that answer.
#[kio::test]
async fn passthrough_fetch_ends_at_the_last_frame() {
	for version in [Version::Draft22, Version::Draft23] {
		let objects = [
			(6, &[0x3e, 6][..], None),
			(8, &[0x3e, 1][..], None),
			(9, &[][..], Some(END_OF_GROUP)),
		];
		let script = object_stream(version, true, &objects);
		let (bytes, log) = relay_passthrough(script, version, version, Some((0, 12))).await;
		assert!(log.resets().is_empty());
		let mut decoder = Decoder::new(&bytes, version.into());
		assert_eq!(decoder.varint().unwrap(), ietf::FetchOk::id(version), "{version}");
		let ok = ietf::FetchOk::decode(&mut decoder, version).unwrap();
		// Draft-22's End Location is the last frame. Draft-23 names the Largest Object
		// instead, which here is the END_OF_GROUP object the answer does not carry.
		let last = match version {
			Version::Draft22 => 8,
			_ => 9,
		};
		assert_eq!(ok.end_location.object, last, "{version}");
		assert_eq!(decoder.varint().unwrap(), ietf::FetchHeader::TYPE);
		ietf::FetchHeader::decode(&mut decoder, version).unwrap();

		// The next relay reads the same objects into its cache, up to the same end.
		let end = last + u64::from(Filter::is_draft20(version));
		let mut run = GroupFetchRun::new(version, decoder.rest().to_vec()).await;
		let mut reader = run
			.recv_cached(Some(end), None)
			.await
			.unwrap_or_else(|err| panic!("{version}: {err}"));
		for id in [6, 8] {
			let frame = kio::wait(|waiter| reader.poll_read_object(waiter))
				.await
				.unwrap()
				.unwrap();
			assert_eq!(frame.fields.as_ref().unwrap().id, id, "{version}");
		}
		assert!(reader.read_frame().await.unwrap().is_none());
		assert!(reader.end_object().is_none(), "{version}");
	}
}

/// Only a Normal object may carry properties: a status object with them is refused on
/// ingest.
#[kio::test]
async fn passthrough_keeps_properties_off_status_objects() {
	for version in [Version::Draft22, Version::Draft23] {
		for status in [END_OF_GROUP, END_OF_TRACK] {
			let script = object_stream(version, true, &[(0, &[], None), (1, &[0x20, 7], Some(status))]);
			let mut h = Harness::with_timescale(Fill::Done, vec![script], None);
			h.subscriber.version = version;
			let mut stream = h.stream().await.with_version(version);
			let result = h.subscriber.clone().recv_group(&mut stream).await;
			assert!(
				matches!(result, Err(Error::Session(SessionError::ProtocolViolation))),
				"{version} {status}: {result:?}"
			);
		}
	}
}

#[kio::test]
async fn passthrough_refuses_contradictory_gap_properties() {
	for properties in [vec![0x3e, 2], vec![0x3e, 3], vec![0x3e, 1, 0, 1]] {
		let script = object_stream(VERSION, true, &[(0, &[], None), (2, &properties, None)]);
		let h = Harness::with_timescale(Fill::Done, vec![script], None);
		let mut stream = h.stream().await;
		assert!(matches!(
			h.subscriber.clone().recv_group(&mut stream).await,
			Err(Error::MalformedTrack)
		));
	}
}

#[kio::test]
async fn passthrough_fetch_ingest_keeps_marked_gaps_and_stitches_its_tail() {
	for version in [Version::Draft22, Version::Draft23] {
		let mut objects = Vec::new();
		for (index, id) in [6u64, 8].into_iter().enumerate() {
			let properties = vec![0x3e, if index == 0 { 6 } else { 1 }];
			ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: (index == 0).then_some(KEY),
				// The first object states its ID; the second is a delta from 6 to 8, which
				// draft-23 counts from two past the prior object.
				object: Some(match index {
					0 => id,
					_ => 2 - ietf::FetchObject::object_delta_bias(version),
				}),
				priority: (index == 0).then_some(128),
				properties: Some(properties),
			}
			.encode(&mut Encoder::new(&mut objects, version.into()), version)
			.unwrap();
			Encoder::new(&mut objects, version.into()).varint(1u64).unwrap();
			objects.push(99);
		}
		let mut run = GroupFetchRun::new(version, objects.clone()).await;
		let mut reader = run.recv_cached(Some(9), None).await.unwrap();
		for id in [6, 8] {
			let frame = kio::wait(|waiter| reader.poll_read_object(waiter))
				.await
				.unwrap()
				.unwrap();
			assert_eq!(frame.fields.as_ref().unwrap().id, id);
			assert_eq!(
				super::super::object::listed(&frame.fields.as_ref().unwrap().properties, version)[0].id,
				0x3e
			);
		}

		let tail = object_stream(version, false, &[(9, &[], None)]);
		let mut h = Harness::with_timescale(Fill::Serving(None), vec![tail], None);
		h.subscriber.version = version;
		let mut run = GroupFetchRun::new(version, objects).await;
		let fill = h
			.subscriber
			.run_fill(&mut run.stream, &mut h.track, None, true)
			.await
			.unwrap();
		*h.fill.write().ok().expect("fill open") = fill;
		let mut consumer = h.track.subscribe(None);
		let mut tail = h.stream().await.with_version(version);
		h.subscriber.clone().recv_group(&mut tail).await.unwrap();
		let mut group = consumer.recv_group().await.unwrap().unwrap();
		assert_eq!(group.wire().unwrap().first_id, 6);
		assert!(
			group.wire().unwrap().fetchable(),
			"a contiguous tail adds no gap to the FETCH head"
		);
		for id in [6, 8, 9] {
			let frame = kio::wait(|waiter| group.poll_read_object(waiter))
				.await
				.unwrap()
				.unwrap();
			assert_eq!(frame.fields.as_ref().unwrap().id, id);
		}
		assert!(group.read_frame().await.unwrap().is_none());
	}
}

#[kio::test]
async fn passthrough_preserves_immutable_bytes() {
	for ingress in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut inner = Vec::new();
		let mut encoder = Encoder::new(&mut inner, ingress.into());
		for value in [2u64, 96_000, 2, 128, 1] {
			encoder.varint(value).unwrap();
		}
		encoder.bytes(&[42; 130]).unwrap();
		let mut properties = Vec::new();
		let mut encoder = Encoder::new(&mut properties, ingress.into());
		encoder.varint(0x0bu64).unwrap();
		encoder.bytes(&inner).unwrap();
		for egress in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			let script = object_stream(ingress, true, &[(0, &properties, None)]);
			let (bytes, log) = relay_passthrough_stream(script, ingress, egress).await;
			assert!(log.resets().is_empty());
			let mut decoder = Decoder::new(&bytes, egress.into());
			ietf::GroupHeader::decode(&mut decoder, egress).unwrap();
			assert_eq!(decoder.varint().unwrap(), 0);
			assert_eq!(decoder.bytes().unwrap(), properties);
		}
	}
}

/// Draft 22 assigns 0x06 to SUBGROUP_DELIVERY_TIMEOUT. A draft-18 publisher's 0x06 is
/// dropped on its way to draft 22 when mutable, and refused when sealed, through a
/// moq-lite hop too: drafts 18 and 22 serialize a block alike, so only the track's
/// carried ingress draft tells them apart.
#[kio::test]
async fn passthrough_keeps_0x06_from_crossing_to_draft_22() {
	let (ingress, egress) = (Version::Draft18, Version::Draft22);
	// 0x06 = 42 and 0x20 = 7, mutable.
	let mutable = [0x06, 42, 0x20 - 0x06, 7];
	let script = object_stream(ingress, true, &[(0, &mutable, None)]);
	let (bytes, log) = relay_passthrough_stream(script, ingress, egress).await;
	assert!(log.resets().is_empty());
	let mut decoder = Decoder::new(&bytes, egress.into());
	ietf::GroupHeader::decode(&mut decoder, egress).unwrap();
	assert_eq!(decoder.varint().unwrap(), 0);
	assert_eq!(decoder.bytes().unwrap(), [0x20, 7], "the mutable 0x06 crossed");

	// 0x0b = { 0x06 = 42 }, sealed.
	let sealed = [0x0b, 2, 0x06, 42];
	let script = object_stream(ingress, true, &[(0, &sealed, None)]);
	let (_, log) = relay_passthrough_stream(script, ingress, egress).await;
	assert!(!log.resets().is_empty(), "the sealed 0x06 crossed");

	// Between two draft-18 or two draft-22 sides both cross unchanged.
	for properties in [&mutable[..], &sealed] {
		let script = object_stream(ingress, true, &[(0, properties, None)]);
		let (bytes, log) = relay_passthrough_stream(script, ingress, ingress).await;
		assert!(log.resets().is_empty());
		let mut decoder = Decoder::new(&bytes, ingress.into());
		ietf::GroupHeader::decode(&mut decoder, ingress).unwrap();
		assert_eq!(decoder.varint().unwrap(), 0);
		assert_eq!(decoder.bytes().unwrap(), properties);
	}
}

#[kio::test]
async fn passthrough_translates_mutable_property_encodings() {
	for ingress in [Version::Draft22, Version::Draft23] {
		let mut properties = Vec::new();
		let mut encoder = Encoder::new(&mut properties, ingress.into());
		encoder.varint(0x80u64).unwrap();
		encoder.varint(96_000u64).unwrap();
		encoder.varint(1u64).unwrap();
		encoder.bytes(&[42; 130]).unwrap();
		for egress in [Version::Draft22, Version::Draft23] {
			let script = object_stream(ingress, true, &[(0, &properties, None)]);
			let (bytes, log) = relay_passthrough_stream(script, ingress, egress).await;
			assert!(log.resets().is_empty());
			let mut decoder = Decoder::new(&bytes, egress.into());
			ietf::GroupHeader::decode(&mut decoder, egress).unwrap();
			assert_eq!(decoder.varint().unwrap(), 0);
			let mut props = Decoder::new(decoder.bytes().unwrap(), egress.into());
			assert_eq!(props.varint().unwrap(), 0x80);
			assert_eq!(props.varint().unwrap(), 96_000);
			assert_eq!(props.varint().unwrap(), 1);
			assert_eq!(props.bytes().unwrap(), &[42; 130]);
			assert!(props.is_empty());
		}
	}
}

#[kio::test]
async fn passthrough_accepts_nonzero_first_objects_and_gaps() {
	for version in [Version::Draft22, Version::Draft23] {
		let mut script = Vec::new();
		ietf::GroupHeader {
			track_alias: ALIAS,
			group_id: KEY,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: ietf::GroupFlags::default(),
		}
		.encode(&mut Encoder::new(&mut script, version.into()), version)
		.unwrap();
		for delta in [6u64, 1, 2] {
			let mut encoder = Encoder::new(&mut script, version.into());
			encoder.varint(delta).unwrap();
			encoder.varint(1u64).unwrap();
			script.push(42);
		}
		let mut h = Harness::with_timescale(Fill::Done, vec![script], None);
		h.subscriber.version = version;
		let mut consumer = h.track.subscribe(None);
		let mut stream = h.stream().await.with_version(version);
		h.subscriber.clone().recv_group(&mut stream).await.unwrap();
		assert_eq!(
			read_group(&mut consumer).await,
			(KEY, vec![(Timestamp::unscaled(KEY), vec![42]); 3])
		);
	}
}

#[kio::test]
async fn an_overflowing_object_id_reaches_session_teardown() {
	let mut bytes = tail_stream(KEY, 0, &[b"head"]);
	crate::coding::Encoder::new(&mut bytes, VERSION.into())
		.varint(u64::MAX)
		.unwrap();
	let h = Harness::new(Fill::Done, vec![bytes]);
	let mut stream = h.stream().await;
	let result = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(
		matches!(result, Err(Error::Session(crate::SessionError::ProtocolViolation))),
		"{result:?}"
	);
}

/// A subgroup 1 stream costs only itself: the track's subgroup 0 stream still arrives.
#[kio::test]
async fn a_non_zero_subgroup_leaves_the_track_flowing() {
	let mut refused = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: KEY,
		sub_group_id: 1,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			has_subgroup: true,
			first_object: true,
			..Default::default()
		},
	}
	.encode(&mut crate::coding::Encoder::new(&mut refused, VERSION.into()), VERSION)
	.unwrap();

	let h = Harness::new(Fill::Done, vec![refused, tail_stream(KEY, 0, &[b"ok"])]);
	let mut consumer = h.track.subscribe(None);

	let mut stream = h.stream().await;
	let result = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(
		matches!(result, Err(Error::Stream(crate::StreamError::NotSupported))),
		"{result:?}"
	);

	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].1, b"ok");
	assert!(h.session.log.closes().is_empty());
}

/// A compact header names its subgroup by the first Object ID, so one starting at object
/// 2 is subgroup 2: refused like an explicit one, never taken as subgroup 0, even when the
/// rest of that object is cut off. A compact stream with no objects names no subgroup and
/// is subgroup 0.
#[kio::test]
async fn a_compact_non_zero_subgroup_is_refused() {
	for version in [Version::Draft22, Version::Draft23] {
		let compact = |key: u64, first: Option<u64>| {
			let mut bytes = Vec::new();
			ietf::GroupHeader {
				track_alias: ALIAS,
				group_id: key,
				sub_group_id: 0,
				publisher_priority: 0,
				flags: ietf::GroupFlags {
					has_subgroup_object: true,
					..Default::default()
				},
			}
			.encode(&mut Encoder::new(&mut bytes, version.into()), version)
			.unwrap();
			if let Some(first) = first {
				let mut encoder = Encoder::new(&mut bytes, version.into());
				encoder.varint(first).unwrap();
				encoder.varint(1u64).unwrap();
				bytes.push(42);
			}
			bytes
		};
		let mut truncated = compact(KEY + 3, None);
		Encoder::new(&mut truncated, version.into()).varint(2u64).unwrap();
		let scripts = vec![
			compact(KEY, Some(2)),
			truncated,
			compact(KEY + 1, Some(0)),
			compact(KEY + 2, None),
		];
		let mut h = Harness::with_timescale(Fill::Done, scripts, None);
		h.subscriber.version = version;
		let mut consumer = h.track.subscribe(None);

		let mut stream = h.stream().await.with_version(version);
		let result = h.subscriber.clone().recv_group(&mut stream).await;
		assert!(
			matches!(result, Err(Error::Stream(crate::StreamError::NotSupported))),
			"{version}: {result:?}"
		);
		assert_eq!(
			h.track.latest_key(),
			None,
			"{version}: the refused subgroup opened a group"
		);

		let mut stream = h.stream().await.with_version(version);
		let result = h.subscriber.clone().recv_group(&mut stream).await;
		assert!(
			matches!(result, Err(Error::Stream(crate::StreamError::NotSupported))),
			"{version}: {result:?}"
		);
		assert_eq!(
			h.track.latest_key(),
			None,
			"{version}: a truncated subgroup opened a group"
		);

		let mut stream = h.stream().await.with_version(version);
		h.subscriber.clone().recv_group(&mut stream).await.unwrap();
		assert_eq!(
			read_group(&mut consumer).await,
			(KEY + 1, vec![(Timestamp::unscaled(KEY + 1), vec![42])])
		);

		let mut stream = h.stream().await.with_version(version);
		h.subscriber.clone().recv_group(&mut stream).await.unwrap();
		assert_eq!(read_group(&mut consumer).await, (KEY + 2, vec![]));
		assert!(h.session.log.closes().is_empty(), "{version}");
	}
}

/// A subgroup stream for `key` without extension headers, starting at object 0: the
/// header, then `varints`, then `payload` verbatim.
fn raw_stream(key: u64, varints: &[u64], payload: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: key,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			first_object: true,
			..Default::default()
		},
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
	.unwrap();
	let mut encoder = crate::coding::Encoder::new(&mut buf, VERSION.into());
	for value in varints {
		encoder.varint(*value).unwrap();
	}
	buf.extend_from_slice(payload);
	buf
}

/// A truncated property inside a later object's extension block is a malformed group.
#[kio::test]
async fn a_malformed_extension_block_is_refused() {
	// Delta 0, then a 1-byte extension block holding half of a 2-byte varint.
	let mut stream = tail_stream(KEY, 0, &[b"ok"]);
	stream.extend_from_slice(&[0, 1, 0x40]);
	let h = Harness::new(Fill::Done, vec![stream]);
	h.dispatch_refused().await;
}

/// A FIN before the declared payload ends.
#[kio::test]
async fn a_payload_cut_short_is_refused() {
	let h = Harness::with_timescale(Fill::Done, vec![raw_stream(KEY, &[0, 4], &[1, 2])], None);
	h.dispatch_refused().await;
}

/// A declared object size past what a group may hold.
#[kio::test]
async fn an_oversized_frame_is_refused() {
	let size = crate::group::MAX_CACHE_BYTES + 1;
	let h = Harness::with_timescale(Fill::Done, vec![raw_stream(KEY, &[0, size], &[])], None);
	h.dispatch_refused().await;
}

/// A second stream for a group the track already holds.
#[kio::test]
async fn a_second_stream_for_a_group_is_refused() {
	let whole = raw_stream(KEY, &[0, 1], &[42]);
	let h = Harness::with_timescale(Fill::Done, vec![whole.clone(), whole], None);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	h.dispatch_refused().await;
}

#[kio::test]
async fn object_extension_limit() {
	for size in [65536usize, 65537] {
		for first in [true, false] {
			let mut script = Vec::new();
			ietf::GroupHeader {
				track_alias: ALIAS,
				group_id: KEY,
				sub_group_id: 0,
				publisher_priority: 0,
				flags: ietf::GroupFlags {
					has_extensions: true,
					..Default::default()
				},
			}
			.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
			.unwrap();
			if !first {
				// A complete first object exercises the ingestion path on the next one.
				script.extend_from_slice(&[0, 0, 1, 42]);
			}
			crate::coding::Encoder::new(&mut script, VERSION.into())
				.varint(0u64)
				.unwrap();
			crate::coding::Encoder::new(&mut script, VERSION.into())
				.varint(size as u64)
				.unwrap();
			if size == 65536 {
				// Unknown even properties with value zero, valid with delta type ids.
				script.resize(script.len() + size, 0);
				script.extend_from_slice(&[1, 42]);
			}
			// Over-limit lengths deliberately carry no extension bytes. The objects carry
			// no Timestamp, so the track is untimed.
			let h = Harness::with_timescale(Fill::Done, vec![script], None);
			let mut consumer = h.track.subscribe(None);
			let mut stream = h.stream().await;
			let result = h.subscriber.clone().recv_group(&mut stream).await;
			if size == 65536 {
				result.unwrap();
				let (_, frames) = read_group(&mut consumer).await;
				assert_eq!(frames.len(), if first { 1 } else { 2 });
			} else {
				assert!(matches!(
					result,
					Err(Error::Decode(DecodeError::MessageTooLarge {
						size: 65537,
						max: 65536
					}))
				));
				// The stream dispatcher uses this mapping to stop only this stream.
				assert_eq!(
					crate::StreamError::from(&result.unwrap_err()),
					crate::StreamError::MalformedTrack
				);
			}
			assert!(h.session.log.closes().is_empty());
		}
	}
}

/// Append a status object such as END_OF_TRACK: delta 0, an empty payload, then its status.
fn end_marker(mut stream: Vec<u8>, status: u64) -> Vec<u8> {
	// The id delta, an empty extension block, a zero size, and the status.
	for value in [0u64, 0, 0, status] {
		crate::coding::Encoder::new(&mut stream, VERSION.into())
			.varint(value)
			.unwrap();
	}
	stream
}

/// A fill object without a Timestamp on a timed track is its group's, as a subgroup
/// object is: nothing reads time from an object.
#[kio::test]
async fn an_unstamped_fill_object_is_accepted() {
	use futures::FutureExt;

	let mut script = Vec::new();
	crate::coding::Encoder::new(&mut script, VERSION.into())
		.varint(ietf::FetchHeader::TYPE)
		.unwrap();
	ietf::FetchHeader { request_id: REQUEST }
		.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
		.unwrap();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Zero,
		group: Some(KEY),
		object: Some(0),
		priority: Some(0),
		properties: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
	.unwrap();
	crate::coding::Encoder::new(&mut script, VERSION.into())
		.varint(1u64)
		.unwrap();
	script.push(42);

	let h = Harness::new(Fill::Serving(Some(Timescale::MICRO)), vec![script]);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_fill(&mut stream).await.unwrap();
	assert!(h.track.closed().now_or_never().is_none(), "the track goes on");
}

/// Every object of a group on a timed track is stamped with the group's key in the
/// track's units, whatever Timestamp property it carries or lacks.
#[kio::test]
async fn a_subgroup_object_is_stamped_with_its_group_key() {
	use futures::FutureExt;

	let mut script = Vec::new();
	ietf::GroupHeader {
		track_alias: ALIAS,
		group_id: KEY,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			first_object: true,
			..Default::default()
		},
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
	.unwrap();
	// The id delta, the size, and the payload, with no extension block.
	script.extend_from_slice(&[0, 1, 42]);

	let h = Harness::new(Fill::Done, vec![script]);
	let mut consumer = h.track.subscribe(None);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	assert!(h.track.closed().now_or_never().is_none(), "the track goes on");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames, vec![(key_time(KEY), vec![42])]);
}

/// END_OF_TRACK after a group's last object ends the track right after that group.
#[kio::test]
async fn an_end_of_track_after_a_group_ends_the_track_after_it() {
	let h = Harness::new(
		Fill::Done,
		vec![end_marker(tail_stream(KEY, 0, &[b"last"]), END_OF_TRACK)],
	);
	let mut consumer = h.track.subscribe(None);
	let mut stream = h.stream().await;

	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	assert_eq!(h.track.finished(), Some(track::Position { group: KEY, frame: 1 }));

	let mut group = consumer.recv_group().await.unwrap().expect("the group arrives");
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"last");
	assert!(group.read_frame().await.unwrap().is_none(), "the group is finished");
	assert!(consumer.recv_group().await.unwrap().is_none(), "then the track ends");
}

/// On an untimed track, whose Object IDs are ordinals, a standalone END_OF_TRACK names the
/// frame the track ends before.
#[kio::test]
async fn a_standalone_end_of_track_preserves_a_nonzero_object() {
	let mut marker = tail_stream(5, 5, &[]);
	for value in [5u64, 0, 0, END_OF_TRACK] {
		Encoder::new(&mut marker, VERSION.into()).varint(value).unwrap();
	}
	let h = Harness::with_timescale(Fill::Done, vec![marker], None);
	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	assert_eq!(h.track.finished(), Some(track::Position { group: 5, frame: 5 }));
	assert_eq!(h.track.latest_key(), None, "a terminal marker creates no payload group");
}

/// A group at or past the end an END_OF_TRACK declared contradicts that end, which no
/// later stream can repair, so the whole track fails rather than ending clean without it.
#[kio::test]
async fn a_group_past_the_declared_end_aborts_the_track() {
	use futures::FutureExt;

	let mut h = Harness::new(Fill::Done, vec![tail_stream(KEY, 0, &[b"late"])]);
	h.track.finish_at(track::Position::group(KEY)).unwrap();
	let mut stream = h.stream().await;

	let res = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(matches!(res, Err(Error::ProtocolViolation)), "{res:?}");
	assert!(matches!(
		h.track.closed().now_or_never(),
		Some(Err(Error::ProtocolViolation))
	));
}

/// END_OF_TRACK at object 0 says the group does not exist, so the track ends before it
/// and no group is created for it.
#[kio::test]
async fn an_end_of_track_at_object_zero_creates_no_group() {
	let h = Harness::new(Fill::Done, vec![end_marker(tail_stream(KEY, 0, &[]), END_OF_TRACK)]);
	let mut stream = h.stream().await;

	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	assert_eq!(h.track.finished(), Some(track::Position::group(KEY)));
	assert_eq!(h.track.latest_key(), None, "no group was created");
}

/// The group ended exactly where we joined it, so the subscription's stream carries no
/// objects at all. That still ends the group, which is what publishes the head.
#[kio::test]
async fn an_empty_tail_finishes_the_filled_group() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream(KEY, &[b"head-0", b"head-1"]), tail_stream(KEY, 2, &[])],
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	h.subscriber.clone().recv_group(&mut tail).await.expect("tail");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 2, "the head is the whole group");
}

/// A fill that ends without the head it owed settles before the mid-group tail arrives.
/// The tail then has a hole at the front, so it is dropped as it would be had it waited
/// on the fill, rather than cached as a whole group starting at its first object.
#[kio::test]
async fn a_headless_tail_after_the_fill_settles_is_dropped() {
	headless_tail_after_fill(tail_stream(KEY, 2, &[b"tail-2"])).await;
}

#[kio::test]
async fn an_empty_headless_tail_after_the_fill_settles_is_dropped() {
	for first in [false, true] {
		headless_tail_after_fill(subgroup_stream(KEY, first, 2, &[])).await;
	}
}

async fn headless_tail_after_fill(tail: Vec<u8>) {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream_for::<&[u8]>(REQUEST, &[]),
			tail,
			tail_stream(KEY + 1, 0, &[b"next-0"]),
		],
	)
	.with_largest(KEY);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	assert!(matches!(*h.fill.read(), Fill::Failed { key: KEY }));

	h.dispatch_refused().await;

	let mut next = h.stream().await;
	h.subscriber.clone().recv_group(&mut next).await.expect("next group");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY + 1, "the headless group was dropped");
	assert_eq!(frames.len(), 1);
}

/// The same headless tail arriving first waits on the fill, and is dropped once the fill
/// ends without the head.
#[kio::test]
async fn a_headless_tail_before_the_fill_settles_is_dropped() {
	headless_tail_before_fill(tail_stream(KEY, 2, &[b"tail-2"])).await;
}

#[kio::test]
async fn an_empty_headless_tail_before_the_fill_settles_is_dropped() {
	for first in [false, true] {
		headless_tail_before_fill(subgroup_stream(KEY, first, 2, &[])).await;
	}
}

async fn headless_tail_before_fill(tail: Vec<u8>) {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream_for::<&[u8]>(REQUEST, &[]),
			tail,
			tail_stream(KEY + 1, 0, &[b"next-0"]),
		],
	)
	.with_largest(KEY);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;
	let mut serve_tail = h.subscriber.clone();
	let mut serve_fill = h.subscriber.clone();
	let (tail, head) = futures::join!(serve_tail.recv_group(&mut tail), serve_fill.recv_fill(&mut fill));
	head.expect("fill");
	assert!(
		matches!(tail, Err(Error::Stream(crate::StreamError::NotSupported))),
		"{tail:?}"
	);

	let mut next = h.stream().await;
	h.subscriber.clone().recv_group(&mut next).await.expect("next group");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY + 1, "the headless group was dropped");
	assert_eq!(frames.len(), 1);
}

/// A subscription that requested no head was owed none, so a stream starting mid-group
/// still stands alone.
#[kio::test]
async fn a_mid_group_stream_without_a_fill_stands_alone() {
	let h = Harness::new(Fill::Done, vec![tail_stream(KEY, 2, &[b"tail-2"])]);
	let mut consumer = h.track.subscribe(None);

	let mut tail = h.stream().await;
	h.subscriber.clone().recv_group(&mut tail).await.expect("tail");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 1);
}

/// The subscription can end while the fetch stream is still writing, and that teardown
/// cannot reach a producer the fetch stream still owns. The handoff has to settle it, or
/// the head outlives the subscription unfinished and a consumer blocks on it. It is
/// cancelled rather than finished, since nothing says the group ended there.
#[kio::test]
async fn a_head_finishing_after_teardown_is_cancelled_not_installed() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(Timescale::MICRO),
	);
	let mut producer = track.create_empty(group::Info { start: KEY }).unwrap();
	producer
		.write_frame(Frame::new(timestamp(0), b"head-0".as_slice()))
		.unwrap();
	let mut group = producer.consume();

	// `remove_subscribe` got there first.
	let mut fill = Fill::Cancelled;
	fill.install(Fill::Ready {
		key: KEY,
		next: 1,
		producer,
	});
	assert!(matches!(fill, Fill::Cancelled), "Cancelled is terminal");

	assert!(matches!(
		group.read_frame().await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));
}

/// A joining FETCH whose request fails while its stream is still writing has already
/// dropped the headless tail, so a head landing afterwards is cancelled, not installed
/// for a tail that is gone.
#[kio::test]
async fn a_head_finishing_after_its_fill_failed_is_cancelled() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(Timescale::MICRO),
	);
	let mut producer = track.create_empty(group::Info { start: KEY }).unwrap();
	producer
		.write_frame(Frame::new(timestamp(0), b"head-0".as_slice()))
		.unwrap();
	let mut group = producer.consume();

	let mut fill = Fill::Failed { key: KEY };
	fill.install(Fill::Ready {
		key: KEY,
		next: 1,
		producer,
	});
	assert!(matches!(fill, Fill::Failed { key: KEY }), "Failed is terminal");

	assert!(matches!(
		group.read_frame().await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));
}

/// A joining FETCH is not in PUBLISH_DONE's Stream Count, so the subscription can end
/// cleanly after its request failed and its headless tail was dropped, with the head
/// still writing. That head is cancelled when it lands, not published as the whole group.
#[kio::test]
async fn a_clean_end_keeps_a_failed_fill_terminal() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(Timescale::MICRO),
	);
	let mut producer = track.create_empty(group::Info { start: KEY }).unwrap();
	producer
		.write_frame(Frame::new(timestamp(0), b"head-0".as_slice()))
		.unwrap();
	let mut group = producer.consume();

	let mut fill = Fill::Failed { key: KEY };
	fill.end();
	assert!(matches!(fill, Fill::Failed { key: KEY }), "the end keeps it failed");
	fill.install(Fill::Ready {
		key: KEY,
		next: 1,
		producer,
	});

	assert!(matches!(
		group.read_frame().await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));
}

/// A stream for a headless group of an untimed track that claims FIRST_OBJECT is whole even
/// though its first Object ID is past zero, so it is delivered rather than dropped as a cut
/// tail. A timed track's first object sits at its Group ID instead.
#[kio::test]
async fn a_headless_group_claiming_its_first_object_is_delivered() {
	let h = Harness::with_timescale(Fill::Done, vec![draft18_subgroup(KEY, true, 6, &[b"six"])], None);
	h.subscriber
		.state
		.lock()
		.subscribes
		.get_mut(&REQUEST)
		.unwrap()
		.headless_through = Some(KEY);
	let mut consumer = h.track.subscribe(None);

	let mut stream = h.stream().await;
	h.subscriber.clone().recv_group(&mut stream).await.expect("group");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 1);
}

/// A refused headless group is reported dropped, so a reader in key order moves on to the next group rather than wait on it.
#[kio::test]
async fn a_refused_headless_group_does_not_stall_an_ordered_reader() {
	let h = Harness::new(
		Fill::Done,
		vec![tail_stream(KEY, 2, &[b"tail-2"]), tail_stream(KEY + 1, 0, &[b"next-0"])],
	);
	// Subscribed before the answer.
	let mut ordered = h
		.track
		.subscribe(Some(
			track::Subscription::default()
				.ordered(crate::track::Order::Ascending)
				.with_max(None),
		))
		.with_range(0..)
		.ordered();
	h.track.received();
	h.track.anchored();
	h.track.clone().start_at(KEY).unwrap();
	h.subscriber
		.state
		.lock()
		.subscribes
		.get_mut(&REQUEST)
		.unwrap()
		.headless_through = Some(KEY);

	h.dispatch_refused().await;

	let mut next = h.stream().await;
	h.subscriber.clone().recv_group(&mut next).await.expect("next group");
	// The refused group comes back as a gap, then the next group.
	let Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) = ordered.poll_next_item(&kio::Waiter::noop()) else {
		panic!("the refused group is not reported");
	};
	assert!(range.contains(&KEY), "{range:?}");
	let group = match ordered.poll_next_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => group,
		Poll::Ready(_) => panic!("no next group"),
		Poll::Pending => panic!("the ordered reader still waits on the refused group"),
	};
	assert_eq!(group.start, KEY + 1);
}

/// Widening updates replaced fills that failed to head this group and the next, and the
/// current fill has settled. A mid-group tail at or below the last failed group is still
/// headless, so it is dropped, while a whole group there stands alone.
#[kio::test]
async fn a_headless_tail_after_its_fill_was_replaced_is_dropped() {
	let h = Harness::new(
		Fill::Done,
		vec![tail_stream(KEY, 2, &[b"tail-2"]), tail_stream(KEY + 1, 0, &[b"next-0"])],
	);
	h.subscriber
		.state
		.lock()
		.subscribes
		.get_mut(&REQUEST)
		.unwrap()
		.headless_through = Some(KEY + 1);
	let mut consumer = h.track.subscribe(None);

	h.dispatch_refused().await;

	let mut next = h.stream().await;
	h.subscriber.clone().recv_group(&mut next).await.expect("next group");
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY + 1, "the headless group was dropped");
	assert_eq!(frames.len(), 1);
}

/// Leaving a track while its head waits for the tail cancels that group rather than
/// finishing it: the group may still be open upstream, and a finished copy would cut it
/// short for a rejoin.
#[kio::test]
async fn an_unclaimed_head_is_cancelled_when_the_subscription_goes() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream(KEY, &[b"head-0"])],
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	let mut group = consumer.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, KEY);

	h.subscriber.remove_subscribe(REQUEST).expect("subscribed");
	assert!(matches!(
		group.read_frame().await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));
}

/// Closing locally cancels a filled head whose live tail never arrived.
#[kio::test]
async fn an_unclaimed_head_is_cancelled_when_the_session_closes() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream(KEY, &[b"head-0"])],
	);
	let mut consumer = h.track.subscribe(None);
	let mut fill = h.stream().await;
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	let mut group = consumer.recv_group().await.unwrap().unwrap();
	h.subscriber.abort(&Error::Session(SessionError::Cancel));
	let result = group.read_frame().await;
	assert!(
		matches!(result, Err(Error::Session(SessionError::Cancel))),
		"{result:?}"
	);
	assert!(
		matches!(*h.fill.read(), Fill::Done),
		"the cancelled head stays retained"
	);
}

/// A REQUEST_UPDATE after the one that asked for the fill serves its range again, so a whole
/// group can land on a head still waiting for its tail. It continues the head past the
/// objects it holds, and the tail, whose empty stream proves nothing, changes nothing.
#[kio::test]
async fn a_whole_group_continues_the_head_it_repeats() {
	let whole: [&[u8]; 3] = [b"object-0", b"object-1", b"object-2"];
	for (objects, tail_first) in [(2, false), (2, true), (3, false), (3, true)] {
		let case = format!("{objects} objects, tail polled first: {tail_first}");
		let h = Harness::new(
			Fill::Serving(Some(Timescale::MICRO)),
			vec![
				fill_stream(KEY, &whole[..2]),
				tail_stream(KEY, 0, &whole[..objects]),
				tail_stream(KEY, 2, &whole[2..objects]),
			],
		)
		.with_largest(KEY);
		let mut consumer = h.track.subscribe(None);
		let mut fill = h.stream().await;
		let mut again = h.stream().await;
		let mut tail = h.stream().await;

		h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
		let (mut first, mut second) = (h.subscriber.clone(), h.subscriber.clone());
		let (again, tail) = match tail_first {
			true => {
				let (tail, again) = futures::join!(first.recv_group(&mut tail), second.recv_group(&mut again));
				(again, tail)
			}
			false => futures::join!(first.recv_group(&mut again), second.recv_group(&mut tail)),
		};
		assert!(
			again.is_ok() != tail.is_ok(),
			"{case}: one ends the group: {again:?} {tail:?}"
		);

		let (key, frames) = read_group(&mut consumer).await;
		assert_eq!(key, KEY, "{case}");
		let payloads: Vec<_> = frames.into_iter().map(|(_, payload)| payload).collect();
		assert_eq!(payloads, whole[..objects], "{case}");
	}
}

/// A stream with no objects that never claimed the group's first one says nothing about what
/// the group holds, so without a head it opens no group: the group is still owed, and the
/// stream that carries it whole delivers it.
#[kio::test]
async fn an_empty_tail_without_a_head_opens_no_group() {
	let settled = Harness::new(
		Fill::Done,
		vec![tail_stream(KEY, 2, &[]), tail_stream(KEY, 0, &[b"object-0"])],
	);
	let mut consumer = settled.track.subscribe(None);
	settled.dispatch_refused().await;
	assert_eq!(settled.track.latest_key(), None, "the empty tail opened a group");
	let mut whole = settled.stream().await;
	settled.subscriber.clone().recv_group(&mut whole).await.expect("whole");
	assert_eq!(read_group(&mut consumer).await.1.len(), 1);

	// The tail waits on a fill that a later update replaces.
	let replaced = Harness::new(Fill::Serving(Some(Timescale::MICRO)), vec![tail_stream(KEY, 2, &[])]);
	let mut tail = replaced.stream().await;
	let mut subscriber = replaced.subscriber.clone();
	let (tail, ()) = futures::join!(subscriber.recv_group(&mut tail), async {
		replaced.fill.write().ok().expect("open").cancel();
	});
	assert!(tail.is_err(), "{tail:?}");
	assert_eq!(replaced.track.latest_key(), None, "the empty tail opened a group");
}

/// A fill head parked waiting for its tail is still a live group producer. Dropping the
/// session has to end it, or the consumer waits on a group nobody will ever write again.
/// The guard is `State`'s own `Drop`, so it runs however the driver was torn down.
#[kio::test]
async fn a_cancelled_session_aborts_a_waiting_fill_head() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream(KEY, &[b"head-0"])],
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");

	// The head exists and is waiting for the tail that never comes.
	let mut group = consumer
		.recv_group()
		.await
		.expect("track aborted")
		.expect("track finished");

	drop(h);

	assert!(
		matches!(group.read_frame().await, Err(Error::Session(SessionError::Cancel))),
		"a waiting fill head must be cancelled, not left parked"
	);
}

#[kio::test]
async fn session_death_keeps_a_waiting_fill_heads_resume_position() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream(KEY, &[b"head-0"])],
	);
	let track = h.track.consume();
	let mut consumer = h.track.subscribe(None);
	let mut fill = h.stream().await;
	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	let mut group = consumer.recv_group().await.unwrap().expect("the fill head arrived");
	let resume = track.resume_position();
	assert_eq!(resume, Some(track::Position { group: KEY, frame: 1 }));
	let err = Error::Session(crate::SessionError::App(7));
	h.subscriber.abort(&err);
	assert_eq!(track.resume_position(), resume);
	assert!(matches!(
		group.read_frame().await,
		Err(Error::Session(crate::SessionError::App(7)))
	));
}

/// A repeated group with the streams the other way round: the whole
/// group lands before the fill has written its head. The model holds one producer per
/// live key, so the fill loses the race to create it and gives up, rather than a
/// second producer appearing and the objects being delivered twice.
#[kio::test]
async fn a_whole_group_that_precedes_the_head_wins_the_key() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			tail_stream(KEY, 0, &[b"whole-0"]),
			fill_stream(KEY, &[b"head-0", b"head-1"]),
		],
	);
	let mut consumer = h.track.subscribe(None);

	let mut whole = h.stream().await;
	let mut fill = h.stream().await;

	h.subscriber
		.clone()
		.recv_group(&mut whole)
		.await
		.expect("the whole group");
	h.subscriber
		.clone()
		.recv_fill(&mut fill)
		.await
		.expect("overlapping fill is drained without another producer");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 1, "the group is whatever one producer wrote, not both");
}

/// A standalone subgroup tail keeps its identity while plain readers see its payload.
#[kio::test]
async fn a_tail_without_a_fill_is_preserved() {
	let h = Harness::new(Fill::Done, vec![tail_stream(KEY, 2, &[b"tail-2"])]);
	let mut consumer = h.track.subscribe(None);
	let mut tail = h.stream().await;
	h.subscriber.clone().recv_group(&mut tail).await.unwrap();
	assert_eq!(read_group(&mut consumer).await.1[0].1, b"tail-2");
}

/// Object IDs are absolute whatever FIRST_OBJECT says, and they start at 0, so a
/// draft-18 stream that leaves the bit clear and starts at object 0 is the whole
/// group. The publisher is out of spec on the bit, not missing a head.
#[kio::test]
async fn a_clear_first_object_at_zero_delivers_the_group() {
	let bytes = draft18_subgroup(KEY, false, 0, &[b"whole", b"next"]);
	assert_eq!(
		u64::from(bytes[0]) & ietf::GroupFlags::FIRST_OBJECT_BIT,
		0,
		"the bit is clear"
	);

	let mut h = Harness::new(Fill::Done, vec![bytes]);
	h.subscriber.version = Version::Draft18;
	let mut consumer = h.track.subscribe(None);
	let mut stream = read_draft18(&h.session).await;

	h.subscriber.clone().recv_group(&mut stream).await.expect("the group");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 2);
	assert_eq!(frames[0].1, b"whole");
	assert_eq!(frames[1].1, b"next");
}

/// The END_OF_GROUP header bit only lets a FIN imply the group's end, so an explicit
/// END_OF_GROUP status on the same stream ends the group there rather than failing it.
#[kio::test]
async fn an_end_of_group_status_on_a_marked_stream_finishes_the_group() {
	use futures::FutureExt;

	let payloads: [&[u8]; 5] = [b"o0", b"o1", b"o2", b"o3", b"o4"];
	let bytes = end_marker(draft18_subgroup(KEY, true, 0, &payloads), END_OF_GROUP);
	let flags = ietf::GroupFlags::decode(u64::from(bytes[0])).unwrap();
	assert!(flags.has_end, "the header marks the group's end");

	let mut h = Harness::new(Fill::Done, vec![bytes]);
	h.subscriber.version = Version::Draft18;
	let mut consumer = h.track.subscribe(None);
	let mut stream = read_draft18(&h.session).await;

	h.subscriber.clone().recv_group(&mut stream).await.expect("the group");

	// The stream was read to its end, so everything is already delivered.
	let mut group = consumer.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(group.start, KEY);
	for payload in payloads {
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload.as_ref(), payload);
	}
	let end = group.read_frame().now_or_never().expect("the group is closed");
	assert!(matches!(end, Ok(None)), "the group is finished, not aborted: {end:?}");
}

/// FIRST_OBJECT and the starting ID are independent relay metadata.
#[kio::test]
async fn a_clear_first_object_past_zero_is_preserved() {
	let partial = draft18_subgroup(KEY, false, 3, &[b"tail-3"]);
	let whole = draft18_subgroup(KEY + 1, true, 0, &[b"next"]);
	assert_eq!(u64::from(partial[0]) & ietf::GroupFlags::FIRST_OBJECT_BIT, 0);

	let mut h = Harness::new(Fill::Done, vec![partial, whole]);
	h.subscriber.version = Version::Draft18;
	let mut consumer = h.track.subscribe(None);

	let mut partial = read_draft18(&h.session).await;
	h.subscriber.clone().recv_group(&mut partial).await.unwrap();
	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames[0].1, b"tail-3");

	let mut whole = read_draft18(&h.session).await;
	h.subscriber
		.clone()
		.recv_group(&mut whole)
		.await
		.expect("the next group");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY + 1);
	assert_eq!(frames[0].1, b"next");
	assert!(h.session.log.closes().is_empty());
}

/// A received group whose first object rewinds past the group before it is refused: a
/// moq-transport frame's time is its Group ID, so its timed tracks are checked like any.
#[kio::test]
async fn a_received_rewind_is_refused() {
	use futures::FutureExt;

	let mut h = Harness::new(Fill::Done, vec![draft18_subgroup(KEY, true, 0, &[b"rewound"])]);
	h.subscriber.version = Version::Draft18;
	// Starts past the incoming group's first object, at `timestamp(0)`.
	let mut before = h.track.create_empty((KEY - 1).into()).unwrap();
	before
		.write_frame(Frame::new(timestamp(4000), b"before".as_slice()))
		.unwrap();
	before.finish().unwrap();

	let mut consumer = h.track.subscribe(None);
	assert_eq!(read_group(&mut consumer).await.0, KEY - 1);

	let mut stream = read_draft18(&h.session).await;
	h.subscriber.clone().recv_group(&mut stream).await.unwrap();
	// The group is aborted like an evicted copy, never handed out, and the track stays
	// open for the groups after it.
	assert!(consumer.recv_group().now_or_never().is_none());
	assert!(h.track.closed().now_or_never().is_none());
}

/// A head that stops short of where the tail starts would leave a hole in the middle of
/// an untimed group. Refusing it aborts the incomplete group instead of caching a cut prefix.
#[kio::test]
async fn a_head_that_misses_the_tail_is_refused() {
	let h = Harness::with_timescale(
		Fill::Serving(None),
		vec![
			fill_stream(KEY, &[b"head-0", b"head-1"]),
			tail_stream(KEY, 5, &[b"tail-5"]),
		],
		None,
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	h.subscriber.clone().recv_fill(&mut fill).await.expect("fill");
	let mut head = consumer.recv_group().await.unwrap().unwrap();
	assert!(matches!(
		h.subscriber.clone().recv_group(&mut tail).await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));

	assert!(matches!(
		head.read_frame().await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// On a timed track (draft-lcurley-moq-timestamp), Object IDs are sparse timestamp offsets,
/// so a tail starting past the head's next Object ID stitches cleanly.
#[kio::test]
async fn a_sparse_timed_tail_stitches_onto_its_head() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream(KEY, &[b"head-0", b"head-1"]),
			tail_stream(KEY, 5, &[b"tail-5"]),
		],
	);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	let mut serve_tail = h.subscriber.clone();
	let mut serve_fill = h.subscriber.clone();
	let (tail, head) = futures::join!(serve_tail.recv_group(&mut tail), serve_fill.recv_fill(&mut fill));
	head.expect("fill");
	tail.expect("tail");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(
		frames,
		vec![
			(key_time(KEY), b"head-0".to_vec()),
			(key_time(KEY + 1), b"head-1".to_vec()),
			(key_time(KEY + 5), b"tail-5".to_vec()),
		]
	);
	assert!(matches!(*h.fill.read(), Fill::Done), "the head was claimed");
}

/// A timed group starts at its frame 0's time, its Group ID, so a stream claiming its
/// first object past it is refused, and the track lives on.
#[kio::test]
async fn a_timed_group_whose_first_object_misses_its_group_id_is_refused() {
	use futures::FutureExt;

	let h = Harness::new(Fill::Done, vec![subgroup_stream(KEY, true, 3, &[b"late"])]);
	h.subscriber.state.lock().subscribes.get_mut(&REQUEST).unwrap().timing = Some(Timescale::MICRO);
	let mut consumer = h.track.subscribe(None);
	let mut stream = h.stream().await;
	let res = h.subscriber.clone().recv_group(&mut stream).await;
	assert!(consumer.recv_group().now_or_never().is_none(), "{res:?}");
	assert!(h.track.closed().now_or_never().is_none());
}

/// A joining FETCH's head is the group from its first object, so on a timed track
/// that object sits at the Group ID: one stamped past it is refused before it lands.
#[kio::test]
async fn a_fetched_head_whose_first_object_misses_its_group_id_is_refused() {
	use futures::FutureExt;

	let mut buf = Vec::new();
	crate::coding::Encoder::new(&mut buf, VERSION.into())
		.varint(ietf::FetchHeader::TYPE)
		.unwrap();
	ietf::FetchHeader { request_id: REQUEST }
		.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Zero,
		group: Some(KEY),
		object: Some(3),
		priority: Some(0),
		properties: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
	.unwrap();
	crate::coding::Encoder::new(&mut buf, VERSION.into()).varint(4).unwrap();
	buf.extend_from_slice(b"late");

	let h = Harness::new(Fill::Serving(Some(Timescale::MICRO)), vec![buf]);
	let mut consumer = h.track.subscribe(None);
	let mut stream = h.stream().await;
	let res = h.subscriber.clone().recv_fill(&mut stream).await;
	assert!(
		matches!(res, Err(Error::Stream(crate::StreamError::TimestampMismatch))),
		"{res:?}"
	);
	if let Some(Ok(Some(mut group))) = consumer.recv_group().now_or_never() {
		assert!(
			!matches!(group.read_frame().now_or_never(), Some(Ok(Some(_)))),
			"nothing landed"
		);
	}
}

/// Draining the receive side ends every wait nothing can answer any more: an unknown alias
/// (a bound one still resolves), a fill waiting for SUBSCRIBE_OK, a group fetch waiting for
/// FETCH_OK, and a tail waiting for a fill that never comes.
#[kio::test]
async fn receive_drain_ends_unanswerable_waits() {
	let h = Harness::new(Fill::Done, vec![]);
	let aliases = h.subscriber.state.lock().aliases.consume();
	let mut unknown = Box::pin(resolve_track_alias(&h.subscriber.runtime, aliases.clone(), ALIAS + 1));
	assert!(futures::poll!(unknown.as_mut()).is_pending());
	h.subscriber.settle_control();
	assert!(matches!(
		futures::FutureExt::now_or_never(unknown),
		Some(Err(Error::Stream(crate::StreamError::Cancel)))
	));
	assert!(matches!(resolve_track_alias(&h.subscriber.runtime, aliases, ALIAS).await, Ok(id) if id == REQUEST));

	let timed = Fill::Serving(Some(Timescale::MICRO));
	for (what, fill, stream, fetch) in [
		("fill", Fill::Requested, fill_stream(KEY, &[b"head"]), false),
		("group fetch", Fill::Done, fill_stream(KEY, &[b"head"]), true),
		("tail", timed, tail_stream(KEY, 1, &[b"tail"]), false),
	] {
		let tail = what == "tail";
		let h = Harness::new(fill, vec![stream]);
		if fetch {
			let pending = kio::Producer::new(GroupFetch::Pending);
			h.subscriber.state.lock().group_fetches.insert(REQUEST, pending);
		}
		let mut stream = h.stream().await;
		let mut subscriber = h.subscriber.clone();
		let mut receiving: std::pin::Pin<Box<dyn Future<Output = Result<(), Error>> + '_>> = match tail {
			true => Box::pin(subscriber.recv_group(&mut stream)),
			false => Box::pin(subscriber.recv_fill(&mut stream)),
		};
		assert!(futures::poll!(receiving.as_mut()).is_pending(), "{what}");
		h.subscriber.settle_control();
		let res = futures::FutureExt::now_or_never(receiving).expect(what);
		assert!(
			tail || matches!(res, Err(Error::Stream(crate::StreamError::NotSupported))),
			"{what}: {res:?}"
		);
	}
}

#[kio::test]
async fn receive_drain_preserves_a_buffered_fill_and_tail() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![tail_stream(KEY, 1, &[b"tail"]), fill_stream(KEY, &[b"head"])],
	);
	let mut consumer = h.track.subscribe(None);
	let mut tail = h.stream().await;
	let mut head = h.stream().await;
	let mut tail_subscriber = h.subscriber.clone();
	let mut head_subscriber = h.subscriber.clone();
	let mut receiving = Box::pin(futures::future::join(
		tail_subscriber.recv_group(&mut tail),
		head_subscriber.recv_fill(&mut head),
	));
	assert!(futures::poll!(receiving.as_mut()).is_pending());
	h.subscriber.settle_control();
	let (tail, head) = receiving.await;
	tail.expect("buffered tail");
	head.expect("buffered head");
	let (_, frames) = read_group(&mut consumer).await;
	assert_eq!(
		frames.iter().map(|(_, bytes)| bytes.as_slice()).collect::<Vec<_>>(),
		vec![b"head".as_slice(), b"tail".as_slice()]
	);
}

/// A stream that waits unread for another one pauses: whatever it leaves in the window must give
/// way to the message or head it waits for. Reading it again returns its credit.
#[kio::test]
async fn a_stream_waiting_unread_is_paused() {
	let timed = Fill::Serving(Some(Timescale::MICRO));
	for (what, fill, script) in [
		("alias", Fill::Done, tail_stream(KEY, 0, &[b"tail"])),
		("tail", timed, tail_stream(KEY, 1, &[b"tail"])),
		("fill", Fill::Requested, fill_stream(KEY, &[b"head"])),
		("group fetch", Fill::Done, fill_stream(KEY, &[b"head"])),
	] {
		let h = Harness::new(fill, vec![script]);
		let slot = kio::Producer::new(GroupFetch::Pending);
		match what {
			"alias" => h.subscriber.state.lock().aliases = Default::default(),
			"group fetch" => {
				let slot = slot.clone();
				h.subscriber.state.lock().group_fetches.insert(REQUEST, slot);
			}
			_ => {}
		}
		let session = h.session.clone();
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let (recv, windows) = crate::transport::boxed::test::shaped(recv);
		let mut stream = Reader::new(recv, VERSION);
		{
			let mut subscriber = h.subscriber.clone();
			let mut receiving: std::pin::Pin<Box<dyn Future<Output = Result<(), Error>> + '_>> = match what {
				"alias" | "tail" => Box::pin(subscriber.recv_group(&mut stream)),
				_ => Box::pin(subscriber.recv_fill(&mut stream)),
			};
			assert!(!windows.paused(), "{what}: not before its header");
			assert!(futures::poll!(receiving.as_mut()).is_pending(), "{what}");
			assert!(windows.paused(), "{what}");
		}
		assert!(stream.poll_has_more(&kio::Waiter::noop()).is_ready(), "{what}");
		assert!(!windows.paused(), "{what}: read again");
	}
}

/// A fetch stream can arrive before SUBSCRIBE_OK commits the pending track. It waits
/// for that response instead of looking up a producer that does not exist yet.
#[kio::test]
async fn an_early_fill_waits_for_subscribe_ok() {
	let h = Harness::new(Fill::Requested, vec![fill_stream(KEY, &[b"head-0"])]);
	{
		let mut state = h.subscriber.state.lock();
		state.subscribes.get_mut(&REQUEST).unwrap().producer = None;
	}
	let mut fill = h.stream().await;
	let mut subscriber = h.subscriber.clone();
	let mut receiving = Box::pin(subscriber.recv_fill(&mut fill));
	assert!(futures::poll!(receiving.as_mut()).is_pending());
	{
		let mut state = h.subscriber.state.lock();
		state.subscribes.get_mut(&REQUEST).unwrap().producer = Some(h.track.clone());
	}
	*h.fill.write().ok().unwrap() = Fill::Serving(Some(Timescale::MICRO));
	receiving.await.expect("early fill");
	assert!(matches!(*h.fill.read(), Fill::Ready { .. }));
}

/// A fetch stream answering a subscription that asked for no fill duplicates a group the
/// subscription itself is delivering, so it is refused rather than written.
#[kio::test]
async fn an_unsolicited_fill_is_refused() {
	let h = Harness::new(Fill::Done, vec![fill_stream(KEY, &[b"head-0"])]);
	let mut fill = h.stream().await;

	assert!(matches!(
		h.subscriber.clone().recv_fill(&mut fill).await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

const FETCH: RequestId = RequestId(3);

/// A mid-group subscribe stream waits for the joining FETCH's head and stitches onto it,
/// the same rendezvous a draft-22 fill uses. The FETCH is named by its own request id.
#[kio::test]
async fn a_joining_fetch_stitches_a_mid_group_tail() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			fill_stream_for(FETCH, &[(KEY, &[b"head-0", b"head-1"])]),
			tail_stream(KEY, 2, &[b"tail-2"]),
		],
	)
	.with_joining(FETCH);
	let mut consumer = h.track.subscribe(None);

	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	let mut serve_tail = h.subscriber.clone();
	let mut serve_fill = h.subscriber.clone();
	let (tail, head) = futures::join!(serve_tail.recv_group(&mut tail), serve_fill.recv_fill(&mut fill));
	head.expect("joining fetch");
	tail.expect("tail");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 3);
	assert_eq!(frames[0].1, b"head-0");
	assert_eq!(frames[1].1, b"head-1");
	assert_eq!(frames[2].1, b"tail-2");
}

/// A subscribe stream that starts at object 0 stands alone; the joining FETCH's answer
/// is discarded rather than delivered twice.
#[kio::test]
async fn a_whole_group_stream_discards_the_joining_fetch() {
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![
			tail_stream(KEY, 0, &[b"whole-0"]),
			fill_stream_for(FETCH, &[(KEY, &[b"head-0", b"head-1"])]),
		],
	)
	.with_joining(FETCH);
	let mut consumer = h.track.subscribe(None);

	let mut whole = h.stream().await;
	let mut fill = h.stream().await;

	h.subscriber
		.clone()
		.recv_group(&mut whole)
		.await
		.expect("the whole group");
	assert!(
		h.subscriber.clone().recv_fill(&mut fill).await.is_err(),
		"the fetch cannot create a second producer for a live key"
	);

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY);
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].1, b"whole-0");
}

/// A joining FETCH stream the transport evicts here is this side's cache policy, so the
/// head it was writing frees its frames, while a peer's reset leaves them lent on to a
/// reader that could resume the group elsewhere.
#[kio::test]
async fn only_a_local_eviction_frees_a_joining_fetch_head() {
	for evicted in [false, true] {
		// The head's first object, then the peer goes quiet.
		let session = ScriptedSession::per_stream(vec![fill_stream_for(FETCH, &[(KEY, &[b"head-0"])])]);
		let h = Harness::with_session(Fill::Serving(Some(Timescale::MICRO)), session, Some(Timescale::MICRO))
			.with_joining(FETCH);
		let mut fill = h.stream().await;
		let mut serving = h.subscriber.clone();
		let mut recv = std::pin::pin!(serving.recv_fill(&mut fill));
		assert!(futures::poll!(&mut recv).is_pending());
		let head = h
			.track
			.consume()
			.fetch_group(KEY, None)
			.await
			.expect("the head is open");
		let lends = head.lends();
		h.session.close(match evicted {
			true => crate::lite::test_transport::Close::Evicted,
			false => crate::lite::test_transport::Close::ResetStream(0),
		});
		assert!(recv.await.is_err());
		assert_eq!(lends(), !evicted, "evicted={evicted}");
	}
}

/// A later object's Group ID field is a delta: 7 then 8 is 0, not 8.
#[test]
fn a_later_fetch_group_field_is_a_delta() {
	assert_eq!(resolve_fetch_group(Some(7), Some(0)).unwrap(), Some(8));
	assert_eq!(resolve_fetch_group(Some(7), Some(1)).unwrap(), Some(9));
}

/// A joining FETCH carries the one group its subscription joins, so a second group on
/// it is refused rather than published as a head no tail continues.
#[kio::test]
async fn a_joining_fetch_spanning_several_groups_is_refused() {
	let groups: &[(u64, &[&[u8]])] = &[(9, &[b"g9-0"]), (10, &[b"g10-0"])];
	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill_stream_for(FETCH, groups)],
	)
	.with_joining(FETCH);
	let mut fill = h.stream().await;
	assert!(matches!(
		h.subscriber.clone().recv_fill(&mut fill).await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// The first object on a fetch stream has no prior object, so leaving any field to
/// the prior one is a violation, not "the requested group, from its start".
#[kio::test]
async fn a_group_fetch_refuses_a_first_object_that_inherits() {
	use ietf::FetchSubgroup::{Prior, Zero};
	let header = |group, object, subgroup, priority| ietf::FetchObject::Object {
		subgroup,
		group,
		object,
		priority,
		properties: None,
	};
	let headers = [
		// Both IDs omitted: "the requested group, from its start" is exactly the bug.
		header(None, None, Zero, Some(0)),
		header(Some(KEY), None, Zero, Some(0)),
		header(Some(KEY), Some(0), Prior, Some(0)),
		header(Some(KEY), Some(0), Zero, None),
	];

	for version in [VERSION] {
		for header in &headers {
			let mut buf = Vec::new();
			header
				.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
				.unwrap();
			crate::coding::Encoder::new(&mut buf, version.into())
				.varint(1u64)
				.unwrap();
			buf.extend_from_slice(b"a");

			let mut run = GroupFetchRun::new(version, buf.to_vec()).await;
			let res = run.recv_objects().await;
			assert!(
				matches!(res, Err(Error::ProtocolViolation)),
				"{version} {header:?}: {res:?}"
			);
		}
	}
}

/// A fetched object on a timed track needs no Timestamp: it takes its group's key.
#[kio::test]
async fn an_unstamped_fetched_object_is_accepted() {
	let mut run = GroupFetchRun::new(VERSION, group_fetch_objects(KEY, 0, &[b"a"])).await;
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"timed",
		track::Info::default().with_timescale(Timescale::MICRO),
	);
	run.track = track.clone();
	let (slot, _) = run.slot(Some(Timescale::MICRO), None).await;
	run.subscriber.recv_group_fetch(&mut run.stream, slot).await.unwrap();
	assert!(futures::FutureExt::now_or_never(track.closed()).is_none());
}

/// FETCH_OK's End Location inside the group bounds the stream: one that runs past it
/// fails the group instead of caching it. On every draft it is the range covered, not a
/// promise of every object before it: a stream that FINs short is whole, since timestamp
/// Object IDs skip ticks (draft-18 section 10.13, draft-22 section 9.11).
#[kio::test]
async fn a_group_fetch_stays_within_its_end_location() {
	const END: u64 = 3;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (count, complete) in [(2, true), (3, true), (4, false)] {
			let payloads: Vec<&[u8]> = [b"a", b"b", b"c", b"d"][..count].iter().map(|p| &p[..]).collect();
			let mut run = GroupFetchRun::new(version, group_fetch_objects(KEY, 0, &payloads)).await;

			let (slot, fetch) = run.slot(None, Some(END)).await;
			let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
			assert_eq!(res.is_ok(), complete, "{version} {count} objects: {res:?}");
			assert!(futures::FutureExt::now_or_never(run.track.closed()).is_none());

			let mut read = 0;
			let end = match fetch.await {
				Ok(mut consumer) => loop {
					match consumer.read_frame().await {
						Ok(Some(_)) => read += 1,
						Ok(None) => break Ok(read),
						Err(err) => break Err(err),
					}
				},
				Err(err) => Err(err),
			};
			match complete {
				true => assert_eq!(end.expect("a complete group"), count as u64, "{version}"),
				false => assert!(end.is_err(), "{version} {count} objects: the group must fail, not end"),
			}
		}
	}
}

/// A stream that FINs before the group its End Location bounds, with no objects or after
/// an earlier group, refuses the bounded group for now on every draft, since objects past
/// the bound may still be written.
#[kio::test]
async fn a_range_fetch_refuses_an_unreached_bounded_group() {
	let last = KEY + 2;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for objects in [Vec::new(), group_fetch_objects(KEY, 0, &[b"a"])] {
			let empty = objects.is_empty();
			let mut run = GroupFetchRun::new(version, objects).await;
			let dynamic = run.track.requests();
			let consumer = run.track.consume();
			run.track.start_at(last + 1).unwrap();
			run.track.create_empty((last + 1).into()).unwrap().finish().unwrap();
			// From group 0, which a time start names whatever is held, so the history below
			// the feed is asked as a miss rather than looked up.
			let mut reading = consumer
				.subscribe(Some(
					track::Subscription::default()
						.with_range(0..last + 1)
						.ordered(crate::track::Order::Ascending)
						.with_max(None),
				))
				.await
				.unwrap();
			assert!(futures::FutureExt::now_or_never(reading.recv_group()).is_none());
			let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
			let bounded = consumer.fetch_group(last, None);
			let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
				fill: std::sync::Arc::new(fill),
				timing: None,
				first: 0,
				last,
				start: 0,
				end: Some(2),
				require_group_end: false,
			}));
			let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
			assert!(res.is_ok(), "{version} empty={empty}: {res:?}");
			let bounded = kio::clock::timeout(Duration::from_secs(1), bounded)
				.await
				.expect("refused");
			assert!(
				matches!(bounded, Err(Error::Stream(crate::StreamError::NotFound))),
				"{version} empty={empty}: {:?}",
				bounded.err()
			);
		}
	}
}

/// One untimed fetch object whose Group ID field is `group` as the stream spells it.
fn fetch_object(version: Version, group: u64, object: u64, payload: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Zero,
		group: Some(group),
		object: Some(object),
		priority: Some(0),
		properties: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
	.unwrap();
	crate::coding::Encoder::new(&mut buf, version.into())
		.varint(payload.len() as u64)
		.unwrap();
	buf.extend_from_slice(payload);
	buf
}

/// An End of Range for `reason`, its fields as the stream spells them.
fn end_of_range(version: Version, reason: u64, group: u64, object: u64) -> Vec<u8> {
	let mut buf = Vec::new();
	ietf::FetchObject::EndOfRange { reason, group, object }
		.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf
}

/// A range FETCH's End of Non-Existent Range proves the groups it closes never produced, so
/// readers pass over them as skips, and one closing the rest of the group being written ends
/// that group whole. Any other End of Range only refuses its groups for now.
#[kio::test]
async fn a_range_fetch_end_of_range_skips_only_groups_never_produced() {
	const NONEXISTENT: u64 = 0x8C;
	const UNKNOWN: u64 = 0x10C;
	let last = KEY + 3;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (reason, reach, skipped) in [(NONEXISTENT, KEY + 2, 2), (UNKNOWN, KEY + 2, 0), (NONEXISTENT, KEY, 0)] {
			// Draft-23 spells an End of Range against the prior entry.
			let group = match version {
				Version::Draft23 => reach - KEY,
				_ => reach,
			};
			let mut objects = fetch_object(version, KEY, 0, b"a");
			objects.extend(end_of_range(version, reason, group, 1));
			// A later object's Group ID is a delta past the range's group.
			objects.extend(fetch_object(version, last - reach - 1, 0, b"b"));
			let mut run = GroupFetchRun::new(version, objects).await;
			let dynamic = run.track.requests();
			let consumer = run.track.consume();
			run.track.start_at(last + 1).unwrap();
			run.track.create_empty((last + 1).into()).unwrap().finish().unwrap();
			// From group 0, which a time start names whatever is held, so the history below
			// the feed is asked as a miss rather than looked up.
			let mut reading = consumer
				.subscribe(Some(
					track::Subscription::default()
						.with_range(0..last + 1)
						.ordered(crate::track::Order::Ascending)
						.with_max(None),
				))
				.await
				.unwrap();
			assert!(futures::FutureExt::now_or_never(reading.recv_group()).is_none());
			let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
			let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
				fill: std::sync::Arc::new(fill),
				timing: None,
				first: 0,
				last,
				start: 0,
				end: None,
				require_group_end: false,
			}));
			let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
			let case = format!("{version} reason={reason:#x} reach={reach}");
			assert!(res.is_ok(), "{case}: {res:?}");
			assert_eq!(consumer.skipped_below(last), skipped, "{case}");
			let first = consumer.peek_group(KEY).expect("the first group is cached");
			assert!(first.is_finished(), "{case}");
			assert!(consumer.peek_group(last).is_some(), "{case}");
		}
	}
}

/// One Object published as a datagram, as a fetch stream may carry it.
fn datagram_object(key: u64) -> Vec<u8> {
	let mut properties = Vec::new();
	let w = &mut Encoder::new(&mut properties, VERSION.into());
	ietf::encode_object_time(w, timestamp(0), Timescale::MICRO).unwrap();
	let mut buf = Vec::new();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Datagram,
		group: Some(key),
		object: Some(0),
		priority: Some(0),
		properties: Some(properties),
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
	.unwrap();
	crate::coding::Encoder::new(&mut buf, VERSION.into()).varint(1).unwrap();
	buf.extend_from_slice(b"d");
	buf
}

/// A stream track takes no datagrams, so a group fetch answered with a datagram Object
/// drops its group, caching nothing, and reads on past its payload.
#[kio::test]
async fn a_group_fetch_drops_a_datagram_group() {
	let mut run = GroupFetchRun::new(VERSION, datagram_object(KEY)).await;
	let (slot, fetch) = run.slot(None, None).await;

	let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
	assert!(res.is_ok(), "{res:?}");
	assert!(matches!(fetch.await, Err(Error::Stream(crate::StreamError::NotFound))));
	assert!(run.track.consume().peek_group(KEY).is_none(), "nothing is cached");
}

/// A refused multi-group FETCH names every owed group dropped, without retrying
/// each group or ending the live track. This exercises the wire refusal decoder.
#[kio::test]
async fn a_refused_range_fetch_reports_every_owed_group_dropped() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut refusal = Vec::new();
		let mut writer = Encoder::new(&mut refusal, version.into());
		writer.varint(ietf::RequestError::ID).unwrap();
		ietf::RequestError {
			error_code: request::NOT_SUPPORTED,
			reason_phrase: "FETCH spans more than one group".into(),
			retry_interval: 0,
		}
		.encode(&mut writer, version)
		.unwrap();
		let session = ScriptedSession::per_stream_eof(vec![vec![], refusal]);
		let mut run = GroupFetchRun::with_session(version, session.clone()).await;
		let now = kio::clock::now();
		run.track.broadcast().pool.poll(now, &kio::Waiter::noop());
		run.track.received();
		run.track.start_at(3).unwrap();
		run.track.create_empty(3u64.into()).unwrap().finish().unwrap();
		let requests = run.track.requests();
		// From group 0, which a time start names whatever is held.
		let mut reader = run
			.track
			.subscribe(track::Subscription::default().with_range(0..3).with_max(None));
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_drop(&waiter).is_pending());
		assert!(reader.poll_recv_group(&waiter).is_pending());
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("{version}: missing history was not requested");
		};
		assert_eq!((fill.start().group, fill.end()), (0, 3));
		run.subscriber
			.clone()
			.run_group_fetch(Path::from_static("broadcast"), "video".into(), fill, None)
			.await;
		// The peer may still deliver a late subgroup stream during the arrival grace.
		run.track
			.broadcast()
			.pool
			.poll(now.saturating_add(crate::ledger::GRACE), &waiter);
		assert_eq!(
			reader.poll_drop(&waiter),
			Poll::Ready((0..3, crate::track::Hole::Drop)),
			"{version}"
		);
		assert!(reader.poll_drop(&waiter).is_pending(), "each drop is reported once");
		assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
		assert!(!run.track.is_closed(), "the live track survives");
		// The harness opened its unused data stream, then the one range FETCH.
		assert_eq!(session.log.bi_opens(), 2, "no per-group fallback");
	}
}

/// A refused range answers the run as asked, not a group a fetch asked for alone that
/// joined it: that group stays owed for a FETCH of its own, which our publisher serves.
#[kio::test]
async fn a_refused_range_leaves_a_group_fetched_alone_owed() {
	let version = Version::Draft22;
	let mut refusal = Vec::new();
	let mut writer = Encoder::new(&mut refusal, version.into());
	writer.varint(ietf::RequestError::ID).unwrap();
	ietf::RequestError {
		error_code: request::NOT_SUPPORTED,
		reason_phrase: "FETCH spans more than one group".into(),
		retry_interval: 0,
	}
	.encode(&mut writer, version)
	.unwrap();
	let session = ScriptedSession::per_stream_eof(vec![vec![], refusal]);
	let mut run = GroupFetchRun::with_session(version, session.clone()).await;
	run.track.broadcast().pool.poll(kio::clock::now(), &kio::Waiter::noop());
	run.track.received();
	run.track.start_at(3).unwrap();
	run.track.create_empty(3u64.into()).unwrap().finish().unwrap();
	let requests = run.track.requests();
	let mut reader = run
		.track
		.subscribe(track::Subscription::default().with_range(0..3).with_max(None));
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("missing history was not requested");
	};
	let mut fetching = run.track.consume().fetch_group(1, None);
	assert!(
		futures::FutureExt::now_or_never(&mut fetching).is_none(),
		"joins the range"
	);
	assert_eq!(fill.first_alone(0..3), Some(1));

	let fill = std::sync::Arc::new(fill);
	let timing = Later::Known(None);
	let mut fetch = FetchRun::new(
		run.subscriber.clone(),
		Path::from_static("broadcast"),
		"video".into(),
		fill.clone(),
		0..3,
		timing,
		None,
	);
	kio::wait(|waiter| fetch.poll(waiter)).await;
	assert!(fetch.spared, "the run may come back without being left unanswered");
	assert_eq!(fill.wanted(), Some(1), "only the group fetched alone is still owed");
	assert!(
		futures::FutureExt::now_or_never(&mut fetching).is_none(),
		"the refusal does not answer it"
	);
}

/// A third-party publisher may answer a range even though ours refuses it. The subscriber
/// caches the supplied groups and reports the gaps between them as misses.
#[kio::test]
async fn a_range_fetch_caches_the_groups_with_the_groups_between_dropped() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut objects = group_fetch_objects(4, 0, &[b"4-0", b"4-1"]);
		// Later Group IDs are deltas, so 1 advances from group 4 to group 6.
		objects.extend(group_fetch_objects(1, 0, &[b"6-0", b"6-1"]));
		let mut run = GroupFetchRun::new(version, objects).await;
		let dynamic = run.track.requests();
		let consumer = run.track.consume();
		run.track.start_at(7).unwrap();
		run.track.create_empty(7u64.into()).unwrap().finish().unwrap();
		// From group 0, which a time start names whatever is held, so the history below
		// the feed is asked as a miss rather than looked up.
		let mut reading = consumer
			.subscribe(Some(
				track::Subscription::default()
					.with_range(0..7)
					.ordered(crate::track::Order::Ascending)
					.with_max(None),
			))
			.await
			.unwrap();
		assert!(futures::FutureExt::now_or_never(reading.recv_group()).is_none());
		let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
		assert_eq!(
			(fill.start().group, fill.end()),
			(0, 7),
			"{version}: one fill for the run"
		);
		// Readers of the missing groups join that fill.
		let missing = [3, 5].map(|key| consumer.fetch_group(key, None));
		let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
			fill: std::sync::Arc::new(fill),
			timing: None,
			first: 0,
			last: 6,
			start: 0,
			end: None,
			require_group_end: false,
		}));
		let res = kio::clock::timeout(
			Duration::from_secs(1),
			run.subscriber.recv_group_fetch(&mut run.stream, slot),
		)
		.await
		.expect("recv");
		assert!(res.is_ok(), "{version}: {res:?}");
		assert_eq!(consumer.cached_groups(0..7), [4, 6], "{version}");
		for key in [4, 6] {
			let mut group = consumer.fetch_group(key, None).await.unwrap();
			for object in 0..2 {
				let frame = group.read_frame().await.unwrap().unwrap();
				assert_eq!(
					frame.payload.as_ref(),
					format!("{key}-{object}").as_bytes(),
					"{version}"
				);
			}
			assert!(group.read_frame().await.unwrap().is_none(), "{version}");
		}
		for fetched in missing {
			let fetched = kio::clock::timeout(Duration::from_secs(1), fetched)
				.await
				.expect("dropped");
			assert!(
				matches!(fetched, Err(Error::Stream(crate::StreamError::NotFound))),
				"{version}: {:?}",
				fetched.err()
			);
		}
	}
}

/// A fill answered with a datagram Object is refused the same way. Only the fill goes:
/// the subscription keeps delivering the groups after it.
#[kio::test]
async fn a_datagram_fill_fails_only_the_fill() {
	let mut fill = Vec::new();
	crate::coding::Encoder::new(&mut fill, VERSION.into())
		.varint(ietf::FetchHeader::TYPE)
		.unwrap();
	ietf::FetchHeader { request_id: REQUEST }
		.encode(&mut crate::coding::Encoder::new(&mut fill, VERSION.into()), VERSION)
		.unwrap();
	fill.extend(datagram_object(KEY));

	let h = Harness::new(
		Fill::Serving(Some(Timescale::MICRO)),
		vec![fill, tail_stream(KEY + 1, 0, &[b"next"])],
	);
	let mut consumer = h.track.subscribe(None);
	let mut fill = h.stream().await;
	let mut tail = h.stream().await;

	assert!(matches!(
		h.subscriber.clone().recv_fill(&mut fill).await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	h.subscriber
		.clone()
		.recv_group(&mut tail)
		.await
		.expect("the subscription carries on");

	let (key, frames) = read_group(&mut consumer).await;
	assert_eq!(key, KEY + 1);
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].1, b"next");
}

/// A group fetch's objects after the FETCH_HEADER: the first one names the group and
/// `start`, and every later one is the next object.
fn group_fetch_objects(key: u64, start: u64, payloads: &[&[u8]]) -> Vec<u8> {
	let mut buf = Vec::new();
	for (index, payload) in payloads.iter().enumerate() {
		let first = index == 0;
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: first.then_some(key),
			object: first.then_some(start),
			priority: first.then_some(0),
			properties: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
		crate::coding::Encoder::new(&mut buf, VERSION.into())
			.varint(payload.len() as u64)
			.unwrap();
		buf.extend_from_slice(payload);
	}
	buf.to_vec()
}

/// One of draft-23's indicators, as the fetch stream carries it.
fn group_end(track: bool) -> Vec<u8> {
	let version = Version::Draft23;
	let mut buf = Vec::new();
	ietf::FetchObject::EndOfGroup { track }
		.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf
}

/// Draft-23 has no End Of Track in the answer: the fetch stream follows the track's last
/// object with End of Track, which declares the track's end as FETCH_OK's flag did. End
/// of Group declares nothing about the track.
#[kio::test]
async fn an_end_of_track_on_a_fetch_stream_ends_the_track() {
	for track in [false, true] {
		let objects = [group_fetch_objects(KEY, 0, &[b"a", b"b"]), group_end(track)].concat();
		let mut run = GroupFetchRun::new(Version::Draft23, objects).await;

		let mut group = run.recv_cached(None, None).await.expect("the group is cached");
		for _ in 0..2 {
			assert!(group.read_frame().await.unwrap().is_some());
		}
		assert!(group.read_frame().await.unwrap().is_none());
		assert_eq!(
			run.track.consume().final_key(),
			track.then_some(KEY + 1),
			"End of Track: {track}"
		);
	}
}

#[kio::test]
async fn a_cached_fetch_still_observes_group_fin() {
	let version = Version::Draft23;
	for size in [0u64, 1] {
		let fin = crate::ietf::object::group_fin(KEY, None, KEY + 40, version, None).unwrap();
		let mut objects = Vec::new();
		let mut encoder = Encoder::new(&mut objects, version.into());
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: Some(KEY),
			object: Some(fin.id),
			priority: Some(0),
			properties: Some(fin.properties.block.unwrap().bytes.to_vec()),
		}
		.encode(&mut encoder, version)
		.unwrap();
		encoder.varint(size).unwrap();
		objects.resize(objects.len() + size as usize, 0);
		let mut run = GroupFetchRun::new(version, objects).await;
		run.track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed().with_timescale(Timescale::MILLI).with_max_age(None),
		);
		let (slot, fetch) = run.slot(Some(Timescale::MILLI), Some(41)).await;
		let fill = {
			let Ok(mut state) = slot.write() else { unreachable!() };
			let GroupFetch::Ready(range) = &mut *state else {
				unreachable!()
			};
			range.require_group_end = true;
			range.fill.clone()
		};
		fill.accept(KEY, None).unwrap().unwrap().finish_at(KEY + 40).unwrap();
		assert_eq!(fetch.await.unwrap().end(), Some(KEY + 40));
		let result = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
		assert_eq!(result.is_ok(), size == 0, "{result:?}");
	}
}

#[kio::test]
async fn a_draft23_whole_group_fetch_at_largest_object_needs_a_group_end() {
	let version = Version::Draft23;
	for marker in [None, Some(false), Some(true)] {
		let mut objects = group_fetch_objects(KEY, 0, &[b"a", b"b"]);
		if let Some(track) = marker {
			objects.extend(group_end(track));
		}
		let mut run = GroupFetchRun::new(version, objects).await;
		let dynamic = run.track.requests();
		let track = run.track.consume();
		let mut fetching = track.fetch_group(KEY, None);
		assert!(futures::poll!(&mut fetching).is_pending());
		let fill = dynamic.requested_fill().await.unwrap().unwrap();
		let fetch = FetchRun::new(
			run.subscriber.clone(),
			Path::from_static("broadcast"),
			"video".into(),
			std::sync::Arc::new(fill),
			KEY..KEY + 1,
			Later::Known(None),
			None,
		);
		let stream = Stream::open(&run.subscriber.session, version).await.unwrap();
		let registered = GroupFetchEntry::new(&run.subscriber.state, RequestId(0), fetch.slot.clone());
		let largest = ietf::Location { group: KEY, object: 1 };
		let accepted = fetch.answered(
			FetchRequest { stream, registered },
			ietf::FetchOk {
				end_of_track: false,
				end_location: largest,
				largest: Some(largest),
				properties: Default::default(),
			},
			None,
		);
		assert!(matches!(accepted, FetchRunStep::Receive { .. }));
		let res = run
			.subscriber
			.recv_group_fetch(&mut run.stream, fetch.slot.clone())
			.await;
		if marker.is_some() {
			res.unwrap();
			let mut group = fetching.await.unwrap();
			for payload in [b"a", b"b"] {
				assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), payload);
			}
			assert!(group.read_frame().await.unwrap().is_none());
		} else {
			assert!(matches!(res, Err(Error::Stream(crate::StreamError::NotFound))));
			assert!(
				track.peek_group(KEY).is_none(),
				"an incomplete group cannot be served from cache"
			);
		}
	}
}

/// Past an End of Group the group takes no more objects, and a fetch stream cannot
/// start with one. Drafts before 23 have no such indicator at all.
#[kio::test]
async fn an_end_of_group_closes_its_group_to_later_objects() {
	// Each object written on its own names its group; the second one here does not.
	let pair = group_fetch_objects(KEY, 0, &[b"a", b"b"]);
	let first = group_fetch_objects(KEY, 0, &[b"a"]);
	let second = pair[first.len()..].to_vec();
	let continued = [first, group_end(false), second].concat();
	let mut run = GroupFetchRun::new(Version::Draft23, continued).await;
	let res = run.recv_objects().await;
	assert!(matches!(res, Err(Error::ProtocolViolation)), "{res:?}");

	let mut run = GroupFetchRun::new(Version::Draft23, group_end(false)).await;
	let res = run.recv_objects().await;
	assert!(matches!(res, Err(Error::ProtocolViolation)), "{res:?}");

	let ended = [group_fetch_objects(KEY, 0, &[b"a"]), group_end(false)].concat();
	let mut run = GroupFetchRun::new(VERSION, ended).await;
	assert!(run.recv_objects().await.is_err(), "draft-22 has no End of Group");
}

/// A timed group recovered from frame 2 asks from Object ID 0 and drops the
/// frames before it, so its copy starts at the first ID it kept, not at 0: a FETCH from
/// below that ID must not be served from it.
#[kio::test]
async fn a_timed_fetch_from_a_later_frame_starts_its_copy_at_the_first_kept_id() {
	let version = Version::Draft23;
	let mut objects = Vec::new();
	// Each later object names its ID as a delta past the prior one, less draft-23's bias of 2.
	for (prior, id, payload) in [(None, 0u64, b"a"), (Some(0), 33, b"b"), (Some(33), 66, b"c")] {
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: prior.is_none().then_some(KEY),
			object: Some(prior.map_or(id, |prior| id - prior - 2)),
			priority: prior.is_none().then_some(0),
			properties: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
		.unwrap();
		crate::coding::Encoder::new(&mut objects, version.into())
			.varint(1u64)
			.unwrap();
		objects.extend_from_slice(payload);
	}
	objects.extend(group_end(false));
	let mut run = GroupFetchRun::new(version, objects).await;
	let mut info = track::Info::timed().with_timescale(Timescale::MILLI).with_max_age(None);
	info.properties = Some(std::sync::Arc::new(crate::model::object::TrackProperties {
		version,
		values: Vec::new(),
	}));
	run.track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "video", info);

	let dynamic = run.track.requests();
	let mut fetch = Box::pin(run.track.consume().fetch_group(
		KEY,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	let fill = dynamic
		.requested_fill()
		.await
		.expect("group request")
		.expect("a live track");
	let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
		fill: std::sync::Arc::new(fill),
		timing: Some(Timescale::MILLI),
		first: KEY,
		last: KEY,
		start: 0,
		end: None,
		require_group_end: false,
	}));
	run.subscriber
		.recv_group_fetch(&mut run.stream, slot)
		.await
		.expect("recv");

	let mut group = fetch.await.expect("the group is cached");
	let wire = group.wire().expect("relayed");
	assert_eq!((wire.first_object, wire.first_id, wire.fetchable()), (false, 66, true));
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"c");
	assert!(group.read_frame().await.unwrap().is_none());
}

/// End of Group finishes its group at once, so a stream that stalls after it leaves the
/// group whole rather than open until the next group or the stream's end.
#[kio::test]
async fn an_end_of_group_finishes_its_group_before_the_stream_ends() {
	let objects = [group_fetch_objects(KEY, 0, &[b"a", b"b"]), group_end(false)].concat();
	let mut run = GroupFetchRun::stalled(Version::Draft23, objects).await;
	let (slot, fetch) = run.slot(None, None).await;
	let mut receiving = run.subscriber.clone();
	let mut receive = std::pin::pin!(receiving.recv_group_fetch(&mut run.stream, slot.clone()));
	assert!(futures::poll!(&mut receive).is_pending());
	assert!(matches!(&*slot.read(), GroupFetch::Receiving(None)));

	let mut group = fetch.await.expect("the group is cached");
	for _ in 0..2 {
		assert!(group.read_frame().await.unwrap().is_some());
	}
	let end = futures::poll!(std::pin::pin!(group.read_frame()));
	assert!(matches!(end, Poll::Ready(Ok(None))), "{end:?}");
}

/// A group aborted under a stalled fetch stream, as by eviction, ends the run with its
/// error instead of leaving the run's readers waiting on the stream.
#[kio::test]
async fn a_group_aborted_under_a_stalled_fetch_ends_the_run() {
	let mut run = GroupFetchRun::stalled(VERSION, group_fetch_objects(KEY, 0, &[b"0"])).await;
	let (slot, _fetch) = run.slot(None, None).await;
	let mut receiving = run.subscriber.clone();
	let mut receive = std::pin::pin!(receiving.recv_group_fetch(&mut run.stream, slot.clone()));
	assert!(futures::poll!(&mut receive).is_pending());
	let group = match &*slot.read() {
		GroupFetch::Receiving(Some(group)) => group.clone(),
		_ => panic!("the group is being written"),
	};
	group.abort_open(Error::Stream(crate::StreamError::Evicted));
	assert!(matches!(receive.await, Err(Error::Stream(crate::StreamError::Evicted))));
}

/// A FETCH stream the transport evicts here is this side's cache policy, so the copy it was
/// writing frees its frames, while a peer's reset leaves them lent on to a reader that could
/// resume the group elsewhere.
#[kio::test]
async fn only_a_local_eviction_frees_a_fetched_copy() {
	for evicted in [false, true] {
		let mut run = GroupFetchRun::stalled(VERSION, group_fetch_objects(KEY, 0, &[b"0"])).await;
		let (slot, fetch) = run.slot(None, None).await;
		let session = run.session.clone();
		let mut receiving = run.subscriber.clone();
		let mut receive = std::pin::pin!(receiving.recv_group_fetch(&mut run.stream, slot.clone()));
		assert!(futures::poll!(&mut receive).is_pending());
		let lends = fetch.await.expect("the group is cached").lends();
		session.close(match evicted {
			true => crate::lite::test_transport::Close::Evicted,
			false => crate::lite::test_transport::Close::ResetStream(0),
		});
		assert!(receive.await.is_err());
		assert_eq!(lends(), !evicted, "evicted={evicted}");
	}
}

#[kio::test]
async fn internal_group_fetch_setup_cancellation_is_cancel() {
	let mut run = GroupFetchRun::new(VERSION, Vec::new()).await;
	let slot = kio::Producer::new(GroupFetch::Pending);
	let entry = GroupFetchEntry::new(&run.subscriber.state, RequestId(23), slot.clone());
	let mut receiving = run.subscriber.clone();
	let mut receive = std::pin::pin!(receiving.recv_group_fetch(&mut run.stream, slot));
	assert!(futures::poll!(&mut receive).is_pending());
	drop(entry);
	assert!(matches!(receive.await, Err(Error::Stream(crate::StreamError::Cancel))));
}

/// A subscriber reading one scripted group fetch stream, already past its header.
struct GroupFetchRun {
	subscriber: Subscriber,
	stream: Reader<crate::transport::boxed::RecvStream, Version>,
	track: track::Producer,
	/// The scripted peer, which can still end the stream once it went quiet.
	session: ScriptedSession,
	_tasks: (Tasks, TaskSet),
}

impl GroupFetchRun {
	async fn new(version: Version, objects: Vec<u8>) -> Self {
		Self::with_session(version, ScriptedSession::per_stream_eof(vec![objects])).await
	}

	/// A stream that goes quiet after `objects` rather than ending.
	async fn stalled(version: Version, objects: Vec<u8>) -> Self {
		Self::with_session(version, ScriptedSession::per_stream(vec![objects])).await
	}

	async fn with_session(version: Version, session: ScriptedSession) -> Self {
		let tasks = TaskSet::new();
		let subscriber = Subscriber::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer::PeerSetup::default(),
			crate::Hop::new(1).unwrap(),
			None,
			version,
			tasks.0.clone(),
			Default::default(),
		);
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::default().with_timescale(None).with_max_age(None),
		);

		Self {
			subscriber,
			stream: Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
			track,
			session,
			_tasks: tasks,
		}
	}

	/// Queue the cache miss through the same request state as a wire FETCH, answered
	/// through group `KEY`'s object `end` when set. The fetch resolves once the stream
	/// writes the group.
	async fn slot(
		&self,
		timescale: Option<Timescale>,
		end: Option<u64>,
	) -> (
		kio::Producer<GroupFetch>,
		std::pin::Pin<Box<kio::Pending<track::Fetching>>>,
	) {
		let dynamic = self.track.requests();
		let mut fetch = Box::pin(self.track.consume().fetch_group(KEY, None));
		assert!(futures::poll!(fetch.as_mut()).is_pending());
		let fill = dynamic
			.requested_fill()
			.await
			.expect("group request")
			.expect("a live track");
		let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
			fill: std::sync::Arc::new(fill),
			timing: timescale,
			first: KEY,
			last: KEY,
			start: 0,
			end,
			require_group_end: false,
		}));
		(slot, fetch)
	}

	/// Decode the stream as the answer for group `KEY`.
	async fn recv_objects(&mut self) -> Result<(), Error> {
		let (slot, _fetch) = self.slot(None, None).await;
		self.subscriber.recv_group_fetch(&mut self.stream, slot).await
	}

	/// Decode the stream as the answer for group `KEY` through the exclusive object
	/// `end`, in `timescale`, and read back the group it cached.
	async fn recv_cached(&mut self, end: Option<u64>, timescale: Option<Timescale>) -> Result<group::Consumer, Error> {
		let (slot, fetch) = self.slot(timescale, end).await;
		self.subscriber.recv_group_fetch(&mut self.stream, slot).await?;
		fetch.await
	}
}

/// A join cancelled before its head lands leaves streams behind until the publisher's reset
/// arrives, and a rejoin's own streams can overtake that reset. Whatever the first join left
/// must not hold the group: the rejoin gets it whole.
#[kio::test]
async fn a_rejoin_gets_a_group_its_cancelled_join_left_behind() {
	const REJOIN: RequestId = RequestId(100);
	const REJOIN_FETCH: RequestId = RequestId(102);
	let left = [
		(
			"a tail whose object lands late",
			tail_stream(KEY, 1, &[b"late-1"]),
			false,
			false,
		),
		("a tail that ends empty", tail_stream(KEY, 1, &[]), false, true),
		("a head cut partway", fill_stream(KEY, &[b"head-0"]), true, false),
	];
	for (left, script, head, ends) in left {
		for joining in [false, true] {
			let case = format!("{left}, joining FETCH: {joining}");
			let script = match (head, joining) {
				(true, true) => fill_stream_for(FETCH, &[(KEY, &[b"head-0"])]),
				_ => script.clone(),
			};
			let request = match joining {
				true => REJOIN_FETCH,
				false => REJOIN,
			};
			let scripts = vec![script, fill_stream_for(request, &[(KEY, &[b"head-0"])])];
			// Streams that never end leave the first join's open past the cancel. The rejoin's
			// head ends either way.
			let session = match ends {
				true => ScriptedSession::per_stream_eof(scripts),
				false => ScriptedSession::per_stream(scripts),
			};
			let mut h = Harness::with_session(Fill::Serving(Some(Timescale::MICRO)), session, Some(Timescale::MICRO))
				.with_largest(KEY);
			if joining {
				h = h.with_joining(FETCH);
			}

			let mut stale = h.stream().await;
			let mut stale_sub = h.subscriber.clone();
			let mut stale: std::pin::Pin<Box<dyn Future<Output = Result<(), Error>>>> = match head {
				true => Box::pin(async move { stale_sub.recv_fill(&mut stale).await }),
				false => Box::pin(async move { stale_sub.recv_group(&mut stale).await }),
			};
			assert!(futures::poll!(&mut stale).is_pending(), "{case}");
			h.subscriber.remove_subscribe(REQUEST).expect("subscribed");
			let _ = futures::poll!(&mut stale);

			let fill = kio::Producer::new(Fill::Serving(Some(Timescale::MICRO)));
			{
				let mut state = h.subscriber.state.lock();
				state.subscribes.insert(
					REJOIN,
					TrackState {
						timing: Some(Timescale::MICRO),
						fill_largest: Some(KEY),
						fetch_id: joining.then_some(REJOIN_FETCH),
						..TrackState::new(h.track.clone(), Path::from_static("broadcast"), fill.clone())
					},
				);
				if joining {
					state.fetches.insert(REJOIN_FETCH, FillRequest::Joining(REJOIN));
				}
			}
			let mut consumer = h.track.subscribe(None);
			let mut rejoined = h.stream().await;
			let mut serving = h.subscriber.clone();
			let mut recv = Box::pin(serving.recv_fill(&mut rejoined));
			let polled = futures::poll!(&mut recv);
			assert!(!matches!(polled, Poll::Ready(Err(_))), "{case}: {polled:?}");
			let mut group = consumer.recv_group().await.unwrap().unwrap();
			assert_eq!(group.start, KEY, "{case}");
			let frame = group.read_frame().await.expect(&case).expect(&case);
			assert_eq!(frame.payload, b"head-0".as_ref(), "{case}");
		}
	}
}

/// One entry of a scripted fill, by absolute Location.
#[derive(Clone, Copy)]
enum FillEntry {
	Object(u64, u64),
	/// An End of Range, its Locations never produced when the flag is set.
	Range(u64, u64, bool),
}

/// Object ID through the end of a group, as our publisher spells an End of Range.
const WHOLE: u64 = (1 << 62) - 1;

fn fill_entries(version: Version, entries: &[FillEntry]) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut prior: Option<(u64, u64)> = None;
	// Nothing carries over from an End of Range, so the object after one spells every field.
	let mut inherits = false;
	for &entry in entries {
		let w = &mut Encoder::new(&mut buf, version.into());
		match entry {
			FillEntry::Object(group, object) => {
				let same = prior.is_some_and(|(prior, _)| prior == group);
				ietf::FetchObject::Object {
					subgroup: ietf::FetchSubgroup::Zero,
					group: (!same).then(|| prior.map_or(group, |(prior, _)| group - prior - 1)),
					object: (!same).then_some(object),
					priority: (!inherits).then_some(128),
					properties: None,
				}
				.encode(w, version)
				.unwrap();
				w.varint(1u64).unwrap();
				buf.push(7);
				prior = Some((group, object));
				inherits = true;
			}
			FillEntry::Range(group, object, nonexistent) => {
				let delta = prior.filter(|_| ietf::FetchObject::has_group_end(version));
				let (wire_group, wire_object) = match delta {
					Some((prior, id)) if prior == group => (0, object - id - 1),
					Some((prior, _)) => (group - prior, object),
					None => (group, object),
				};
				ietf::FetchObject::EndOfRange {
					reason: match nonexistent {
						true => ietf::FetchObject::END_OF_NON_EXISTENT_RANGE,
						false => ietf::FetchObject::END_OF_UNKNOWN_RANGE,
					},
					group: wire_group,
					object: wire_object,
				}
				.encode(w, version)
				.unwrap();
				prior = Some((group, object));
				inherits = false;
			}
		}
	}
	buf
}

/// What a widening's fill of groups 0 to 4 left an ordered reader of them: each group it
/// reads, and each run it is told is gone and why, which a skip never is. The fill's own result comes with it.
async fn widened(version: Version, wire: Vec<u8>) -> (Result<Fill, Error>, Vec<String>) {
	let mut run = GroupFetchRun::new(version, wire).await;
	let mut fill = RunFill::new(version, None, true, 0..5);
	let filled = kio::wait(|waiter| fill.poll(waiter, &mut run.stream, &mut run.track)).await;
	let range = track::Range::from(track::Start::Time(0)).with_end(4);
	let mut reader = run
		.track
		.subscribe(track::Subscription::default().with_ranges([range]))
		.ordered();
	let mut items = Vec::new();
	while let Poll::Ready(Ok(Some(item))) = reader.poll_next_item(&kio::Waiter::noop()) {
		items.push(match item {
			track::Item::Group(group) => format!("{}", group.start),
			track::Item::Gap { range, error, .. } => format!("{range:?} {error:?}"),
		});
	}
	(filled, items)
}

const FILL_DRAFTS: [Version; 3] = [Version::Draft20, Version::Draft22, Version::Draft23];

/// A fill's End of Range settles the groups it covers, and those after it still arrive.
#[kio::test]
async fn a_fill_reports_the_groups_an_end_of_range_covers() {
	use FillEntry::{Object, Range};
	for version in FILL_DRAFTS {
		for (entries, expected) in [
			// Between two groups, and before the first.
			(
				vec![
					Object(0, 0),
					Range(1, WHOLE, false),
					Object(2, 0),
					Object(3, 0),
					Object(4, 0),
				],
				vec!["0", "1..2 Stream(NotFound)", "2", "3", "4"],
			),
			(
				vec![Range(1, WHOLE, false), Object(2, 0), Object(3, 0), Object(4, 0)],
				vec!["0..2 Stream(NotFound)", "2", "3", "4"],
			),
			// Of two runs side by side, a reader is told only of the unknown one.
			(
				vec![
					Object(0, 0),
					Range(1, WHOLE, true),
					Range(2, WHOLE, false),
					Object(3, 0),
					Object(4, 0),
				],
				vec!["0", "2..3 Stream(NotFound)", "3", "4"],
			),
			// At the end, and over everything.
			(
				vec![Object(0, 0), Object(1, 0), Object(2, 0), Range(4, WHOLE, false)],
				vec!["0", "1", "2", "3..5 Stream(NotFound)"],
			),
			(vec![Range(4, WHOLE, false)], vec!["0..5 Stream(NotFound)"]),
			// Within a group, a suffix never produced keeps it.
			(
				vec![
					Object(0, 0),
					Range(0, WHOLE, true),
					Object(1, 0),
					Object(2, 0),
					Object(3, 0),
					Object(4, 0),
				],
				vec!["0", "1", "2", "3", "4"],
			),
			// One naming groups past those asked for reports only what was asked.
			(
				vec![Object(0, 0), Range(1 << 40, WHOLE, false)],
				vec!["0", "1..5 Stream(NotFound)"],
			),
		] {
			let (filled, items) = widened(version, fill_entries(version, &entries)).await;
			assert!(filled.is_ok(), "{version}: {:?}", filled.err());
			assert_eq!(items, expected, "{version}");
		}
	}
}

/// A group cut short by an unknown suffix is let go, and the ones after it still arrive.
#[kio::test]
async fn a_fill_drops_a_group_with_an_unknown_suffix() {
	use FillEntry::{Object, Range};
	for version in FILL_DRAFTS {
		let entries = [
			Object(0, 0),
			Object(1, 0),
			Range(1, WHOLE, false),
			Object(2, 0),
			Object(3, 0),
			Object(4, 0),
		];
		let (filled, items) = widened(version, fill_entries(version, &entries)).await;
		assert!(filled.is_ok(), "{version}: {:?}", filled.err());
		assert!(!items.contains(&"1".to_owned()), "{version}: {items:?}");
		for key in ["0", "2", "3", "4"] {
			assert!(items.contains(&key.to_owned()), "{version}: {items:?}");
		}
	}
}

/// A fill that fails reports every group it had not brought, so none waits on it.
#[kio::test]
async fn a_failed_fill_reports_the_groups_it_owed() {
	use FillEntry::Object;
	for version in FILL_DRAFTS {
		// The stream ends partway through an entry after group 2.
		let mut wire = fill_entries(version, &[Object(0, 0), Object(2, 0)]);
		wire.push(ietf::FetchObject::END_OF_UNKNOWN_RANGE.to_be_bytes()[7]);
		let (filled, items) = widened(version, wire).await;
		assert!(filled.is_err(), "{version}");
		assert_eq!(items.first().map(String::as_str), Some("0"), "{version}: {items:?}");
		assert!(items.iter().any(|item| item.starts_with("1..")), "{version}: {items:?}");
		assert!(items.iter().any(|item| item.contains("..5 ")), "{version}: {items:?}");
	}
}
