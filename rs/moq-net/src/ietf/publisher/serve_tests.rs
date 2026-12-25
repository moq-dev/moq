use super::*;
use crate::coding::Encoder;
use crate::coding::{Decode, Decoder};
use crate::frame::Frame;
use crate::ietf::GroupOrder;
use crate::lite::test_transport::{Close, Log, ScriptedSession, Sent, SinkSession};
use crate::model::ProduceTest;

#[kio::test]
async fn an_update_after_draft18_goaway_is_refused_without_closing_the_session() {
	let version = Version::Draft18;
	let h = serve(version);
	h.publisher.control.accept(RequestId(0)).unwrap();
	assert_eq!(h.publisher.control.goaway().unwrap(), RequestId(2));
	// REQUEST_UPDATE, Request ID 2, no parameters.
	let session = ScriptedSession::new(vec![0x02, 0, 2, 2, 0]);
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut messages = super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
	let mut serving = TrackServe::new(
		crate::driver::Transport::new(h.session.clone()),
		h.track.subscribe(None),
		RequestId(0),
		version,
		ServeRange::default(),
	);
	let served = h
		.publisher
		.run_subscription(&mut stream, &mut serving, &mut false, &mut messages)
		.await;
	assert!(matches!(served, Some(Served::UpdateFailed(_))), "{served:?}");
	assert!(h.log.closes().is_empty());
	let written = session.log.writes.lock().unwrap().clone();
	let mut bytes = bytes::Bytes::from(written);
	let super::super::request_stream::Framed(id, body) = crate::coding::decode_buf(&mut bytes, version, |r, v| {
		super::super::request_stream::Framed::decode(r, v)
	})
	.unwrap();
	assert_eq!(id, ietf::RequestError::ID);
	assert_eq!(body.message::<ietf::RequestError>(version).unwrap().error_code, 0x06);
}

fn occurrences(log: &Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

fn timestamp() -> crate::Timestamp {
	crate::Timestamp::from_millis(0).unwrap()
}

/// A publisher whose origin serves one broadcast ("room") with one track ("video").
struct Serve {
	publisher: Publisher,
	session: ScriptedSession,
	log: Log,
	track: track::Producer,
	_origin: origin::Producer,
	_broadcast: crate::origin::Route,
}

fn serve(version: Version) -> Serve {
	serve_track(version, crate::track::Info::timed())
}

/// The same, with the track described by `info`.
fn serve_track(version: Version, info: crate::track::Info) -> Serve {
	serve_session(version, info, ScriptedSession::per_stream(vec![Vec::new()]))
}

/// The same, over `session`.
fn serve_session(version: Version, info: crate::track::Info, session: ScriptedSession) -> Serve {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast.broadcast().received_track("video", info).unwrap();

	let log = session.log.clone();

	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	);

	Serve {
		publisher,
		session,
		log,
		track,
		_origin: origin,
		_broadcast: broadcast,
	}
}

#[kio::test]
async fn requester_fin_is_version_gated_for_subscriptions() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let session = ScriptedSession::per_stream_eof(vec![vec![]]);
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		let mut finished = false;
		let mut run =
			std::pin::pin!(
				h.publisher
					.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages,)
			);
		assert_eq!(
			futures::poll!(run.as_mut()).is_ready(),
			super::super::request_stream::fin_cancels(version),
			"{version}"
		);
		if !super::super::request_stream::fin_cancels(version) {
			let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"after FIN".as_slice()))
				.unwrap();
			group.finish().unwrap();
			assert!(futures::poll!(run.as_mut()).is_pending());
			assert_eq!(occurrences(&h.log, b"after FIN"), 1, "{version}");
		}
	}
}

/// A reset request stream still cancels the subscription on every draft.
#[kio::test]
async fn requester_reset_cancels_subscriptions() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let session = ScriptedSession::per_stream_reset(vec![vec![]]);
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		let mut finished = false;
		let run = h
			.publisher
			.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages);
		assert!(futures::poll!(std::pin::pin!(run)).is_ready(), "{version}");
	}
}

/// A close must count requests before their first poll and release them even
/// when a dispatched task is cancelled or its message is refused.
#[kio::test]
async fn drain_counts_dispatched_subscribe_and_fetch() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let mut subscribe_body = Vec::new();
		subscribe(Filter::NextObject, None)
			.encode_msg(&mut Encoder::new(&mut subscribe_body, version.into()), version)
			.unwrap();
		let mut fetch_body = Vec::new();
		ietf::Fetch {
			authorization_token: None,
			request_id: FETCH_ID,
			subscriber_priority: 128,
			group_order: GroupOrder::Ascending,
			// Draft-20 dropped the Fetch Type tag, leaving only the filtered form.
			fetch_type: match version {
				Version::Draft18 => FetchType::Standalone {
					namespace: crate::Path::from_static("missing"),
					track: "video".into(),
					start: Location { group: 0, object: 0 },
					end: Location { group: 0, object: 1 },
				},
				_ => FetchType::Filtered {
					namespace: crate::Path::from_static("missing"),
					track: "video".into(),
					filter: Filter::Unfiltered,
				},
			},
			range_filters: false,
			fill_timeout: false,
			properties_wanted: true,
		}
		.encode_msg(&mut Encoder::new(&mut fetch_body, version.into()), version)
		.unwrap();

		for (id, body) in [
			(ietf::Subscribe::ID, bytes::Bytes::from(subscribe_body)),
			(ietf::Fetch::ID, bytes::Bytes::from(fetch_body)),
		] {
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let task = kio::wait(h.publisher.handle_stream(id, ietf::Body(body.clone()), stream).unwrap());
			assert_eq!(h.publisher.owed.load(Ordering::Relaxed), 1, "count before polling");
			drop(task);
			assert_eq!(h.publisher.owed.load(Ordering::Relaxed), 0, "release a cancelled task");

			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			assert!(
				h.publisher
					.handle_stream(id, ietf::Body(bytes::Bytes::new()), stream)
					.is_err()
			);
			assert_eq!(h.publisher.owed.load(Ordering::Relaxed), 0, "release malformed input");

			if id == ietf::Fetch::ID {
				let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
					.await
					.unwrap();
				kio::wait(h.publisher.handle_stream(id, ietf::Body(body), stream).unwrap()).await;
				assert_eq!(h.publisher.owed.load(Ordering::Relaxed), 0, "release a completed fetch");
			}
		}
	}
}

#[kio::test]
async fn subscription_update_applies_priority_without_ending_the_request() {
	let version = Version::Draft18;
	let h = serve(version);
	let session = ScriptedSession::per_stream(vec![vec![0x02, 0, 4, 2, 1, 0x20, 10, 0x02, 0, 2, 4, 0]]);
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut messages = super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
	let mut serving = TrackServe::new(
		crate::driver::Transport::new(h.session.clone()),
		h.track.subscribe(None),
		RequestId(0),
		version,
		ServeRange::default(),
	);
	let mut finished = false;
	let mut run = std::pin::pin!(
		h.publisher
			.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages,)
	);
	assert!(futures::poll!(run.as_mut()).is_pending());
	assert_eq!(h.track.subscription().unwrap().policy().priority, 117);
	assert_eq!(occurrences(&session.log, &[0x07, 0, 1, 0]), 2);
}

/// A priority update moves the group streams already in flight too, not only the
/// ones opened after it.
#[kio::test]
async fn subscription_update_reprioritizes_open_group_streams() {
	let version = Version::Draft18;
	let h = serve(version);
	let session = ScriptedSession::new(Vec::new());
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	// Another subscription's group at 100 shares the queue, so the update moves this
	// subscription's stream past it.
	let queue = PriorityQueue::default();
	let _other = queue.insert(Priority::new(100, 1, 0));
	let mut messages = super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
	let mut serving = TrackServe::new(
		crate::driver::Transport::new(h.session.clone()),
		h.track.subscribe(None),
		RequestId(0),
		version,
		ServeRange::default(),
	)
	.ranked(queue);
	let mut finished = false;
	let mut run = std::pin::pin!(
		h.publisher
			.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages,)
	);

	// An unfinished group keeps its stream open.
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"open".as_slice()))
		.unwrap();
	assert!(futures::poll!(run.as_mut()).is_pending());
	let before = h.log.priorities();
	assert_eq!(before, [254], "below the other subscription");

	// REQUEST_UPDATE with SUBSCRIBER_PRIORITY 10.
	session.push(&[0x02, 0, 4, 2, 1, 0x20, 10]);
	for _ in 0..4 {
		assert!(futures::poll!(run.as_mut()).is_pending());
	}
	assert_eq!(h.track.subscription().unwrap().policy().priority, 117);
	let after = h.log.priorities();
	assert_eq!(after.last(), Some(&255), "above the other subscription: {after:?}");
}

/// The request stream's control messages and every data stream's first FIN or reset,
/// as positions in the cross-stream [`Log::trail`].
struct Wire {
	/// Each control message's type and the positions of its first and last bytes.
	messages: Vec<(u64, std::ops::RangeInclusive<usize>)>,
	/// PUBLISH_DONE's Status Code and Stream Count.
	publish_done: Option<(u64, u64)>,
	/// The last REQUEST_ERROR's Error Code and Retry Interval.
	request_error: Option<(u64, u64)>,
	/// Each data stream and the position where it was closed, if it was.
	data: std::collections::BTreeMap<usize, Option<usize>>,
}

impl Wire {
	fn read(log: &Log, version: Version) -> Self {
		let trail = log.trail();
		let request = request_stream(&trail);
		let mut bytes = Vec::new();
		let mut written_at = Vec::new();
		let mut data = std::collections::BTreeMap::new();
		for (position, (stream, sent)) in trail.iter().enumerate() {
			if *stream == request {
				if let Sent::Write(buf) = sent {
					bytes.extend_from_slice(buf);
					written_at.extend(std::iter::repeat_n(position, buf.len()));
				}
				continue;
			}
			let closed = data.entry(*stream).or_insert(None);
			if matches!(sent, Sent::Finish | Sent::Reset(_)) && closed.is_none() {
				*closed = Some(position);
			}
		}

		let mut messages = Vec::new();
		let mut publish_done = None;
		let mut request_error = None;
		let mut offset = 0;
		while offset < bytes.len() {
			let mut rest = &bytes[offset..];
			let id = crate::coding::decode_varint(&mut rest, version).unwrap();
			let body = bytes.len() - rest.len();
			let (len, width) = ietf::message::peek_length(rest, version);
			let end = body + width + len;
			if id == ietf::PublishDone::ID {
				let done =
					ietf::PublishDone::decode(&mut Decoder::new(&bytes[body..end], version.into()), version).unwrap();
				publish_done = Some((done.status_code, done.stream_count));
			}
			if id == ietf::RequestError::ID {
				let error =
					ietf::RequestError::decode(&mut Decoder::new(&bytes[body..end], version.into()), version).unwrap();
				request_error = Some((error.error_code, error.retry_interval));
			}
			messages.push((id, written_at[offset]..=written_at[end - 1]));
			offset = end;
		}
		Self {
			messages,
			publish_done,
			request_error,
			data,
		}
	}

	fn sent(&self, id: u64) -> Option<std::ops::RangeInclusive<usize>> {
		self.messages
			.iter()
			.find(|(sent, _)| *sent == id)
			.map(|(_, at)| at.clone())
	}

	/// Draft-22 §3.1.1: the publisher "MUST NOT send [PUBLISH_DONE] until it has
	/// closed all related streams", so each data stream's FIN or reset precedes
	/// PUBLISH_DONE's first byte.
	fn assert_streams_closed_before_publish_done(&self) {
		let done = *self.sent(ietf::PublishDone::ID).expect("PUBLISH_DONE was sent").start();
		for (stream, closed) in &self.data {
			assert!(
				closed.is_some_and(|closed| closed < done),
				"data stream {stream} closed at {closed:?}, but PUBLISH_DONE began at {done}: {:?}",
				self.data,
			);
		}
	}
}

/// SUBSCRIBE_OK is written before any data stream opens, so the request stream is
/// the first to send anything.
fn request_stream(trail: &[(usize, Sent)]) -> usize {
	trail.first().expect("nothing was sent").0
}

/// What each data stream has sent so far.
fn data_streams(log: &Log) -> std::collections::BTreeMap<usize, Vec<Sent>> {
	let trail = log.trail();
	let mut data = std::collections::BTreeMap::<usize, Vec<Sent>>::new();
	if let Some((_, rest)) = trail.split_first() {
		let request = request_stream(&trail);
		for (stream, sent) in rest.iter().filter(|(stream, _)| *stream != request) {
			data.entry(*stream).or_default().push(sent.clone());
		}
	}
	data
}

/// Poll the subscription until `ready` holds, sleeping in between so the runtime can
/// resolve the subscription's demand. The subscription must still be running when
/// `ready` is reached.
///
/// Simulated time only advances once every task stalls. Sleeping stalls this one, so
/// the timeout can expire; a loop that only yields would keep the executor busy.
async fn serve_until<F: std::future::Future<Output = Result<(), Error>>>(
	mut serve: std::pin::Pin<&mut F>,
	what: &str,
	ready: impl Fn() -> bool,
) {
	kio::clock::timeout(std::time::Duration::from_secs(10), async {
		while !ready() {
			assert!(
				futures::poll!(serve.as_mut()).is_pending(),
				"the subscription ended before {what}"
			);
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{what} never happened"));
}

/// The canonical current-group join: Next Object plus a fill one group back. On a
/// group whose object 0 exists, this opens a fill stream for object 0 and a group
/// stream that waits for object 1.
fn join_current_group() -> ietf::Subscribe<'static> {
	subscribe(
		Filter::NextObject,
		Some(ietf::Fill {
			group_order: None,
			filter: Some(Filter::Relative(1)),
			range_filters: false,
		}),
	)
}

/// A track error ends a draft-22 subscription while its group stream waits for the
/// next object. The abort reaches the group, which resets its stream before
/// PUBLISH_DONE(INTERNAL_ERROR) is sent.
#[kio::test]
async fn publish_done_after_a_track_error_follows_every_stream_close() {
	let version = Version::Draft22;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, join_current_group()));
	serve_until(serve.as_mut(), "the fill finished and the group stream opened", || {
		let data = data_streams(&h.log);
		data.len() == 2 && data.values().any(|sent| sent.contains(&Sent::Finish))
	})
	.await;

	h.track.abort(Error::Transport("upstream failed".into())).unwrap();
	kio::clock::timeout(std::time::Duration::from_secs(10), serve)
		.await
		.expect("the track error ends the subscription")
		.ok();

	let wire = Wire::read(&h.log, version);
	let (status, _) = wire.publish_done.expect("PUBLISH_DONE was sent");
	assert_eq!(status, ietf::PublishDoneStatus::InternalError.code());
	assert_eq!(wire.data.len(), 2, "a group stream and a fill stream");
	wire.assert_streams_closed_before_publish_done();
	drop(group);
}

/// A track aborted as malformed, as a relay does over an upstream's unstamped object on a
/// timed track, ends each subscription with PUBLISH_DONE(MALFORMED_TRACK), on either draft.
/// A moq-lite or JS upstream's MALFORMED_TRACK reset says the same.
#[kio::test]
async fn publish_done_after_a_malformed_track_says_so() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for err in [Error::MalformedTrack, Error::Stream(crate::StreamError::MalformedTrack)] {
			let h = serve(version);
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let msg = subscribe(Filter::NextObject, None);
			let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
			serve_until(serve.as_mut(), "SUBSCRIBE_OK was sent", || !h.log.trail().is_empty()).await;

			h.track.abort(err.clone()).unwrap();
			kio::clock::timeout(std::time::Duration::from_secs(10), serve)
				.await
				.expect("the malformed track ends the subscription")
				.ok();

			let (status, _) = Wire::read(&h.log, version).publish_done.expect("PUBLISH_DONE was sent");
			assert_eq!(status, 0x12, "{version:?} {err:?}");
		}
	}
}

/// A subscription that runs to the track's end counts every data stream it opened,
/// the fill and the END_OF_TRACK marker included, and closes each one before
/// PUBLISH_DONE(TRACK_ENDED).
#[kio::test]
async fn publish_done_at_the_track_end_counts_and_follows_every_stream() {
	let version = Version::Draft22;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, join_current_group()));
	serve_until(serve.as_mut(), "the fill finished and the group stream opened", || {
		let data = data_streams(&h.log);
		data.len() == 2 && data.values().any(|sent| sent.contains(&Sent::Finish))
	})
	.await;

	group.finish().unwrap();
	h.track.finish_shared().unwrap();
	kio::clock::timeout(std::time::Duration::from_secs(10), serve)
		.await
		.expect("the track's end ends the subscription")
		.unwrap();

	let wire = Wire::read(&h.log, version);
	let (status, count) = wire.publish_done.expect("PUBLISH_DONE was sent");
	assert_eq!(status, ietf::PublishDoneStatus::TrackEnded.code());
	assert_eq!(wire.data.len(), 3, "a fill, a group and an END_OF_TRACK stream");
	assert_eq!(count, 3);
	wire.assert_streams_closed_before_publish_done();
}

/// A finished group's stream whose bytes and FIN are never acknowledged holds PUBLISH_DONE
/// only until the group goes stale: its successor's arrival plus the budget, even under a
/// budget past the cache window, which evicts both groups first.
#[kio::test]
async fn publish_done_waits_on_an_unacknowledged_fin_until_the_group_is_stale() {
	let version = Version::Draft22;
	let session = ScriptedSession::per_stream(vec![Vec::new()]).with_unacked_uni_fins(1);
	// Well past the cache window, which only dates idleness once a sweep passes.
	let budget = crate::cache::DEFAULT_EXPIRY * 4;
	let h = serve_session(version, crate::track::Info::timed().with_max_age(Some(budget)), session);
	// Its bytes too, or the stale stream would keep waiting for the bare FIN.
	h.log.ack(0);
	let msg = subscribe(Filter::NextObject, None);

	// `create_broadcast` registers the broadcast from a spawned task.
	kio::clock::sleep(Duration::from_millis(1)).await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
	// The subscription then parks at the live edge.
	for _ in 0..200 {
		assert!(futures::poll!(serve.as_mut()).is_pending());
	}

	// Frozen timestamps, so only the wall clock since group 1 arrived convicts group 0.
	let append = || {
		let mut group = h.track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	};
	let finished = || {
		data_streams(&h.log)
			.values()
			.filter(|sent| sent.contains(&Sent::Finish))
			.count()
	};
	let step = Duration::from_secs(1);
	async fn wait<F: std::future::Future>(mut serve: std::pin::Pin<&mut F>, seconds: u64) {
		for _ in 0..seconds {
			kio::clock::sim::advance(Duration::from_secs(1)).await;
			assert!(
				futures::poll!(serve.as_mut()).is_pending(),
				"PUBLISH_DONE went out early"
			);
		}
	}
	append();
	serve_until(serve.as_mut(), "group 0's FIN went out", || finished() == 1).await;
	append();
	serve_until(serve.as_mut(), "group 1's stream finished", || finished() == 2).await;

	// Group 2 arrives later, so a verdict that forgot group 1 would wait for 2's deadline.
	wait(serve.as_mut(), 10).await;
	append();
	h.track.finish_shared().unwrap();
	serve_until(serve.as_mut(), "group 2's stream finished", || finished() == 3).await;

	// Groups 0 and 1 go idle past the cache window long before the deadline.
	wait(serve.as_mut(), budget.as_secs() - 12).await;
	assert!(h.log.resets().is_empty());

	kio::clock::sim::advance(step).await;
	kio::clock::timeout(step, serve)
		.await
		.expect("the stale group releases PUBLISH_DONE")
		.unwrap();
	assert_eq!(h.log.resets(), vec![crate::StreamError::Cancel.to_code()]);
	let wire = Wire::read(&h.log, version);
	let (status, _) = wire.publish_done.expect("PUBLISH_DONE was sent");
	assert_eq!(status, ietf::PublishDoneStatus::TrackEnded.code());
	wire.assert_streams_closed_before_publish_done();
}

/// A track that ends with an Unsupported error (a relay refusing a copy whose metadata
/// changed does) ends its subscription with INTERNAL_ERROR: UPDATE_FAILED is only for an
/// update the publisher could not apply.
#[kio::test]
async fn an_unsupported_track_error_is_not_a_failed_update() {
	let version = Version::Draft18;
	let h = serve(version);
	let session = ScriptedSession::per_stream(vec![vec![]]);
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut messages = super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
	let mut serving = TrackServe::new(
		crate::driver::Transport::new(h.session.clone()),
		h.track.subscribe(None),
		RequestId(0),
		version,
		ServeRange::default(),
	);
	h.track.clone().abort(Error::Stream(StreamError::NotSupported)).unwrap();
	let mut finished = false;
	let served = h
		.publisher
		.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages)
		.await
		.expect("the track's error ends the subscription");
	assert!(
		matches!(served, Served::Track(Err(Error::Stream(StreamError::NotSupported)))),
		"{served:?}"
	);
	assert_eq!(served.status(version).0, ietf::PublishDoneStatus::InternalError);
	assert_eq!(
		Served::UpdateFailed(Error::Stream(StreamError::NotSupported))
			.status(version)
			.0,
		ietf::PublishDoneStatus::UpdateFailed
	);
	// A revocation bridged from upstream, however it was received, is still one.
	for err in [
		Error::Stream(StreamError::Unauthorized),
		Error::Session(crate::SessionError::Unauthorized),
		Error::Stream(crate::StreamError::Unauthorized),
	] {
		assert_eq!(
			Served::Track(Err(err)).status(version).0,
			ietf::PublishDoneStatus::Unauthorized
		);
	}
}

/// Draft-22 §9.5: a failed REQUEST_UPDATE is answered with REQUEST_ERROR, then the
/// subscription ends with PUBLISH_DONE(UPDATE_FAILED).
///
/// The update asks for a new group on a track without DYNAMIC_GROUPS. It arrives
/// while object 0 of the current group is half written, so the fill stream is stalled
/// inside it and the group stream waits for object 1.
async fn fail_update_mid_flight(version: Version) -> Wire {
	let h = serve(version);
	let group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	let mut frame = group
		.create_frame(frame::Info {
			timestamp: timestamp(),
			size: 4,
		})
		.unwrap();
	frame.write(b"he".as_slice()).unwrap();

	// The request stream shares the data streams' log, and its peer speaks later.
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, join_current_group()));
	serve_until(
		serve.as_mut(),
		"the fill stalled mid-object beside the group stream",
		|| {
			let data = data_streams(&h.log);
			data.len() == 2 && data.values().any(|sent| sent.contains(&Sent::Write(b"he".to_vec())))
		},
	)
	.await;

	// REQUEST_UPDATE, Request ID 2, one NEW_GROUP_REQUEST (0x32) of 0.
	request.push(&[0x02, 0, 4, 2, 1, 0x32, 0x00]);
	kio::clock::timeout(std::time::Duration::from_secs(10), serve)
		.await
		.expect("the failed update ends the subscription")
		.ok();
	drop(frame);

	let wire = Wire::read(&h.log, version);
	let error = wire
		.sent(ietf::RequestError::ID)
		.expect("REQUEST_ERROR answers the update");
	let done = wire.sent(ietf::PublishDone::ID).expect("PUBLISH_DONE was sent");
	assert!(error.end() < done.start(), "REQUEST_ERROR precedes PUBLISH_DONE");
	let (status, _) = wire.publish_done.unwrap();
	assert_eq!(status, ietf::PublishDoneStatus::UpdateFailed.code());
	assert_eq!(wire.data.len(), 2, "a group stream and a fill stream");
	wire
}

#[kio::test]
async fn publish_done_after_a_failed_update_follows_every_stream_close() {
	fail_update_mid_flight(Version::Draft22)
		.await
		.assert_streams_closed_before_publish_done();
}

/// Draft-22 §9.9: Stream Count is every data stream the publisher opened, "including
/// any fill fetch streams", or 2^64-1 when it can't be exact.
#[kio::test]
async fn publish_done_after_a_failed_update_counts_the_open_fill() {
	let wire = fail_update_mid_flight(Version::Draft22).await;
	let (_, count) = wire.publish_done.unwrap();
	assert!(
		count == wire.data.len() as u64 || count == u64::MAX,
		"Stream Count {count}, but {} data streams were opened",
		wire.data.len(),
	);
}

/// A REQUEST_UPDATE with Request ID `id` carrying only FORWARD, framed for the stream of
/// the [`subscribe`] it updates.
fn forward_update(version: Version, id: u64, forward: bool) -> Vec<u8> {
	let mut body = Vec::new();
	ietf::SubscribeUpdate {
		new_group: None,
		request_id: RequestId(id),
		subscriber_priority: None,
		forward: Some(forward),
		filter: None,
		authorization_token: None,
		fill: None,
	}
	.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
	.unwrap();
	ietf::message::framed(ietf::SubscribeUpdate::ID, &body, version)
}

/// FORWARD=0 drops the subscription, and its upstream demand, while the request stays
/// established; FORWARD=1 subscribes again as a new SUBSCRIBE would, at the live edge.
#[kio::test]
async fn a_subscribe_pauses_and_resumes_as_a_new_subscriber() {
	for version in [Version::Draft22, Version::Draft23] {
		for start_paused in [false, true] {
			let h = serve(version);
			let mut request = ScriptedSession::new(Vec::new());
			request.log = h.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
				.await
				.unwrap();
			let mut msg = subscribe(Filter::NextObject, None);
			msg.forward = !start_paused;
			let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
			let sent = |payload: &[u8]| {
				data_streams(&h.log)
					.values()
					.flatten()
					.filter(|sent| **sent == Sent::Write(payload.to_vec()))
					.count()
			};
			let answers = || {
				if h.log.trail().is_empty() {
					return (false, 0);
				}
				let wire = Wire::read(&h.log, version);
				let ok = wire.sent(ietf::SubscribeOk::ID).is_some();
				let answers = wire
					.messages
					.iter()
					.filter(|(id, _)| *id == ietf::RequestOk::ID)
					.count();
				(ok, answers)
			};
			let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
			let mut paused = 0;
			if !start_paused {
				serve_until(serve.as_mut(), "SUBSCRIBE_OK", || answers().0).await;
				group
					.write_frame(Frame::new(group.key_time(), b"before".as_slice()))
					.unwrap();
				serve_until(serve.as_mut(), "the object", || sent(b"before") == 1).await;
				request.push(&forward_update(version, 2, false));
				paused = 1;
			}
			serve_until(serve.as_mut(), "the pause", || {
				answers() == (true, paused) && h.track.subscription().is_none()
			})
			.await;

			group
				.write_frame(Frame::new(group.key_time(), b"paused".as_slice()))
				.unwrap();
			request.push(&forward_update(version, 4, true));
			serve_until(serve.as_mut(), "the resume", || {
				answers().1 == paused + 1 && h.track.subscription().is_some()
			})
			.await;
			group
				.write_frame(Frame::new(group.key_time(), b"after".as_slice()))
				.unwrap();
			serve_until(serve.as_mut(), "the object after", || sent(b"after") == 1).await;
			assert_eq!(sent(b"paused"), 0, "{version}: served what it missed");
		}
	}
}

#[kio::test]
async fn datagrams_continue_after_a_stream_range_is_exhausted() {
	let broadcast = crate::broadcast::Producer::new(Default::default());
	let track = broadcast.create_track("audio", track::Info::default()).unwrap();
	let subscriber = track.subscribe(Subscription::default().with_start(0).with_end(1));
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"bounded"[..]))
		.unwrap();
	group.finish().unwrap();
	let mut datagrams = broadcast.create_datagrams("audio", Default::default()).unwrap();
	let consumer = broadcast.consume().datagrams("audio").unwrap();
	let session = ScriptedSession::new(Vec::new()).with_datagrams(1200);
	let mut serving = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft22,
		ServeRange {
			end: Some(EndLocation { group: 0, object: None }),
			..Default::default()
		},
	)
	.with_datagrams(consumer, true);
	let _group = kio::wait(|waiter| serving.track.poll_recv_group(waiter))
		.await
		.unwrap()
		.expect("bounded group");
	assert!(matches!(
		serving.track.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	datagrams
		.write(crate::datagram::Datagram::new(
			crate::Timestamp::unscaled(0),
			&b"live"[..],
		))
		.unwrap();
	assert!(serving.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.datagrams.lock().unwrap().len(), 1);
}

/// A datagram-only name resumes through the same kind selection as its first request.
#[kio::test]
async fn a_datagram_only_subscription_releases_demand_on_pause_and_resumes() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for start_paused in [false, true] {
			let h = serve_session(
				version,
				crate::track::Info::timed(),
				ScriptedSession::new(Vec::new()).with_datagrams(1200),
			);
			let mut datagrams = h
				._broadcast
				.broadcast()
				.create_datagrams("audio", crate::datagram::Info::default())
				.unwrap();
			let request = h.session.clone();
			let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
				.await
				.unwrap();
			let mut msg = subscribe(Filter::NextObject, None);
			msg.track_name = "audio".into();
			msg.forward = !start_paused;
			let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
			serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !h.log.trail().is_empty()).await;
			if !start_paused {
				datagrams
					.write(crate::datagram::Datagram::new(
						crate::Timestamp::unscaled(0),
						&b"before"[..],
					))
					.unwrap();
				serve_until(serve.as_mut(), "the datagram", || {
					h.log.datagrams.lock().unwrap().len() == 1
				})
				.await;
				request.push(&forward_update(version, 2, false));
			}
			serve_until(serve.as_mut(), "demand released", || datagrams.priority().is_none()).await;
			let sent = h.log.datagrams.lock().unwrap().len();
			datagrams
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(1),
					&b"paused"[..],
				))
				.unwrap();
			request.push(&forward_update(version, 4, true));
			serve_until(serve.as_mut(), "resumed demand", || datagrams.priority().is_some()).await;
			datagrams
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(2),
					&b"after"[..],
				))
				.unwrap();
			serve_until(serve.as_mut(), "the resumed datagram", || {
				h.log.datagrams.lock().unwrap().len() == sent + 1
			})
			.await;
			datagrams.finish();
			kio::clock::timeout(std::time::Duration::from_secs(10), serve)
				.await
				.expect("datagram end")
				.unwrap();
			let wire = Wire::read(&h.log, version);
			assert_eq!(wire.publish_done, Some((ietf::PublishDoneStatus::TrackEnded.code(), 0)));
		}
	}
}

/// A resume joins as a new SUBSCRIBE would, so a joining FETCH after it is served from where
/// the resume joined rather than refused as the pause left it.
#[kio::test]
async fn a_joining_fetch_after_a_resume_is_served() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let mut msg = subscribe(Filter::NextObject, None);
	msg.forward = false;
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
	serve_until(serve.as_mut(), "the pause", || {
		!h.log.trail().is_empty() && h.track.subscription().is_none()
	})
	.await;
	request.push(&forward_update(version, 4, true));
	serve_until(serve.as_mut(), "the resume", || {
		Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
	})
	.await;

	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(&h, mark).await.unwrap());
	let id = crate::coding::decode_varint(&mut buf, version).unwrap();
	assert_eq!(id, ietf::FetchOk::ID, "the joining FETCH was refused");
}

/// A REQUEST_UPDATE with Request ID `id` carrying only `filter`, framed for the stream of
/// the [`subscribe`] it updates.
fn filter_update(version: Version, id: u64, filter: Filter) -> Vec<u8> {
	let mut body = Vec::new();
	ietf::SubscribeUpdate {
		new_group: None,
		request_id: RequestId(id),
		subscriber_priority: None,
		forward: None,
		filter: Some(filter),
		authorization_token: None,
		fill: None,
	}
	.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
	.unwrap();
	ietf::message::framed(ietf::SubscribeUpdate::ID, &body, version)
}

/// A draft-18 subscription that joined partway through a group leaves that group's head to
/// its joining FETCH even once an update widens its range below the join: the subscriber
/// already reads the head there, and a second copy of it would cost it the whole group.
#[kio::test]
async fn a_widening_update_leaves_the_joined_head_to_the_joining_fetch() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	// Waiting before the subscription starts, so it lands before the joined group goes out.
	request.push(&filter_update(version, 4, Filter::Unfiltered));
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	let sent = |payload: &[u8]| {
		data_streams(&h.log)
			.values()
			.flatten()
			.filter(|sent| **sent == Sent::Write(payload.to_vec()))
			.count()
	};
	serve_until(serve.as_mut(), "the update's answer", || {
		!h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
	})
	.await;
	group
		.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
		.unwrap();
	group.finish().unwrap();
	serve_until(serve.as_mut(), "the tail", || sent(b"tail") == 1).await;
	assert_eq!(sent(b"head"), 0, "the joining FETCH carries the head");
}

/// A lite upstream reports its largest group before any of it arrives. A live filter, on the
/// SUBSCRIBE or an update to it, joins from that group whether this copy is cold or still
/// holds an older one, and asks upstream for no history.
#[kio::test]
async fn a_live_filter_joins_at_a_reported_group_still_in_flight() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for held in [None, Some(3)] {
			for (filter, starts_past) in [
				(Filter::NextObject, 8),
				(Filter::Relative(1), 8),
				(Filter::Relative(0), 9),
			] {
				for update in [false, true] {
					// Draft-18 has no tag for the current group.
					if version == Version::Draft18 && filter == Filter::Relative(1) {
						continue;
					}
					let case = format!("{version} held={held:?} {filter:?} update={update}");
					let h = serve(version);
					h.track.received();
					let write = |key: u64| {
						let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
						group
							.write_frame(Frame::new(group.key_time(), format!("group {key}").into_bytes()))
							.unwrap();
						group.finish().unwrap();
					};
					if let Some(held) = held {
						write(held);
					}
					h.track.report_largest(track::Position::group(9), false);

					let mut request = ScriptedSession::new(Vec::new());
					request.log = h.log.clone();
					let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
						.await
						.unwrap();
					let first = match update {
						false => filter,
						true => Filter::Absolute {
							start: Location { group: 100, object: 0 },
							end: None,
						},
					};
					let mut serve =
						std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, subscribe(first, None)));
					serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !h.log.trail().is_empty()).await;
					if update {
						request.push(&filter_update(version, 4, filter));
						serve_until(serve.as_mut(), "the update's answer", || {
							Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
						})
						.await;
					}
					// The report names no Object ID, and the held group is no longer the largest.
					assert_eq!(subscribe_ok(&h.log, version).largest, None, "{case}");
					let asked = h.track.subscription().expect("subscribed").ranges;
					let live = [track::Start::LATEST, track::Start::Time(9)];
					assert!(
						asked.iter().all(|range| live.contains(&range.start)),
						"{case}: asked upstream for {asked:?}"
					);

					// History another reader pulled lands after the answer, then the live edge.
					let groups = [4, 9, 10];
					groups.iter().copied().for_each(write);
					let sent = || -> Vec<u64> {
						let streams = data_streams(&h.log);
						let mut sent: Vec<_> = (held.into_iter().chain(groups))
							.filter(|key| {
								let payload = Sent::Write(format!("group {key}").into_bytes());
								streams.values().flatten().any(|sent| *sent == payload)
							})
							.collect();
						sent.sort_unstable();
						sent
					};
					serve_until(serve.as_mut(), "group 10", || sent().contains(&10)).await;
					for _ in 0..10 {
						assert!(futures::poll!(serve.as_mut()).is_pending());
						kio::clock::sleep(Duration::from_millis(1)).await;
					}
					let want: Vec<_> = groups.into_iter().filter(|key| *key > starts_past).collect();
					assert_eq!(sent(), want, "{case}");
				}
			}
		}
	}
}

/// A fill of history beside a live join, while the newest group is only reported, carries every
/// group before that one, and the live tail the rest.
#[kio::test]
async fn a_fill_reaches_a_reported_group_still_in_flight() {
	let start = Location { group: 1, object: 0 };
	let history = Filter::Absolute { start, end: None };
	for version in [Version::Draft20, Version::Draft22, Version::Draft23] {
		for filter in [Filter::NextObject, history] {
			let case = format!("{version} {filter:?}");
			let h = serve(version);
			h.track.received();
			let write = |key: u64| {
				let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(group.key_time(), format!("group {key:02}").into_bytes()))
					.unwrap();
				group.finish().unwrap();
			};
			(1..=8).for_each(write);
			h.track.report_largest(track::Position::group(9), false);

			let mut request = ScriptedSession::new(Vec::new());
			request.log = h.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
				.await
				.unwrap();
			let fill = ietf::Fill {
				group_order: None,
				filter: Some(history),
				range_filters: false,
			};
			let mut serve = std::pin::pin!(
				h.publisher
					.clone()
					.run_subscribe_stream(stream, subscribe(filter, Some(fill)))
			);
			let sent = |key: u64| occurrences(&h.log, format!("group {key:02}").as_bytes());
			serve_until(serve.as_mut(), "the history", || (1..=8).all(|key| sent(key) > 0)).await;
			(9..=10).for_each(write);
			serve_until(serve.as_mut(), "every group", || (1..=10).all(|key| sent(key) > 0)).await;
			assert_eq!((1..=10).map(sent).collect::<Vec<_>>(), [1; 10], "{case}");
			assert!(h.log.resets().is_empty(), "{case}");
		}
	}
}

/// A lite copy is accepted before its upstream says where the live edge is. A live filter
/// resolved in between, on the SUBSCRIBE or an update to it, stays a live join rather than
/// taking the copy for an empty track and asking for every group upstream retains.
#[kio::test]
async fn a_live_filter_before_the_upstream_answers_stays_live() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for update in [false, true] {
			for lite07 in [false, true] {
				let case = format!("{version} update={update} lite07={lite07}");
				let h = serve(version);
				h.track.received();
				match lite07 {
					true => h.track.await_edge(),
					false => h.track.edge_from_groups(),
				}
				let mut request = ScriptedSession::new(Vec::new());
				request.log = h.log.clone();
				let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
					.await
					.unwrap();
				let first = match update {
					false => Filter::NextObject,
					true => Filter::Absolute {
						start: Location { group: 100, object: 0 },
						end: None,
					},
				};
				let mut serve =
					std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, subscribe(first, None)));
				serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !h.log.trail().is_empty()).await;
				if update {
					request.push(&filter_update(version, 4, Filter::Relative(0)));
					serve_until(serve.as_mut(), "the update's answer", || {
						Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
					})
					.await;
				}
				assert_eq!(subscribe_ok(&h.log, version).largest, None, "{case}");
				let asked = h.track.subscription().expect("subscribed").ranges;
				assert!(
					asked.iter().all(|range| range.start == track::Start::LATEST),
					"{case}: asked upstream for {asked:?}"
				);
			}
		}
	}
}

/// A draft-18 subscription an update turned absolute joins nothing when it resumes: the
/// newest group goes out whole, rather than leaving its head to a joining FETCH the
/// subscriber has no reason to send.
#[kio::test]
async fn a_resume_of_a_widened_subscription_serves_the_newest_head() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut first = h.track.create_empty(group::Info { start: 0 }).unwrap();
	first
		.write_frame(Frame::new(first.key_time(), b"first".as_slice()))
		.unwrap();
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	let answered = || {
		if h.log.trail().is_empty() {
			return 0;
		}
		let wire = Wire::read(&h.log, version);
		wire.messages
			.iter()
			.filter(|(id, _)| *id == ietf::RequestOk::ID)
			.count()
	};
	let absolute = Filter::Absolute {
		start: Location { group: 0, object: 0 },
		end: None,
	};
	request.push(&filter_update(version, 4, absolute));
	serve_until(serve.as_mut(), "the widening", || answered() == 1).await;
	request.push(&forward_update(version, 6, false));
	serve_until(serve.as_mut(), "the pause", || h.track.subscription().is_none()).await;

	let mut newest = h.track.create_empty(group::Info { start: 1 }).unwrap();
	newest
		.write_frame(Frame::new(newest.key_time(), b"newest".as_slice()))
		.unwrap();
	request.push(&forward_update(version, 8, true));
	let sent = |payload: &[u8]| {
		data_streams(&h.log)
			.values()
			.flatten()
			.filter(|sent| **sent == Sent::Write(payload.to_vec()))
			.count()
	};
	serve_until(serve.as_mut(), "the newest group's head", || sent(b"newest") == 1).await;
	drop((first, newest));
}

/// A resume that cannot subscribe again fails its update: REQUEST_ERROR answers it, then
/// PUBLISH_DONE says UPDATE_FAILED.
#[kio::test]
async fn a_failed_resume_answers_its_update() {
	for version in [Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut msg = subscribe(Filter::NextObject, None);
		msg.forward = false;
		let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
		serve_until(serve.as_mut(), "the pause", || {
			!h.log.trail().is_empty() && h.track.subscription().is_none()
		})
		.await;

		h.track.abort(Error::Transport("upstream failed".into())).unwrap();
		request.push(&forward_update(version, 4, true));
		kio::clock::timeout(std::time::Duration::from_secs(10), serve)
			.await
			.expect("the failed resume ends the subscription")
			.unwrap_err();
		let wire = Wire::read(&h.log, version);
		let error = wire.sent(ietf::RequestError::ID).expect("the resume is answered");
		let done = wire.sent(ietf::PublishDone::ID).expect("the subscription ends");
		assert!(done.start() > error.end(), "{version}: {:?}", wire.messages);
		assert_eq!(
			wire.publish_done.map(|(status, _)| status),
			Some(ietf::PublishDoneStatus::UpdateFailed.code()),
			"{version}"
		);
	}
}

/// A REQUEST_UPDATE with Request ID `id` carrying only a NEW_GROUP_REQUEST for `value`,
/// framed for the subscription's stream.
fn new_group_update(version: Version, id: u64, value: u64) -> Vec<u8> {
	let mut body = Vec::new();
	ietf::SubscribeUpdate {
		new_group: Some(value),
		request_id: RequestId(id),
		subscriber_priority: None,
		forward: None,
		filter: None,
		authorization_token: None,
		fill: None,
	}
	.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
	.unwrap();
	ietf::message::framed(ietf::SubscribeUpdate::ID, &body, version)
}

/// The SUBSCRIBE_OK written on the request stream.
fn subscribe_ok(log: &Log, version: Version) -> ietf::SubscribeOk {
	let trail = log.trail();
	let request = request_stream(&trail);
	let mut bytes = Vec::new();
	for (stream, sent) in &trail {
		if let (true, Sent::Write(buf)) = (*stream == request, sent) {
			bytes.extend_from_slice(buf);
		}
	}
	let mut rest = bytes.as_slice();
	let id = crate::coding::decode_varint(&mut rest, version).unwrap();
	assert_eq!(id, ietf::SubscribeOk::ID, "not a SUBSCRIBE_OK");
	let (size, width) = ietf::message::peek_length(rest, version);
	ietf::SubscribeOk::decode_msg(&mut Decoder::new(&rest[width..width + size], version.into()), version).unwrap()
}

/// Group 4 of `h`'s track: a 3 byte first frame and a 5 byte delta, over a refresh
/// ratio of 1.
fn refresh_group(h: &Serve) -> group::Producer {
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"key".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"delta".as_slice()))
		.unwrap();
	group
}

/// A SUBSCRIBE is a join, with or without NEW_GROUP_REQUEST: a track opted in to refresh
/// wants the group past one over its ratio, and SUBSCRIBE_OK advertises DYNAMIC_GROUPS.
#[kio::test]
async fn a_subscribe_joins_under_the_refresh_ratio() {
	for version in [Version::Draft22, Version::Draft23] {
		for refresh in [Some(1), None] {
			let h = serve_track(
				version,
				crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(refresh)),
			);
			let _group = refresh_group(&h);
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let msg = ietf::Subscribe {
				new_group: Some(0),
				..subscribe(Filter::NextObject, None)
			};
			let wanted = if refresh.is_some() { 5 } else { 0 };
			let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
			serve_until(serve.as_mut(), "the join reached the track", || {
				h.track.demand().wanted_start() == Some(wanted) && !h.log.trail().is_empty()
			})
			.await;
			assert_eq!(
				subscribe_ok(&h.log, version).properties.dynamic_groups,
				refresh.is_some(),
				"{version}"
			);
		}
	}
}

/// An absolute filter has a fixed start, so its SUBSCRIBE is no join even over the ratio.
#[kio::test]
async fn an_absolute_subscribe_is_no_join() {
	let version = Version::Draft22;
	let h = serve_track(
		version,
		crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(1)),
	);
	let _group = refresh_group(&h);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let msg = subscribe(
		Filter::Absolute {
			start: Location { group: 4, object: 0 },
			end: None,
		},
		None,
	);
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
	serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !h.log.trail().is_empty()).await;
	assert_eq!(h.track.demand().wanted_start(), Some(0));
}

/// An absolute SUBSCRIBE carrying NEW_GROUP_REQUEST asks as an update would: past a group
/// the track holds, it is a join under the ratio.
#[kio::test]
async fn an_absolute_subscribe_with_a_new_group_request_joins() {
	let version = Version::Draft22;
	for (value, wanted) in [(0, 5), (5, 5), (4, 0)] {
		let h = serve_track(
			version,
			crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(1)),
		);
		let _group = refresh_group(&h);
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::Subscribe {
			new_group: Some(value),
			..subscribe(
				Filter::Absolute {
					start: Location { group: 4, object: 0 },
					end: None,
				},
				None,
			)
		};
		let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
		serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !h.log.trail().is_empty()).await;
		assert_eq!(h.track.demand().wanted_start(), Some(wanted), "{value}");
	}
}

/// An update's NEW_GROUP_REQUEST is a join on a track opted in to refresh, answered with
/// REQUEST_OK. One naming a group the track holds asks nothing.
#[kio::test]
async fn a_new_group_update_joins_a_refreshing_track() {
	for version in [Version::Draft22, Version::Draft23] {
		for (value, wanted) in [(0, 5), (5, 5), (4, 0)] {
			let h = serve_track(
				version,
				crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(1)),
			);
			let session = ScriptedSession::new(new_group_update(version, 10, value));
			let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			// Subscribed before the group, so only the update can ask for a new one.
			let subscriber = h.track.subscribe(None);
			let _group = refresh_group(&h);
			let mut serving = TrackServe::new(
				crate::driver::Transport::new(h.session.clone()),
				subscriber,
				RequestId(0),
				version,
				ServeRange::default(),
			);
			let mut finished = false;
			let mut messages =
				super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
			let mut run =
				std::pin::pin!(
					h.publisher
						.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages)
				);
			assert!(futures::poll!(run.as_mut()).is_pending(), "{version}: update ended it");
			assert_eq!(h.track.demand().wanted_start(), Some(wanted), "{version} {value}");
			let written = session.log.writes.lock().unwrap().clone();
			assert_eq!(written[0], ietf::RequestOk::ID as u8, "{version}: {written:?}");
		}
	}
}

/// A track without refresh cannot honor a NEW_GROUP_REQUEST update, which fails the
/// subscription like any update it cannot apply.
#[kio::test]
async fn a_new_group_update_without_refresh_fails() {
	for version in [Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let session = ScriptedSession::new(new_group_update(version, 10, 9));
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		let mut finished = false;
		let served = h
			.publisher
			.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages)
			.await;
		assert!(
			matches!(
				served,
				Some(Served::UpdateFailed(Error::Stream(StreamError::NotSupported)))
			),
			"{version}: {served:?}"
		);
	}
}

/// An update whose only parameters are AUTHORIZATION TOKENs holding `tokens`, framed for
/// the subscription's stream.
fn update_with_tokens(version: Version, tokens: &[&[u8]]) -> Vec<u8> {
	// Every parameter but the token is left as it is.
	let mut body = vec![2];
	body.extend(token_params(tokens));
	ietf::message::framed(ietf::SubscribeUpdate::ID, &body, version)
}

/// An update's AUTHORIZATION TOKEN that this endpoint cannot use closes the session with
/// the draft's code, as it would on the SUBSCRIBE, not only the subscription.
#[kio::test]
async fn an_update_token_that_cannot_be_used_closes_the_session() {
	for version in [Version::Draft22, Version::Draft23] {
		for (token, expected, why) in [
			(
				&[0x01, 0x07, 0x00][..],
				crate::ietf::error::session::AUTH_TOKEN_CACHE_OVERFLOW,
				"REGISTER",
			),
			(
				&[0x00, 0x07][..],
				crate::ietf::error::session::UNKNOWN_AUTH_TOKEN_ALIAS,
				"DELETE",
			),
			(
				&[0x02, 0x07][..],
				crate::ietf::error::session::UNKNOWN_AUTH_TOKEN_ALIAS,
				"USE_ALIAS",
			),
			(
				&[0x03][..],
				crate::ietf::error::session::KEY_VALUE_FORMATTING,
				"USE_VALUE without a type",
			),
		] {
			let h = serve(version);
			let session = ScriptedSession::per_stream(vec![update_with_tokens(version, &[token])]);
			let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let mut messages =
				super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
			let mut serving = TrackServe::new(
				crate::driver::Transport::new(h.session.clone()),
				h.track.subscribe(None),
				RequestId(0),
				version,
				ServeRange::default(),
			);
			let mut finished = false;
			let served = h
				.publisher
				.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages)
				.await;
			assert!(
				matches!(served, Some(Served::Track(Err(_)) | Served::UpdateFailed(_))),
				"{version} {why}: {served:?}"
			);
			let codes: Vec<u32> = h.log.closes().into_iter().map(|(code, _)| code).collect();
			assert_eq!(codes, vec![expected.to_code()], "{version} {why}");
		}
	}
}

/// A parameter block of AUTHORIZATION TOKENs. Each key is coded as a delta from the one
/// before, so a repeat is 0.
fn token_params(tokens: &[&[u8]]) -> Vec<u8> {
	let mut params = vec![tokens.len() as u8];
	for (i, token) in tokens.iter().enumerate() {
		let delta = i > 0;
		params.extend([if delta { 0 } else { 0x03 }, token.len() as u8]);
		params.extend(*token);
	}
	params
}

/// USE_VALUE, type 0, value 0xAA.
const TOKEN: &[u8] = &[0x03, 0x00, 0xAA];

/// Section 8.9: a request whose tokens repeat is rejected MALFORMED_AUTH_TOKEN (0x4).
/// Distinct tokens are legal but refused NOT_SUPPORTED,
/// since authorizing on one would ignore the rest. Either way the session stays open, and
/// a single token is answered as usual.
#[kio::test]
async fn a_request_with_repeated_or_several_tokens_is_refused_alone() {
	for (version, malformed) in [(Version::Draft22, 0x4), (Version::Draft23, 0x4)] {
		let request = |tokens: &[&[u8]]| {
			let mut body = track_status("room", true, version);
			assert_eq!(body.pop(), Some(0), "{version}");
			body.extend(token_params(tokens));
			body
		};

		let code = refusal(version, ietf::TrackStatus::ID, request(&[TOKEN, TOKEN])).await;
		assert_eq!(code, malformed, "{version}");

		let other = [0x03, 0x00, 0xBB];
		let code = refusal(version, ietf::TrackStatus::ID, request(&[TOKEN, &other])).await;
		let unsupported = request::to_code(
			&Error::Stream(StreamError::NotSupported),
			request::Kind::TrackStatus,
			version,
		);
		assert_eq!(code, unsupported, "{version}: several tokens");

		// Junk after the tokens still closes the session: a token refusal must not hide it.
		for tokens in [[TOKEN, TOKEN], [TOKEN, &other]] {
			let mut body = request(&tokens);
			body.push(0);
			let h = serve(version);
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let closed = h
				.publisher
				.clone()
				.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream)
				.err();
			assert!(matches!(closed, Some(Error::WrongSize)), "{version}: {closed:?}");
		}

		let h = serve(version);
		assert_eq!(answer_code(&h, request(&[TOKEN]), version).await, None, "{version}");
	}
}

/// An update whose tokens repeat is answered MALFORMED_AUTH_TOKEN rather than
/// NOT_SUPPORTED, and one with several distinct tokens NOT_SUPPORTED. Either fails only its
/// subscription.
#[kio::test]
async fn a_repeated_or_several_update_tokens_are_refused() {
	let other: &[u8] = &[0x03, 0x00, 0xBB];
	for (version, tokens, code) in [
		(Version::Draft22, [TOKEN, TOKEN], 0x4),
		(Version::Draft22, [TOKEN, other], 0x3),
		(Version::Draft23, [TOKEN, TOKEN], 0x4),
		(Version::Draft23, [TOKEN, other], 0x3),
	] {
		let h = serve(version);
		let session = ScriptedSession::per_stream(vec![update_with_tokens(version, &tokens)]);
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		let mut finished = false;
		let mut run =
			std::pin::pin!(
				h.publisher
					.run_subscription(&mut stream, &mut serving, &mut finished, &mut messages)
			);
		let mut served = None;
		for _ in 0..50 {
			if let std::task::Poll::Ready(done) = futures::poll!(run.as_mut()) {
				served = Some(done);
				break;
			}
			settle().await;
		}
		assert!(
			matches!(
				served,
				Some(Some(Served::UpdateFailed(Error::Stream(StreamError::NotSupported))))
			),
			"{version}: {served:?}"
		);
		assert!(h.log.closes().is_empty(), "{version}: the session closed");

		let wire = session.log.writes.lock().unwrap().clone();
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID, "{version}");
		let error = ietf::RequestError::decode(&mut buf, version).unwrap();
		assert_eq!(error.error_code, code, "{version}");
	}
}

#[kio::test]
async fn subscription_track_property_filter_closes_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let session = ScriptedSession::new(ietf::message::framed(0x02, &[2, 1, 0x29, 2, 0, 0], version));
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		let result = h
			.publisher
			.run_subscription(&mut stream, &mut serving, &mut false, &mut messages)
			.await;
		assert!(
			matches!(result, Some(Served::Track(Err(Error::Decode(_))))),
			"{version}: {result:?}"
		);
		assert_eq!(
			h.log.closes().iter().map(|(code, _)| *code).collect::<Vec<_>>(),
			[0x03],
			"{version}"
		);
		assert!(session.log.writes.lock().unwrap().is_empty(), "no REQUEST_ERROR");
	}
}

/// A source track failing to decode ends only the subscriptions it feeds, not the requester's session.
#[kio::test]
async fn source_decode_failure_keeps_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let session = ScriptedSession::new(Vec::new());
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages =
			super::super::request_stream::Messages::new(crate::driver::Transport::new(h.session.clone()));
		let mut serving = TrackServe::new(
			crate::driver::Transport::new(h.session.clone()),
			h.track.subscribe(None),
			RequestId(0),
			version,
			ServeRange::default(),
		);
		h.track.clone().abort(Error::Decode(DecodeError::InvalidValue)).unwrap();
		let result = h
			.publisher
			.run_subscription(&mut stream, &mut serving, &mut false, &mut messages)
			.await;
		assert!(
			matches!(result, Some(Served::Track(Err(Error::Decode(_))))),
			"{version}: {result:?}"
		);
		assert!(h.log.closes().is_empty(), "{version}: the session closed");
	}
}

#[kio::test]
async fn namespace_updates_do_not_postpone_an_auth_withdrawal() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		settle().await;
		let session = ScriptedSession::new(Vec::new());
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut running = std::pin::pin!(h.publisher.clone().run_subscribe_namespace_stream(
			stream,
			ietf::SubscribeNamespace {
				authorization_token: None,
				request_id: RequestId(0),
				namespace: crate::Path::empty(),
				hidden: false
			}
		));
		assert!(futures::poll!(running.as_mut()).is_pending());
		let mark = session.log.writes.lock().unwrap().len();
		h.publisher.auth.handle().authorize(&crate::auth::Grant::default());
		// An otherwise valid no-op update is ready at the same time as revocation.
		session.push(&ietf::message::framed(0x02, &[2, 0], version));
		assert!(futures::poll!(running.as_mut()).is_pending());
		let answer = session.log.writes.lock().unwrap().clone();
		let mut wire = Decoder::new(&answer[mark..], version.into());
		assert_eq!(
			wire.varint().unwrap(),
			ietf::NamespaceDone::ID,
			"{version}: withdrawal precedes update OK"
		);
		assert_eq!(
			ietf::NamespaceDone::decode(&mut wire, version).unwrap().suffix.as_str(),
			"room"
		);
		assert_eq!(wire.varint().unwrap(), ietf::RequestOk::ID);
		ietf::RequestOk::decode(&mut wire, version).unwrap();
		assert!(wire.is_empty());
	}
}

/// A refused namespace update waits for its REQUEST_ERROR to be acknowledged instead of
/// letting the writer's drop reset discard it.
#[kio::test]
async fn refused_namespace_update_is_delivered_before_the_stream_ends() {
	let version = Version::Draft22;
	let h = serve(version);
	settle().await;
	let session = ScriptedSession::new(Vec::new()).with_unacked_fin();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(0),
		namespace: crate::Path::from_static("room"),
		hidden: false,
	};
	let mut running = std::pin::pin!(h.publisher.clone().run_subscribe_namespace_stream(stream, msg));
	assert!(futures::poll!(running.as_mut()).is_pending());
	// Request ID 2; TRACK_NAMESPACE_PREFIX is the reserved one-field tuple ".session".
	let mut update = vec![0x02, 0, 13, 2, 1, 0x34, 1, 8];
	update.extend_from_slice(b".session");
	session.push(&update);
	assert!(
		futures::poll!(running.as_mut()).is_pending(),
		"{version}: ended before the ack"
	);
	assert!(
		session
			.log
			.trail()
			.iter()
			.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
		"{version}: no FIN"
	);
	assert!(session.log.resets().is_empty(), "{version}: the refusal was reset");
	assert!(h.log.closes().is_empty(), "{version}: the session closed");
}

#[kio::test]
async fn namespace_updates_move_the_prefix_after_acknowledgement() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		let _old = h
			._origin
			.announce("old/first", crate::origin::RouteInfo::new())
			.unwrap();
		let _new = h
			._origin
			.announce("new/second", crate::origin::RouteInfo::new())
			.unwrap();
		settle().await;
		let session = ScriptedSession::new(Vec::new());
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::SubscribeNamespace {
			authorization_token: None,
			request_id: RequestId(0),
			namespace: crate::Path::from_static("old"),
			hidden: false,
		};
		let mut running = std::pin::pin!(h.publisher.clone().run_subscribe_namespace_stream(stream, msg));
		assert!(futures::poll!(running.as_mut()).is_pending());
		let first = session.log.writes.lock().unwrap().clone();
		let mut wire = Decoder::new(&first, version.into());
		assert_eq!(wire.varint().unwrap(), ietf::RequestOk::ID);
		ietf::RequestOk::decode(&mut wire, version).unwrap();
		assert_eq!(wire.varint().unwrap(), ietf::Namespace::ID);
		assert_eq!(
			ietf::Namespace::decode(&mut wire, version).unwrap().suffix.as_str(),
			"first"
		);
		assert!(wire.is_empty());
		// Request ID 2; TRACK_NAMESPACE_PREFIX is the one-field tuple "new".
		let update = ietf::message::framed(0x02, &[2, 1, 0x34, 1, 3, b'n', b'e', b'w'], version);
		// Partial messages do not consume the update or change the current prefix.
		session.push(&update[..6]);
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(*session.log.writes.lock().unwrap(), first);
		session.push(&update[6..]);
		assert!(futures::poll!(running.as_mut()).is_pending());
		let answer = session.log.writes.lock().unwrap().clone();
		let mut wire = Decoder::new(&answer[first.len()..], version.into());
		assert_eq!(wire.varint().unwrap(), ietf::NamespaceDone::ID, "{version}");
		assert_eq!(
			ietf::NamespaceDone::decode(&mut wire, version).unwrap().suffix.as_str(),
			"first"
		);
		assert_eq!(wire.varint().unwrap(), ietf::RequestOk::ID, "{version}");
		ietf::RequestOk::decode(&mut wire, version).unwrap();
		assert_eq!(wire.varint().unwrap(), ietf::Namespace::ID, "{version}");
		assert_eq!(
			ietf::Namespace::decode(&mut wire, version).unwrap().suffix.as_str(),
			"second"
		);
		assert!(wire.is_empty());
	}
}

/// A SUBSCRIBE_NAMESPACE on `version` for every namespace, served by a publisher whose
/// application verifies request tokens, with the requester's stream and the acceptor.
async fn token_namespaces(version: Version) -> TokenNamespaces {
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	// A scope of nothing, so only the request's token admits what it advertises.
	auth.handle().authorize(&crate::auth::Grant::default());
	let h = serve_with_auth(version, auth, Vec::new());
	settle().await;
	let session = ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: Some(request_token()),
		request_id: RequestId(0),
		namespace: crate::Path::empty(),
		hidden: false,
	};
	let mut running: Running = Box::pin(h.publisher.clone().run_subscribe_namespace_stream(stream, msg));
	let request = taken_token(&mut running, &mut requests).await;
	let issued = request.accept(crate::auth::Grant::all());
	assert!(futures::poll!(running.as_mut()).is_pending());
	assert_eq!(
		written_since(&session, 0, version),
		[
			(ietf::RequestOk::ID, String::new()),
			(ietf::Namespace::ID, "room".to_string()),
		],
		"{version}"
	);
	(h, requests, session, running, issued)
}

/// What [`token_namespaces`] returns: the serving harness, the acceptor's queue, the
/// request's stream, the running request, and the grant that admitted it.
type TokenNamespaces = (
	Serve,
	crate::auth::Requests,
	ScriptedSession,
	Running,
	crate::auth::Issued,
);

type Running = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>>>>;

/// Poll `running` until the acceptor holds a token, which stays unanswered.
async fn taken_token(running: &mut Running, requests: &mut crate::auth::Requests) -> crate::auth::Request {
	for _ in 0..10 {
		assert!(futures::poll!(running.as_mut()).is_pending(), "verification is pending");
		if let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop()) {
			return request;
		}
		settle().await;
	}
	panic!("the acceptor never saw the token");
}

/// The messages written to `session` since `mark`, by type and, for a NAMESPACE or
/// NAMESPACE_DONE, suffix.
fn written_since(session: &ScriptedSession, mark: usize, version: Version) -> Vec<(u64, String)> {
	let wire = session.log.writes.lock().unwrap().clone();
	let mut wire = Decoder::new(&wire[mark..], version.into());
	let mut messages = Vec::new();
	while !wire.is_empty() {
		let id = wire.varint().unwrap();
		let suffix = match id {
			ietf::RequestOk::ID => {
				ietf::RequestOk::decode(&mut wire, version).unwrap();
				String::new()
			}
			ietf::Namespace::ID => ietf::Namespace::decode(&mut wire, version).unwrap().suffix.to_string(),
			ietf::NamespaceDone::ID => ietf::NamespaceDone::decode(&mut wire, version)
				.unwrap()
				.suffix
				.to_string(),
			other => panic!("{version}: unexpected message {other:#x}"),
		};
		messages.push((id, suffix));
	}
	messages
}

/// An update's token verifies in the background: the update is answered at once, and
/// announcements flow while the acceptor decides.
#[kio::test]
async fn a_pending_update_token_does_not_hold_up_announcements() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (h, mut requests, session, mut running, _issued) = token_namespaces(version).await;
		let mark = session.log.writes.lock().unwrap().len();
		session.push(&update_with_tokens(version, &[TOKEN]));
		let request = taken_token(&mut running, &mut requests).await;

		let other = h._origin.announce("other", crate::origin::RouteInfo::new()).unwrap();
		settle().await;
		assert!(futures::poll!(running.as_mut()).is_pending());
		drop(other);
		settle().await;
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(
			written_since(&session, mark, version),
			[
				(ietf::RequestOk::ID, String::new()),
				(ietf::Namespace::ID, "other".to_string()),
				(ietf::NamespaceDone::ID, "other".to_string()),
			],
			"{version}: answered, then advertised, while the token is pending"
		);

		let _issued = request.accept(crate::auth::Grant::all());
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(
			written_since(&session, mark, version).len(),
			3,
			"{version}: the verdict owes nothing more"
		);
	}
}

/// An update behind one whose token is still verifying is answered after it, in the order
/// they were asked in, without waiting on the verdict.
#[kio::test]
async fn updates_behind_a_pending_token_are_answered_in_order() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (_h, mut requests, session, mut running, _issued) = token_namespaces(version).await;
		let mark = session.log.writes.lock().unwrap().len();
		session.push(&update_with_tokens(version, &[TOKEN]));
		let _request = taken_token(&mut running, &mut requests).await;
		// Request ID 4; TRACK_NAMESPACE_PREFIX is the one-field tuple "room".
		session.push(&ietf::message::framed(
			0x02,
			&[4, 1, 0x34, 1, 4, b'r', b'o', b'o', b'm'],
			version,
		));
		for _ in 0..10 {
			assert!(futures::poll!(running.as_mut()).is_pending());
			settle().await;
		}
		assert_eq!(
			written_since(&session, mark, version),
			[
				(ietf::RequestOk::ID, String::new()),
				(ietf::NamespaceDone::ID, "room".to_string()),
				(ietf::RequestOk::ID, String::new()),
				(ietf::Namespace::ID, String::new()),
			],
			"{version}: the token's answer, then the move to the new prefix"
		);
	}
}

/// A narrowed grant withdraws what it no longer covers while a renewal's token is still
/// being verified; the renewal, once granted, covers it again and replaces the grant it
/// renewed, which the acceptor then finds withdrawn and can no longer narrow.
#[kio::test]
async fn narrowing_withdraws_while_an_update_token_is_pending() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (_h, mut requests, session, mut running, issued) = token_namespaces(version).await;
		let mark = session.log.writes.lock().unwrap().len();
		session.push(&update_with_tokens(version, &[TOKEN]));
		let request = taken_token(&mut running, &mut requests).await;

		let narrow = {
			let mut grant = crate::auth::Grant::default();
			grant.subscribe = crate::Prefix::try_from("other").unwrap().into();
			grant
		};
		issued.update(narrow.clone());
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(
			written_since(&session, mark, version),
			[
				(ietf::RequestOk::ID, String::new()),
				(ietf::NamespaceDone::ID, "room".to_string()),
			],
			"{version}: answered, then withdrawn while the token is pending"
		);

		let _renewed = request.accept(crate::auth::Grant::all());
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(
			written_since(&session, mark, version)[2..],
			[(ietf::Namespace::ID, "room".to_string())],
			"{version}: the renewal's grant joins the scope, covering what the narrowed grant no longer does"
		);
		assert!(
			matches!(
				futures::FutureExt::now_or_never(issued.closed()),
				Some(Error::Stream(StreamError::Cancel))
			),
			"{version}: the renewal replaced the grant it renewed"
		);
		issued.update(narrow);
		assert!(futures::poll!(running.as_mut()).is_pending());
		assert_eq!(
			written_since(&session, mark, version).len(),
			3,
			"{version}: a replaced grant narrows nothing"
		);
	}
}

/// A token an update names on a SUBSCRIBE_NAMESPACE the session admitted is a session
/// token like any other: it reaches the acceptor, and its grant answers the update.
#[kio::test]
async fn a_token_on_a_session_namespace_update_renews_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let auth = crate::auth::Link::new(false);
		let mut requests = auth.handle().requests();
		let h = serve_with_auth(version, auth, Vec::new());
		settle().await;
		let session = ScriptedSession::new(Vec::new());
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::SubscribeNamespace {
			authorization_token: None,
			request_id: RequestId(0),
			namespace: crate::Path::empty(),
			hidden: false,
		};
		let mut running: Running = Box::pin(h.publisher.clone().run_subscribe_namespace_stream(stream, msg));
		assert!(futures::poll!(running.as_mut()).is_pending());
		let mark = session.log.writes.lock().unwrap().len();
		session.push(&update_with_tokens(version, &[TOKEN]));
		let request = taken_token(&mut running, &mut requests).await;
		let _issued = request.accept(crate::auth::Grant::all());
		for _ in 0..10 {
			assert!(
				futures::poll!(running.as_mut()).is_pending(),
				"{version}: the request ended"
			);
			settle().await;
		}
		assert_eq!(
			written_since(&session, mark, version),
			[(ietf::RequestOk::ID, String::new())],
			"{version}: the update was not answered"
		);
	}
}

#[kio::test]
async fn namespace_requester_fin_is_version_gated() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		kio::clock::sim::yield_now().await;
		let session = ScriptedSession::per_stream_eof(vec![vec![]]);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::SubscribeNamespace {
			authorization_token: None,
			request_id: RequestId(0),
			namespace: crate::Path::from_static(""),
			hidden: false,
		};
		let mut run = std::pin::pin!(h.publisher.clone().run_subscribe_namespace_stream(stream, msg));
		assert_eq!(
			futures::poll!(run.as_mut()).is_ready(),
			super::super::request_stream::fin_cancels(version),
			"{version}"
		);
	}
}

/// A distinctive request id, so `[FetchHeader::TYPE, REQUEST_ID]` is a usable needle.
const REQUEST_ID: u64 = 0x2B;

fn subscribe(filter: Filter, fill: Option<ietf::Fill>) -> ietf::Subscribe<'static> {
	ietf::Subscribe {
		new_group: None,
		request_id: RequestId(REQUEST_ID),
		track_namespace: crate::Path::from_static("room"),
		track_name: "video".into(),
		subscriber_priority: 128,
		group_order: GroupOrder::Descending,
		filter,
		fill,
		properties_wanted: true,
		forward: true,
		rendezvous: false,
		range_filters: false,
		authorization_token: None,
	}
}

/// The bytes that begin every fill fetch stream.
const FETCH_STREAM: &[u8] = &[FetchHeader::TYPE as u8, REQUEST_ID as u8];

/// Serve `msg` against the live track, then finish the track so the subscription
/// completes. Subscribing after the finish would be rejected instead of served.
async fn run_live(h: &mut Serve, msg: ietf::Subscribe<'static>) {
	// `create_broadcast` registers the broadcast from a spawned task, so yield to the
	// runtime before subscribing or the lookup 404s.
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;

	let session = h.session.clone();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), h.publisher.version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));

	// Everything cached serves immediately; the subscription then parks at the live
	// edge, which is where the track is allowed to finish.
	for _ in 0..200 {
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"subscription ended before the track finished"
		);
	}

	h.track.finish_shared().unwrap();
	served(h, serve).await;
	h.session.reopen();
}

/// Drive `serving` to a clean end once its track has finished. A draft-18 subscription
/// whose track ended keeps its join until the subscriber closes the request, so close it
/// once PUBLISH_DONE is out.
async fn served(h: &Serve, mut serving: std::pin::Pin<&mut impl Future<Output = Result<(), Error>>>) {
	while futures::poll!(serving.as_mut()).map(Result::unwrap).is_pending() {
		if publish_done_sent(h) {
			h.session.close(Close::Fin);
		}
		kio::clock::sim::yield_now().await;
	}
}

/// Whether the subscription's request stream carries PUBLISH_DONE yet.
fn publish_done_sent(h: &Serve) -> bool {
	!h.log.trail().is_empty() && Wire::read(&h.log, h.publisher.version).publish_done.is_some()
}

/// A subscribe for a broadcast we do not serve is refused with the negotiated draft's own
/// "does not exist" value, 0x10, not 0x4 (MALFORMED_AUTH_TOKEN): a peer told the wrong
/// one re-authenticates instead of waiting for the announcement. The reply is encoded here rather than matched by code alone, so
/// a value slipping outside the draft's table cannot pass, and the reason phrase is the
/// origin's own, which is what carries a refusal the registry has no value for. The
/// publisher may still come up, so the refusal invites a retry.
#[kio::test]
async fn a_missing_broadcast_is_refused_with_the_draft_s_code() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let error_code = 0x10;

		let h = serve(version);
		let session = h.session.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();

		let mut msg = subscribe(Filter::NextObject, None);
		msg.track_namespace = crate::Path::from_static("absent");

		h.publisher.clone().run_subscribe_stream(stream, msg).await.unwrap();

		let expected = {
			let log = crate::lite::test_transport::Log::default();
			let mut writer = crate::coding::Writer::new(
				crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
				version,
			);

			writer.varint(ietf::RequestError::ID).await.unwrap();
			writer
				.encode(&ietf::RequestError {
					error_code,
					reason_phrase: Error::Stream(StreamError::Unroutable).to_string().into(),
					retry_interval: crate::auth::RETRY_INITIAL.as_millis() as u64,
				})
				.await
				.unwrap();

			log.writes.lock().unwrap().clone()
		};

		assert_eq!(
			occurrences(&h.log, &expected),
			1,
			"{version} must refuse a missing broadcast with {error_code:#x}"
		);
	}
}

const ALL_VERSIONS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

fn track_status(namespace: &str, wanted: bool, version: Version) -> Vec<u8> {
	let msg = ietf::TrackStatus {
		authorization_token: None,
		request_id: RequestId(REQUEST_ID),
		track_namespace: crate::Path::new(namespace).unwrap(),
		track_name: "video".into(),
		properties_wanted: wanted,
	};
	let mut body = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
		.unwrap();
	body
}

/// A requester may FIN right after TRACK_STATUS, since nothing can follow it (moxygen
/// does). That ends its input and is still answered, on draft 18 too.
#[kio::test]
async fn track_status_finished_at_once_is_answered() {
	for version in ALL_VERSIONS {
		let h = serve_session(
			version,
			track::Info::timed(),
			ScriptedSession::per_stream_eof(vec![Vec::new()]),
		);
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.trail().len();
		let body = track_status("room", true, version);
		let task = kio::wait(
			h.publisher
				.clone()
				.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream)
				.unwrap(),
		);
		kio::clock::timeout(std::time::Duration::from_secs(1), task)
			.await
			.unwrap_or_else(|_| panic!("{version}: never answered"));

		let trail = h.log.trail()[mark..].to_vec();
		let wire: Vec<u8> = trail
			.iter()
			.filter_map(|(_, sent)| match sent {
				Sent::Write(bytes) => Some(bytes.clone()),
				_ => None,
			})
			.flatten()
			.collect();
		assert!(!wire.is_empty(), "{version}: not answered");
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::TrackStatusOk::ID, "{version}");
		ietf::TrackStatusOk::decode(&mut buf, version).unwrap();
		assert!(
			matches!(trail.last(), Some((_, Sent::Finish))),
			"{version}: the answer did not end with a FIN: {trail:?}"
		);
		assert!(h.log.resets().is_empty(), "{version}: reset");
	}
}

/// TRACK_STATUS gets what a SUBSCRIBE_OK would carry, as far as each draft's answer has
/// room, without subscribing to the track. INCLUDE_PROPERTIES=0 empties the properties.
#[kio::test]
async fn track_status_is_answered_on_every_draft() {
	for version in ALL_VERSIONS {
		for wanted in [true, false] {
			let h = serve(version);
			let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"a".as_slice()))
				.unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"b".as_slice()))
				.unwrap();
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;

			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let mark = h.log.writes.lock().unwrap().len();
			let body = track_status("room", wanted, version);
			kio::wait(
				h.publisher
					.clone()
					.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream)
					.unwrap(),
			)
			.await;
			assert!(h.log.resets().is_empty(), "{version}: the answer was reset");
			assert!(h.track.subscription().is_none(), "{version}: TRACK_STATUS subscribed");

			let wire = h.log.writes.lock().unwrap()[mark..].to_vec();
			let mut buf = Decoder::new(&wire, version.into());
			assert_eq!(buf.varint().unwrap(), ietf::TrackStatusOk::ID, "{version}");
			let ok = ietf::TrackStatusOk::decode(&mut buf, version).unwrap();
			assert!(buf.is_empty(), "{version}: trailing bytes");

			let expected = match version {
				// Only draft-22 can carry the opt-out.
				_ if !wanted && Filter::is_draft20(version) => ietf::Properties::default(),
				_ => track_properties(&track::Info::timed(), true, version, true).unwrap(),
			};
			assert_eq!(
				ok,
				ietf::TrackStatusOk {
					largest: Some(Location { group: 4, object: 1 }),
					properties: expected,
				},
				"{version} wanted={wanted}"
			);
		}
	}
}

/// TRACK_STATUS names the Largest Object by its timestamp Object ID on every draft, whether
/// or not it asked for Track Properties, as every other request numbers it.
#[kio::test]
async fn track_status_largest_is_a_timestamp_id_without_properties() {
	for (version, wanted) in ALL_VERSIONS.into_iter().flat_map(|v| [(v, true), (v, false)]) {
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"a".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(11).unwrap(), b"b".as_slice()))
			.unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;

		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		let body = track_status("room", wanted, version);
		kio::wait(
			h.publisher
				.clone()
				.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream)
				.unwrap(),
		)
		.await;

		let wire = h.log.writes.lock().unwrap()[mark..].to_vec();
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::TrackStatusOk::ID);
		let ok = ietf::TrackStatusOk::decode(&mut buf, version).unwrap();
		assert_eq!(
			ok.largest,
			Some(Location { group: 4, object: 7 }),
			"{version} wanted={wanted}"
		);
	}
}

/// A TRACK_STATUS outside what the peer may subscribe to is refused before the track
/// resolves, and one whose grant narrows while it resolves is refused too.
#[kio::test]
async fn track_status_outside_the_grant_is_refused() {
	let nothing = || {
		let mut grant = crate::auth::Grant::default();
		grant.publish = Default::default();
		grant.subscribe = Default::default();
		grant.expires = None;
		grant
	};
	let unauthorized = |version| {
		request::to_code(
			&Error::Stream(StreamError::Unauthorized),
			request::Kind::TrackStatus,
			version,
		)
	};

	for version in ALL_VERSIONS {
		let mut h = serve(version);
		let claim = h._origin.forward("live", crate::origin::RouteInfo::new()).unwrap();
		let auth = crate::auth::Link::new(false);
		auth.handle().authorize(&nothing());
		h.publisher = h.publisher.clone().with_auth(auth);
		let code = kio::clock::timeout(
			std::time::Duration::from_secs(1),
			answer_code(&h, track_status("live/cam", true, version), version),
		)
		.await
		.unwrap_or_else(|_| panic!("{version}: waited on a broadcast it may not answer for"));
		assert_eq!(code, Some(unauthorized(version)), "{version}: denied up front");
		use futures::FutureExt;
		assert!(
			claim.requested().now_or_never().is_none(),
			"{version}: a denied request reached the origin"
		);
	}

	for version in ALL_VERSIONS {
		let mut h = serve(version);
		let claim = h._origin.forward("live", crate::origin::RouteInfo::new()).unwrap();
		let auth = crate::auth::Link::new(false);
		h.publisher = h.publisher.clone().with_auth(auth.clone());

		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		let body = track_status("live/cam", true, version);
		let mut answer = std::pin::pin!(kio::wait(
			h.publisher
				.clone()
				.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream,)
				.unwrap()
		));
		assert!(futures::poll!(answer.as_mut()).is_pending(), "{version}");

		// Parked resolving the broadcast when the grant narrows.
		let request = claim.requested().await.unwrap();
		auth.handle().authorize(&nothing());
		let output = crate::broadcast::Info::new().produce();
		let _track = output.create_track("video", None).unwrap();
		request.serve(&output);
		answer.await;

		let code = refusal_code(&h.log.writes.lock().unwrap()[mark..], version);
		assert_eq!(code, Some(unauthorized(version)), "{version}: narrowed while resolving");
	}
}

/// A TRACK_STATUS's token is a session token: its grant joins the scope, outliving the
/// request, and admits the next unnamed request too.
#[kio::test]
async fn a_track_status_token_joins_the_scope() {
	for version in ALL_VERSIONS {
		let mut h = serve(version);
		let auth = crate::auth::Link::new(false);
		let mut requests = auth.handle().requests();
		auth.handle().authorize(&crate::auth::Grant::default());
		h.publisher = h.publisher.clone().with_auth(auth);
		let mut body = track_status("room", true, version);
		assert_eq!(body.pop(), Some(0));
		body.extend([0x01, 0x03, 0x03, 0x03, 0x00, 0xAA]);
		let answer = answer_code(&h, body, version);
		let (code, issued) = futures::join!(answer, async {
			requests.next().await.unwrap().accept(crate::auth::Grant::all())
		});
		assert_eq!(code, None);
		assert!(futures::FutureExt::now_or_never(issued.closed()).is_none());
		assert_eq!(
			answer_code(&h, track_status("room", true, version), version).await,
			None
		);
		issued.revoke(crate::SessionError::Expired, "expired");
		let unauthorized = request::to_code(
			&Error::Stream(StreamError::Unauthorized),
			request::Kind::TrackStatus,
			version,
		);
		assert_eq!(
			answer_code(&h, track_status("room", true, version), version).await,
			Some(unauthorized),
			"a revoked token left the scope"
		);
	}
}

/// A TRACK_STATUS answer parked on its request stream when the grant narrows is reset,
/// never delivered once the stream drains.
#[kio::test]
async fn track_status_narrowed_while_answering_is_reset() {
	for version in ALL_VERSIONS {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let _track = broadcast.broadcast().create_track("video", None).unwrap();
		settle().await;

		let bi = kio::Producer::new(true);
		let session = SinkSession::gated_bi(bi.consume());
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let auth = crate::auth::Link::new(false);
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		)
		.with_auth(auth.clone());

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mark = session.log.writes.lock().unwrap().len();
		// The request stream stops taking writes, so the answer parks on it.
		{
			let Ok(mut writable) = bi.write() else {
				panic!("request stream gate closed");
			};
			*writable = false;
		}
		let mut answer = std::pin::pin!(publisher.clone().run_track_status_stream(
			stream,
			ietf::TrackStatus {
				authorization_token: None,
				request_id: RequestId(REQUEST_ID),
				track_namespace: crate::Path::from_static("room"),
				track_name: "video".into(),
				properties_wanted: true,
			},
		));
		for _ in 0..100 {
			assert!(futures::poll!(answer.as_mut()).is_pending(), "{version}: never parked");
			kio::clock::sim::yield_now().await;
		}

		auth.handle().authorize(&{
			let mut grant = crate::auth::Grant::default();
			grant.publish = Default::default();
			grant.subscribe = Default::default();
			grant.expires = None;
			grant
		});
		{
			let Ok(mut writable) = bi.write() else {
				panic!("request stream gate closed");
			};
			*writable = true;
		}
		let res = kio::clock::timeout(std::time::Duration::from_secs(1), answer)
			.await
			.unwrap_or_else(|_| panic!("{version}: still answering after the grant narrowed"));
		assert!(
			matches!(res, Err(Error::Stream(StreamError::Unauthorized))),
			"{version}: {res:?}"
		);
		// The sink logs a write only once its gate lets it through, so even the parked
		// first write never landed.
		assert!(
			session.log.writes.lock().unwrap()[mark..].is_empty(),
			"{version}: the answer went out after the grant narrowed"
		);
		assert!(!session.log.resets().is_empty(), "{version}: the answer was not reset");
	}
}

/// Run one TRACK_STATUS to its end, returning the refusal code it got, if any.
async fn answer_code(h: &Serve, body: Vec<u8>, version: Version) -> Option<u64> {
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mark = h.log.writes.lock().unwrap().len();
	kio::wait(
		h.publisher
			.clone()
			.handle_stream(ietf::TrackStatus::ID, ietf::Body(bytes::Bytes::from(body)), stream)
			.unwrap(),
	)
	.await;
	refusal_code(&h.log.writes.lock().unwrap()[mark..], version)
}

/// The refusal code on the wire, or `None` for any other answer.
fn refusal_code(wire: &[u8], version: Version) -> Option<u64> {
	let mut buf = Decoder::new(wire, version.into());
	let id = buf.varint().unwrap();
	match version {
		_ if id == ietf::RequestError::ID => Some(ietf::RequestError::decode(&mut buf, version).unwrap().error_code),
		_ => None,
	}
}

/// A TRACK_STATUS for a broadcast we do not serve is refused as a SUBSCRIBE would be.
#[kio::test]
async fn track_status_for_a_missing_broadcast_is_refused() {
	for version in ALL_VERSIONS {
		let code = refusal(version, ietf::TrackStatus::ID, track_status("absent", true, version)).await;
		let expected = 0x10;
		assert_eq!(code, expected, "{version}");
	}
}

/// Nothing sends a Timestamp object property: a timed track's frame times stay on the
/// track's side, whether or not SUBSCRIBE_OK declares its TIMESCALE.
#[kio::test]
async fn objects_carry_no_timestamp() {
	let version = Version::Draft22;
	let stamp = crate::Timestamp::from_millis(123_456).unwrap();
	let mut timestamp = Vec::new();
	let mut encoder = Encoder::new(&mut timestamp, version.into());
	encoder.varint(0x10).unwrap();
	encoder.varint(stamp.value()).unwrap();

	for wanted in [true, false] {
		let mut h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group.write_frame(Frame::new(stamp, b"stamped".as_slice())).unwrap();
		group.finish().unwrap();

		let mut msg = subscribe(Filter::Unfiltered, None);
		msg.properties_wanted = wanted;
		run_live(&mut h, msg).await;

		assert_eq!(occurrences(&h.log, b"stamped"), 1, "wanted={wanted}");
		assert_eq!(occurrences(&h.log, &timestamp), 0, "wanted={wanted}");
	}
}

/// A timed track's Object IDs are its timestamps on every draft, whether or not the request
/// asked for Track Properties, so one Object ID names one frame on every request.
#[kio::test]
async fn timestamp_object_ids_ignore_properties_wanted() {
	for (version, wanted) in ALL_VERSIONS.into_iter().flat_map(|v| [(v, true), (v, false)]) {
		let mut h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"t0".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(7).unwrap(), b"t1".as_slice()))
			.unwrap();
		group.finish().unwrap();

		let mut msg = subscribe(Filter::Unfiltered, None);
		msg.properties_wanted = wanted;
		run_live(&mut h, msg).await;

		// Object ID 7 follows 0 as delta 6, with an empty properties block.
		assert_eq!(
			occurrences(&h.log, &[6, 0, 2, b't', b'1']),
			1,
			"{version} wanted={wanted}"
		);
	}
}

/// Dispatch one request stream, returning the refusal code it wrote.
///
/// `handle_stream` returning `Ok` is what keeps the session open: the dispatch loop
/// closes the session over an `Err`.
async fn refusal(version: Version, id: u64, body: Vec<u8>) -> u64 {
	let h = serve(version);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mark = h.log.writes.lock().unwrap().len();
	kio::wait(
		h.publisher
			.clone()
			.handle_stream(id, ietf::Body(bytes::Bytes::from(body)), stream)
			.unwrap_or_else(|e| panic!("{version}: the request closed the session: {e}")),
	)
	.await;
	assert!(h.log.resets().is_empty(), "{version}: refusal was reset");

	let wire = h.log.writes.lock().unwrap()[mark..].to_vec();
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID);
	ietf::RequestError::decode(&mut buf, version).unwrap().error_code
}

#[kio::test]
async fn range_filters_over_the_default_limit_get_invalid_filter() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let h = serve(version);
		for fetch in [false, true] {
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let mark = h.log.writes.lock().unwrap().len();
			if fetch {
				h.publisher
					.clone()
					.run_fetch_stream(
						stream,
						ietf::Fetch {
							authorization_token: None,
							request_id: RequestId(REQUEST_ID),
							subscriber_priority: 128,
							group_order: GroupOrder::Descending,
							fetch_type: if Filter::is_draft20(version) {
								FetchType::Filtered {
									namespace: crate::Path::from_static("room"),
									track: "video".into(),
									filter: Filter::Unfiltered,
								}
							} else {
								FetchType::Standalone {
									namespace: crate::Path::from_static("room"),
									track: "video".into(),
									start: Location { group: 0, object: 0 },
									end: Location { group: 0, object: 0 },
								}
							},
							properties_wanted: true,
							range_filters: true,
							fill_timeout: false,
						},
					)
					.await
					.unwrap();
			} else {
				let mut msg = subscribe(Filter::NextObject, None);
				msg.range_filters = true;
				h.publisher.clone().run_subscribe_stream(stream, msg).await.unwrap();
			}
			assert_eq!(
				refusal_code(&h.log.writes.lock().unwrap()[mark..], version),
				Some(0x36),
				"{version}: fetch={fetch}"
			);
			assert!(h.log.closes().is_empty());
		}
	}
}

#[kio::test]
async fn rendezvous_wait_is_capped_at_zero_but_answers_timeout() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// A wait applies only to a missing publisher; a missing track on a live one does not exist.
		for (namespace, track, publisher) in [("missing", "video", false), ("room", "audio", true)] {
			for wait in [None, Some(0), Some(7)] {
				let mut body = Vec::new();
				let mut w = Encoder::new(&mut body, version.into());
				RequestId(REQUEST_ID).encode(&mut w, version).unwrap();
				super::super::namespace::encode_namespace(&mut w, &crate::Path::new(namespace).unwrap()).unwrap();
				w.string(track).unwrap();
				w.varint(u64::from(wait.is_some())).unwrap();
				if let Some(wait) = wait {
					w.varint(0x04).unwrap();
					w.varint(wait).unwrap();
				}
				assert_eq!(
					refusal(version, ietf::Subscribe::ID, body).await,
					if !publisher && wait.is_some_and(|millis| millis > 0) {
						0x02
					} else {
						0x10
					},
					"{version}: {namespace}/{track} {wait:?}"
				);
			}
		}
	}
}

#[kio::test]
async fn reserved_namespace_requests_never_reach_the_application() {
	let version = Version::Draft22;
	for path in [".", "./child", ".session", ".session/extension"] {
		let h = serve(version);
		let claim = h._origin.forward("", crate::origin::RouteInfo::new()).unwrap();
		settle().await;
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		let body = track_status(path, true, version);
		let mut serving = std::pin::pin!(kio::wait(
			h.publisher
				.clone()
				.handle_stream(ietf::TrackStatus::ID, ietf::Body(body.into()), stream)
				.unwrap()
		));
		let done = futures::poll!(serving.as_mut());
		assert!(
			futures::FutureExt::now_or_never(claim.requested()).is_none(),
			"{version}: {path} reached the application"
		);
		assert!(done.is_ready(), "{version}: {path} was left waiting");
		assert_eq!(refusal_code(&h.log.writes.lock().unwrap()[mark..], version), Some(0x10));
		assert!(h.log.closes().is_empty());
	}
}

/// A namespace that overflows `Path::MAX_BYTES` under a deep root is refused per
/// request, and the session stays open.
#[kio::test]
async fn a_namespace_too_long_under_the_root_is_refused_per_request() {
	for version in ALL_VERSIONS {
		let h = serve(version);
		let root = "r".repeat(crate::Path::MAX_BYTES - 2);
		let scoped = h
			._origin
			.consume()
			.scope(root.as_str(), &crate::Prefixes::all())
			.unwrap();
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(h.session.clone()),
			scoped,
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		);
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		publisher
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
			.await
			.unwrap();

		let wire = h.log.writes.lock().unwrap()[mark..].to_vec();
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID, "{version}");
		let code = ietf::RequestError::decode(&mut buf, version).unwrap().error_code;
		let expected = request::to_code(
			&Error::from(crate::path::Error::TooLong),
			request::Kind::Subscribe,
			version,
		);
		assert_eq!(code, expected, "{version}");
		assert!(h.log.closes().is_empty(), "{version}");
	}
}

/// Legal requests we don't serve are refused NOT_SUPPORTED one at a time, and the
/// session stays open for the next one.
#[kio::test]
async fn legal_requests_we_do_not_serve_are_refused_per_request() {
	const NOT_SUPPORTED: u64 = 0x3;

	// Draft-22 bytes from the figures: Request ID 0x2B, Track Namespace ("room"),
	// Track Name ("video"), then the parameters.
	let head: &[u8] = &[
		0x2B, 0x01, 0x04, b'r', b'o', b'o', b'm', 0x05, b'v', b'i', b'd', b'e', b'o',
	];

	#[rustfmt::skip]
		let cases: [(&str, u64, &[u8]); 2] = [
			("SUBSCRIBE with a Range Filter", ietf::Subscribe::ID, &[
				0x02, // Number of Parameters
				0x03, 0x03, 0x03, 0x00, 0xAA, // AUTHORIZATION TOKEN
				0x23, 0x02, 0x00, 0x05, // OBJECTID_FILTER (0x26): SetID 0, from 5
			]),
			("FETCH", ietf::Fetch::ID, &[
				0x03, // Number of Parameters
				0x0A, 0x00, // FILL_TIMEOUT = 0
				0x17, 0x01, 0x00, // LOCATION_FILTER (0x21): whole track
				0x14, 0x01, // INCLUDE_PROPERTIES (0x35) = 1
			]),
		];

	let version = Version::Draft22;
	for (label, id, params) in cases {
		assert_eq!(
			refusal(version, id, [head, params].concat()).await,
			if id == ietf::Subscribe::ID { 0x36 } else { NOT_SUPPORTED },
			"{version}: {label}"
		);
	}
}

/// A SUBSCRIBE_NAMESPACE always asks for namespaces, and gets NAMESPACE for each.
#[kio::test]
async fn subscribe_namespace_gets_namespaces() {
	let version = Version::Draft18;
	let h = serve(version);
	settle().await;

	let mut body = Vec::new();
	let mut w = Encoder::new(&mut body, version.into());
	ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(REQUEST_ID),
		namespace: crate::Path::from_static(""),
		hidden: false,
	}
	.encode_msg(&mut w, version)
	.unwrap();

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mark = h.log.writes.lock().unwrap().len();
	let task = kio::wait(
		h.publisher
			.clone()
			.handle_stream(
				ietf::SubscribeNamespace::ID,
				ietf::Body(bytes::Bytes::from(body)),
				stream,
			)
			.unwrap_or_else(|e| panic!("{version}: the request closed the session: {e}")),
	);
	let mut task = std::pin::pin!(task);
	let mut done = false;
	for _ in 0..100 {
		done = futures::poll!(task.as_mut()).is_ready();
		if done || occurrences(&h.log, b"room") > 0 {
			break;
		}
		settle().await;
	}

	let wire = h.log.writes.lock().unwrap()[mark..].to_vec();
	let mut buf = Decoder::new(&wire, version.into());
	assert!(!done, "the subscription ended");
	assert_eq!(buf.varint().unwrap(), ietf::RequestOk::ID);
	ietf::RequestOk::decode(&mut buf, version).unwrap();
	assert_eq!(buf.varint().unwrap(), ietf::Namespace::ID);
	assert_eq!(
		ietf::Namespace::decode(&mut buf, version).unwrap().suffix.as_str(),
		"room"
	);
	assert!(buf.is_empty(), "trailing bytes");
}

/// A Next Object or unfiltered join gives its current-group fill the head exactly
/// once, while the subscription starts after that snapshot.
#[kio::test]
async fn canonical_join_serves_the_head_on_a_fetch_stream() {
	for filter in [Filter::NextObject, Filter::Unfiltered] {
		let mut h = serve(Version::Draft22);
		let mut earlier = h.track.create_empty(group::Info { start: 0 }).unwrap();
		earlier
			.write_frame(Frame::new(earlier.key_time(), b"earlier".as_slice()))
			.unwrap();
		earlier.finish().unwrap();

		let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
		for payload in [b"head-0", b"head-1", b"head-2"] {
			group
				.write_frame(Frame::new(group.key_time(), payload.as_slice()))
				.unwrap();
		}
		group.finish().unwrap();

		run_live(
			&mut h,
			subscribe(
				filter,
				Some(ietf::Fill {
					group_order: None,
					filter: Some(Filter::Relative(1)),
					range_filters: false,
				}),
			),
		)
		.await;

		assert_eq!(occurrences(&h.log, FETCH_STREAM), 1, "expected one fill fetch stream");
		assert_eq!(occurrences(&h.log, b"earlier"), 0, "the join excludes earlier groups");
		for payload in [b"head-0", b"head-1", b"head-2"] {
			assert_eq!(
				occurrences(&h.log, payload),
				1,
				"each object exactly once, via the fill"
			);
		}
		assert!(h.log.resets().is_empty(), "a served fill must not reset");
	}
}

/// Narrowing an open subscription retires a group the new range excludes, whole or in
/// part, before it forwards an object outside that range.
#[kio::test]
async fn narrowing_retires_an_open_live_group() {
	let narrowed = [
		// The whole group falls below the new start.
		(Location { group: 4, object: 0 }, None, true),
		// The new end stops inside the open group.
		(
			Location { group: 0, object: 0 },
			Some(EndLocation {
				group: 1,
				object: Some(0),
			}),
			false,
		),
		// The new start moves past the open group's next object.
		(Location { group: 1, object: 2 }, None, true),
	];
	for (start, end, wanted) in narrowed {
		let version = Version::Draft22;
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"before-update".as_slice()))
			.unwrap();
		kio::clock::sim::yield_now().await;
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(
			h.publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(Filter::Unfiltered, None))
		);
		serve_until(serving.as_mut(), "the current group is open", || {
			occurrences(&h.log, b"before-update") == 1
		})
		.await;
		let update = ietf::SubscribeUpdate {
			request_id: RequestId(2),
			subscriber_priority: None,
			forward: None,
			filter: Some(Filter::Absolute { start, end }),
			authorization_token: None,
			new_group: None,
			fill: None,
		};
		let mut bytes = Vec::new();
		let mut encoder = Encoder::new(&mut bytes, version.into());
		encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
		update.encode(&mut encoder, version).unwrap();
		request.push(&bytes);
		serve_until(serving.as_mut(), "the narrowing is accepted", || {
			Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
		})
		.await;
		group
			.write_frame(Frame::new(group.key_time(), b"after-update".as_slice()))
			.unwrap();
		group.finish().unwrap();
		let mut later = h.track.create_empty(group::Info { start: 4 }).unwrap();
		later
			.write_frame(Frame::new(later.key_time(), b"wanted".as_slice()))
			.unwrap();
		later.finish().unwrap();
		h.track.finish_shared().unwrap();
		serving.await.unwrap();
		assert_eq!(
			occurrences(&h.log, b"after-update"),
			0,
			"an object outside {start:?}..{end:?} is not forwarded"
		);
		assert_eq!(
			occurrences(&h.log, b"wanted"),
			usize::from(wanted),
			"the subscription remains live"
		);
	}
}

/// Widening with a fill hands each remaining object of the current group to exactly one
/// stream: the live stream for what it still covers, and a fill tail for the rest,
/// including all of it once a narrowing retired the live stream.
#[kio::test]
async fn widening_with_a_fill_streams_the_current_group_once() {
	let open = Filter::Unfiltered;
	// The live stream stops after object 1, which the widening lifts.
	let capped = Filter::Absolute {
		start: Location { group: 1, object: 0 },
		end: Some(EndLocation {
			group: 1,
			object: Some(1),
		}),
	};
	let cases = [
		(open, None),
		(capped, None),
		// Retires the whole group.
		(open, Some(Location { group: 4, object: 0 })),
		// Retires it within the group, at the fill's edge.
		(open, Some(Location { group: 1, object: 1 })),
	];
	for (filter, narrowing) in cases {
		let version = Version::Draft22;
		let h = serve(version);
		let mut history = h.track.create_empty(group::Info { start: 0 }).unwrap();
		history
			.write_frame(Frame::new(history.key_time(), b"history".as_slice()))
			.unwrap();
		history.finish().unwrap();
		let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"before-update".as_slice()))
			.unwrap();
		kio::clock::sim::yield_now().await;
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(
			h.publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(filter, None))
		);
		serve_until(serving.as_mut(), "the current group is open", || {
			occurrences(&h.log, b"before-update") == 1
		})
		.await;
		let mut updates = vec![(Location { group: 1, object: 0 }, true)];
		if let Some(start) = narrowing {
			updates.insert(0, (start, false));
		}
		for (answered, (start, fill)) in updates.into_iter().enumerate() {
			let update = ietf::SubscribeUpdate {
				request_id: RequestId(2 + 2 * answered as u64),
				subscriber_priority: None,
				forward: None,
				filter: Some(Filter::Absolute { start, end: None }),
				authorization_token: None,
				new_group: None,
				fill: fill.then_some(ietf::Fill {
					group_order: None,
					filter: None,
					range_filters: false,
				}),
			};
			let mut bytes = Vec::new();
			let mut encoder = Encoder::new(&mut bytes, version.into());
			encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
			update.encode(&mut encoder, version).unwrap();
			request.push(&bytes);
			serve_until(serving.as_mut(), "the update is accepted", || {
				let wire = Wire::read(&h.log, version);
				wire.messages
					.iter()
					.filter(|(id, _)| *id == ietf::RequestOk::ID)
					.count() > answered
			})
			.await;
		}
		for payload in [b"after-1", b"after-2"] {
			group
				.write_frame(Frame::new(group.key_time(), payload.as_slice()))
				.unwrap();
		}
		group.finish().unwrap();
		h.track.finish_shared().unwrap();
		serving.await.unwrap();
		assert_eq!(
			occurrences(&h.log, b"history"),
			0,
			"the fill only carries the current head"
		);
		for payload in [b"after-1", b"after-2"] {
			assert_eq!(
				occurrences(&h.log, payload),
				1,
				"one stream carries each later object ({filter:?}, narrowed to {narrowing:?})"
			);
		}
	}
}

/// A narrowing after a widening's fill repeats nothing the fill or its tail already carried,
/// and still delivers what it selects of a group left open. Widening again serves afresh.
#[kio::test]
async fn narrowing_after_a_fill_repeats_nothing() {
	const fn at(group: u64, object: u64) -> Location {
		Location { group, object }
	}
	let through = |object| Some(EndLocation { group: 9, object });
	struct Case {
		label: &'static str,
		/// Each update's start, end, and whether it asks for a fill.
		updates: Vec<(Location, Option<EndLocation>, bool)>,
		/// How many updates group 9 stays open through before taking two later objects and
		/// finishing, or `None` to finish with its first object.
		open: Option<usize>,
		/// How often groups 6 through 9's first objects, then the later two, went out.
		sent: [usize; 6],
	}
	let widen = (at(6, 0), through(None), true);
	let cases = [
		Case {
			label: "finished",
			updates: vec![widen, (at(7, 0), through(None), false)],
			open: None,
			sent: [1, 1, 1, 1, 0, 0],
		},
		Case {
			label: "still open",
			updates: vec![widen, (at(7, 0), through(None), false)],
			open: Some(2),
			sent: [1, 1, 1, 1, 1, 1],
		},
		Case {
			label: "narrowed twice",
			updates: vec![
				widen,
				(at(7, 0), through(None), false),
				(at(8, 0), through(None), false),
			],
			open: Some(3),
			sent: [1, 1, 1, 1, 1, 1],
		},
		Case {
			label: "start past the tail's first object",
			updates: vec![widen, (at(9, 2), through(None), false)],
			open: Some(2),
			sent: [1, 1, 1, 1, 0, 1],
		},
		Case {
			label: "end inside the tail",
			updates: vec![widen, (at(7, 0), through(Some(1)), false)],
			open: Some(2),
			sent: [1, 1, 1, 1, 1, 0],
		},
		Case {
			label: "end inside a tail already finished",
			updates: vec![widen, (at(7, 0), through(Some(1)), false)],
			open: Some(1),
			sent: [1, 1, 1, 1, 1, 1],
		},
		Case {
			label: "widened again with a fill",
			updates: vec![widen, (at(8, 0), through(None), false), widen],
			open: Some(3),
			sent: [2, 2, 2, 2, 1, 1],
		},
		Case {
			label: "widened again without a fill",
			updates: vec![
				(at(8, 0), through(None), true),
				(at(9, 0), through(None), false),
				(at(6, 0), through(None), false),
			],
			open: None,
			// The fill carried 8 and 9 before the widening asked for them again.
			sent: [1, 1, 2, 2, 0, 0],
		},
	];
	let write_later = |group: Option<group::Producer>| {
		let Some(mut group) = group else { return };
		for payload in [b"later-1", b"later-2"] {
			group
				.write_frame(Frame::new(group.key_time(), payload.as_slice()))
				.unwrap();
		}
		group.finish().unwrap();
	};
	for Case {
		label,
		updates,
		open,
		sent,
	} in cases
	{
		let version = Version::Draft22;
		let h = serve(version);
		let mut last = None;
		for (key, payload) in [(6, b"group-6"), (7, b"group-7"), (8, b"group-8"), (9, b"group-9")] {
			let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), payload.as_slice()))
				.unwrap();
			if key < 9 || open.is_none() {
				group.finish().unwrap();
			} else {
				last = Some(group);
			}
		}
		kio::clock::sim::yield_now().await;
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		// Starts past the cache, so only the updates select what it holds.
		let ahead = Filter::Absolute {
			start: at(20, 0),
			end: None,
		};
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, subscribe(ahead, None)));
		serve_until(serving.as_mut(), "the subscription is accepted", || {
			!h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::SubscribeOk::ID).is_some()
		})
		.await;
		macro_rules! settle_serving {
			() => {
				for _ in 0..50 {
					assert!(
						futures::poll!(serving.as_mut()).is_pending(),
						"{label}: ended early"
					);
					kio::clock::sim::yield_now().await;
				}
			};
		}
		for (answered, (start, end, fill)) in updates.into_iter().enumerate() {
			if open == Some(answered) {
				write_later(last.take());
				settle_serving!();
			}
			let update = ietf::SubscribeUpdate {
				request_id: RequestId(2 + 2 * answered as u64),
				subscriber_priority: None,
				forward: None,
				filter: Some(Filter::Absolute { start, end }),
				authorization_token: None,
				new_group: None,
				fill: fill.then_some(ietf::Fill {
					group_order: None,
					filter: None,
					range_filters: false,
				}),
			};
			let mut bytes = Vec::new();
			let mut encoder = Encoder::new(&mut bytes, version.into());
			encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
			update.encode(&mut encoder, version).unwrap();
			request.push(&bytes);
			serve_until(serving.as_mut(), "the update is accepted", || {
				let wire = Wire::read(&h.log, version);
				wire.messages
					.iter()
					.filter(|(id, _)| *id == ietf::RequestOk::ID)
					.count() > answered
			})
			.await;
			// Let the fill and its tail go out before the next update.
			settle_serving!();
		}
		write_later(last);
		h.track.finish_shared().unwrap();
		serving.await.unwrap();
		let payloads: [&[u8]; 6] = [b"group-6", b"group-7", b"group-8", b"group-9", b"later-1", b"later-2"];
		assert_eq!(
			payloads.map(|payload| occurrences(&h.log, payload)),
			sent,
			"{label}: times each object went out"
		);
	}
}

/// An update crossing its track's end, while the END_OF_TRACK marker waits for stream
/// credit, ends at most its subscription: the session stays open, and the marker and
/// PUBLISH_DONE still go out, leaving the update unanswered.
#[kio::test]
async fn an_update_crossing_the_end_of_track_keeps_the_session() {
	for version in ALL_VERSIONS {
		let credit = kio::Producer::new(false);
		let session = ScriptedSession::per_stream(vec![Vec::new()]).with_open_uni_gate(credit.consume());
		let h = serve_session(version, crate::track::Info::timed(), session);
		// An empty finished track: nothing to serve but the marker.
		h.track.finish_shared().unwrap();
		kio::clock::sim::yield_now().await;
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(
			h.publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(Filter::Unfiltered, None))
		);
		serve_until(serving.as_mut(), "the subscription is accepted", || {
			!h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::SubscribeOk::ID).is_some()
		})
		.await;

		let update = ietf::SubscribeUpdate {
			request_id: RequestId(2),
			subscriber_priority: None,
			forward: None,
			filter: Some(Filter::Absolute {
				start: Location { group: 0, object: 0 },
				end: None,
			}),
			authorization_token: None,
			new_group: None,
			fill: None,
		};
		let mut bytes = Vec::new();
		let mut encoder = Encoder::new(&mut bytes, version.into());
		encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
		update.encode(&mut encoder, version).unwrap();
		request.push(&bytes);
		for _ in 0..50 {
			assert!(
				futures::poll!(serving.as_mut()).is_pending(),
				"{version}: the marker waits for credit"
			);
			kio::clock::sim::yield_now().await;
		}
		assert_eq!(h.log.closes(), Vec::new(), "{version}: the update closed the session");

		*credit.write().ok().expect("credit is live") = true;
		served(&h, serving.as_mut()).await;
		let wire = Wire::read(&h.log, version);
		assert!(wire.publish_done.is_some(), "{version}: no PUBLISH_DONE");
		assert!(
			wire.sent(ietf::RequestOk::ID).is_none(),
			"{version}: the update was answered"
		);
		assert_eq!(h.log.closes(), Vec::new(), "{version}: the session closed");
	}
}

/// An update that reopens a drained subscription with a fill tail serves that tail.
///
/// The track finishes with its last group still open, outside the live range, so the
/// subscription drains while its fill waits for stream credit. The update behind that
/// fill moves the range back onto the open group: its fill covers the group's head and
/// its tail the frames still to come.
#[kio::test]
async fn an_update_reopening_a_drained_subscription_serves_its_tail() {
	let version = Version::Draft22;
	let credit = kio::Producer::new(false);
	let session = ScriptedSession::per_stream(vec![Vec::new()]).with_open_uni_gate(credit.consume());
	let h = serve_session(version, crate::track::Info::timed(), session);
	let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();
	kio::clock::sim::yield_now().await;
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let at_head = Filter::Absolute {
		start: Location { group: 1, object: 0 },
		end: None,
	};
	let msg = subscribe(
		Filter::Absolute {
			start: Location { group: 5, object: 0 },
			end: None,
		},
		Some(ietf::Fill {
			group_order: None,
			filter: Some(at_head),
			range_filters: false,
		}),
	);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
	serve_until(serving.as_mut(), "the subscription is accepted", || {
		!h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::SubscribeOk::ID).is_some()
	})
	.await;
	// Group 1 stays open: the end falls after it.
	h.track.finish_shared().unwrap();
	let update = ietf::SubscribeUpdate {
		request_id: RequestId(2),
		subscriber_priority: None,
		forward: None,
		filter: Some(at_head),
		authorization_token: None,
		new_group: None,
		fill: Some(ietf::Fill {
			group_order: None,
			filter: None,
			range_filters: false,
		}),
	};
	let mut bytes = Vec::new();
	let mut encoder = Encoder::new(&mut bytes, version.into());
	encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
	update.encode(&mut encoder, version).unwrap();
	request.push(&bytes);
	for _ in 0..200 {
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the fill holds the request"
		);
	}

	*credit.write().ok().expect("credit is live") = true;
	serve_until(serving.as_mut(), "the update is accepted, its tail still owed", || {
		Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
	})
	.await;
	group
		.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
		.unwrap();
	group.finish().unwrap();
	serving.await.unwrap();
	assert_eq!(occurrences(&h.log, b"tail"), 1, "the update's tail is served");
}

/// A fill-only update keeps a live join's floor, so a fill short of the live edge serves
/// the groups below that floor alone, never also through the live cursor.
#[kio::test]
async fn a_fill_only_update_keeps_the_live_join_floor() {
	let version = Version::Draft22;
	let h = serve(version);
	let mut history = h.track.create_empty(group::Info { start: 0 }).unwrap();
	history
		.write_frame(Frame::new(history.key_time(), b"history".as_slice()))
		.unwrap();
	history.finish().unwrap();
	let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_slice()))
		.unwrap();
	kio::clock::sim::yield_now().await;
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::Unfiltered, None))
	);
	serve_until(serving.as_mut(), "the current group is open", || {
		occurrences(&h.log, b"live") == 1
	})
	.await;
	let update = ietf::SubscribeUpdate {
		request_id: RequestId(2),
		subscriber_priority: None,
		forward: None,
		filter: None,
		authorization_token: None,
		new_group: None,
		fill: Some(ietf::Fill {
			group_order: None,
			filter: Some(Filter::Absolute {
				start: Location { group: 0, object: 0 },
				end: Some(EndLocation { group: 0, object: None }),
			}),
			range_filters: false,
		}),
	};
	let mut bytes = Vec::new();
	let mut encoder = Encoder::new(&mut bytes, version.into());
	encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
	update.encode(&mut encoder, version).unwrap();
	request.push(&bytes);
	serve_until(serving.as_mut(), "the update is accepted", || {
		Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
	})
	.await;
	group.finish().unwrap();
	h.track.finish_shared().unwrap();
	serving.await.unwrap();
	assert_eq!(
		occurrences(&h.log, b"history"),
		1,
		"the historical fill serves the group the live cursor does not"
	);
	assert_eq!(occurrences(&h.log, b"live"), 1, "the live group is not repeated");
}

/// An independent historical fill never expands the subscription's live bounds.
#[kio::test]
async fn a_historical_update_fill_keeps_the_live_bounds() {
	for end in [None, Some(EndLocation { group: 0, object: None })] {
		let version = Version::Draft22;
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 1 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"history".as_slice()))
			.unwrap();
		kio::clock::sim::yield_now().await;
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(
			stream,
			subscribe(
				Filter::Absolute {
					start: Location { group: 20, object: 0 },
					end: None
				},
				None
			)
		));
		serve_until(serving.as_mut(), "the initial subscription is accepted", || {
			!h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::SubscribeOk::ID).is_some()
		})
		.await;
		let update = ietf::SubscribeUpdate {
			request_id: RequestId(2),
			subscriber_priority: None,
			forward: None,
			filter: Some(Filter::Absolute {
				start: Location {
					group: if end.is_some() { 0 } else { 4 },
					object: 0,
				},
				end,
			}),
			authorization_token: None,
			new_group: None,
			fill: Some(ietf::Fill {
				group_order: None,
				filter: Some(Filter::Unfiltered),
				range_filters: false,
			}),
		};
		let mut bytes = Vec::new();
		let mut encoder = Encoder::new(&mut bytes, version.into());
		encoder.varint(ietf::SubscribeUpdate::ID).unwrap();
		update.encode(&mut encoder, version).unwrap();
		request.push(&bytes);
		serve_until(serving.as_mut(), "the historical fill is accepted", || {
			Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some()
		})
		.await;
		group
			.write_frame(Frame::new(group.key_time(), b"later-current".as_slice()))
			.unwrap();
		group.finish().unwrap();
		for (key, payload) in [(2, b"excluded".as_slice()), (4, b"wanted".as_slice())] {
			let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
			group.finish().unwrap();
		}
		h.track.finish_shared().unwrap();
		serving.await.unwrap();
		assert_eq!(
			occurrences(&h.log, b"history"),
			1,
			"the fill serves the group it holds past the one it never did"
		);
		assert_eq!(occurrences(&h.log, b"excluded"), 0, "the live floor stays at group 4");
		assert_eq!(
			occurrences(&h.log, b"later-current"),
			0,
			"the fill owns only its snapshot"
		);
		assert_eq!(occurrences(&h.log, b"wanted"), usize::from(end.is_none()));
	}
}

/// moq-lite's own join over draft-22: Relative(1) names the start of the current
/// group, so the cache replays the whole group on the subscription stream.
#[kio::test]
async fn relative_one_replays_the_current_group() {
	let mut h = serve(Version::Draft22);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	for payload in [b"head-0", b"head-1", b"head-2"] {
		group
			.write_frame(Frame::new(group.key_time(), payload.as_slice()))
			.unwrap();
	}
	group.finish().unwrap();

	run_live(&mut h, subscribe(Filter::Relative(1), None)).await;

	assert_eq!(occurrences(&h.log, FETCH_STREAM), 0, "no fill was requested");
	for payload in [b"head-0", b"head-1", b"head-2"] {
		assert_eq!(occurrences(&h.log, payload), 1, "the whole group replays in range");
	}
}

/// A Next Object subscription never receives the already-published head of the
/// current group: everything below the snapshot is outside the requested range.
#[kio::test]
async fn next_object_does_not_replay_the_head() {
	let mut h = serve(Version::Draft22);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	for payload in [b"head-0", b"head-1", b"head-2"] {
		group
			.write_frame(Frame::new(group.key_time(), payload.as_slice()))
			.unwrap();
	}
	group.finish().unwrap();

	run_live(&mut h, subscribe(Filter::NextObject, None)).await;

	for payload in [b"head-0", b"head-1", b"head-2"] {
		assert_eq!(
			occurrences(&h.log, payload),
			0,
			"the head is outside the requested range"
		);
	}
}

/// A filterless SUBSCRIBE without a fill joins the latest group, as a relay cache always
/// served one; only an absolute start from group 0 replays the groups before it.
#[kio::test]
async fn only_an_absolute_start_replays_history() {
	// Bounded, since draft 20 spells an open {0, 0} as no filter at all.
	let zero = Filter::Absolute {
		start: Location::default(),
		end: Some(EndLocation { group: 1, object: None }),
	};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (filter, history) in [(Filter::Unfiltered, 0), (zero, 1)] {
			let mut h = serve(version);
			for (key, payload) in [(0, b"history"), (1, b"latest!")] {
				let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(group.key_time(), payload.as_slice()))
					.unwrap();
				group.finish().unwrap();
			}

			run_live(&mut h, subscribe(filter, None)).await;

			assert_eq!(occurrences(&h.log, b"latest!"), 1, "{version} {filter:?}");
			assert_eq!(occurrences(&h.log, b"history"), history, "{version} {filter:?}");
			assert_eq!(occurrences(&h.log, FETCH_STREAM), 0, "{version} {filter:?}");
		}
	}
}

/// The same through a relay: once an earlier reader warmed the relay's copy from group 0,
/// a filterless SUBSCRIBE still joins the latest group, and only an absolute start from
/// group 0 replays the cached history.
#[cfg(feature = "async")]
#[kio::test]
async fn a_relay_copy_replays_history_only_to_an_absolute_start() {
	const TIMEOUT: Duration = Duration::from_secs(5);
	// Bounded, since draft 20 spells an open {0, 0} as no filter at all.
	let zero = Filter::Absolute {
		start: Location::default(),
		end: Some(EndLocation { group: 1, object: None }),
	};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (filter, history) in [(Filter::Unfiltered, 0), (zero, 1)] {
			let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
			let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
			let track = broadcast
				.broadcast()
				.create_track("video", crate::track::Info::timed().with_max_age(None))
				.unwrap();
			for (key, payload) in [(0, b"history"), (1, b"latest!")] {
				let mut group = track.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(group.key_time(), payload.as_slice()))
					.unwrap();
				group.finish().unwrap();
			}
			let (relay, _sessions) = crate::lite::ietf::test_hop(&upstream, "room", false, [false, false]).await;

			// An earlier reader of the relay asked from group 0, so its copy holds both.
			let warm = kio::clock::timeout(TIMEOUT, relay.consume().request("room", None))
				.await
				.expect("no broadcast")
				.unwrap();
			let mut reader = kio::clock::timeout(
				TIMEOUT,
				warm.track("video").unwrap().subscribe(
					crate::track::Subscription::default()
						.with_range(0..)
						.ordered(crate::track::Order::Ascending)
						.with_max(None),
				),
			)
			.await
			.expect("no subscription")
			.unwrap();
			// Read in arrival order, which the hop's streams do not fix.
			let mut warmed = Vec::new();
			for _ in 0..2 {
				let group = kio::clock::timeout(TIMEOUT, reader.recv_group())
					.await
					.expect("no group")
					.unwrap()
					.expect("track finished");
				warmed.push(group.start);
			}
			warmed.sort_unstable();
			assert_eq!(warmed, [0, 1], "{version} {filter:?}");

			let session = ScriptedSession::per_stream(vec![Vec::new()]);
			let peer_setup = peer::PeerSetup::default();
			peer_setup.set(peer::Peer::default());
			let mut h = Serve {
				publisher: Publisher::new(
					crate::clock::sim(),
					crate::driver::Transport::new(session.clone()),
					relay.consume(),
					Control::new(false),
					crate::NodeId::TEST_PEER,
					peer_setup,
					version,
				),
				log: session.log.clone(),
				session,
				track,
				_origin: relay,
				_broadcast: broadcast,
			};
			run_live(&mut h, subscribe(filter, None)).await;

			assert_eq!(occurrences(&h.log, b"latest!"), 1, "{version} {filter:?}");
			assert_eq!(occurrences(&h.log, b"history"), history, "{version} {filter:?}");
			drop(reader);
		}
	}
}

/// A wider fill resets its promised stream and leaves the live subscription open.
#[kio::test]
async fn a_multi_group_fill_is_refused_without_ending_the_subscription() {
	let mut h = serve(Version::Draft22);

	for key in 0..2 {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	run_live(
		&mut h,
		subscribe(
			Filter::NextObject,
			Some(ietf::Fill {
				group_order: None,
				filter: Some(Filter::Relative(2)),
				range_filters: false,
			}),
		),
	)
	.await;

	assert_eq!(occurrences(&h.log, FETCH_STREAM), 1, "the promised stream still opens");
	assert_eq!(h.log.resets().len(), 1, "only the fill stream resets");
	assert_eq!(occurrences(&h.log, b"frame"), 0, "no history is served");
	assert!(h.log.closes().is_empty(), "the session stays open");
}

/// Subscriber priority 128 on the wire, which every request in these tests carries.
const PRIORITY: i8 = super::super::priority::from_wire(128);

/// The streams a FETCH or fill competes with: one at a higher priority and one at a lower
/// one, plus two at its own priority on either side of `request_id`.
fn rival_streams(queue: &PriorityQueue, request_id: RequestId) -> [PriorityHandle; 4] {
	[
		queue.insert(Priority::new(72, 1, 0)),
		queue.insert(Priority::new(PRIORITY, request_id.0 - 1, 0)),
		queue.insert(Priority::new(PRIORITY, request_id.0 + 1, 0)),
		queue.insert(Priority::new(-78, 2, 0)),
	]
}

/// A fill ranks as the group it fills, in its subscription's GROUP_ORDER, and follows
/// that rank while it is open: the queue moving it, and its subscriber priority.
#[kio::test]
async fn a_fill_ranks_as_the_group_it_fills() {
	let h = serve(Version::Draft22);
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"fill".as_slice()))
		.unwrap();

	let queue = h.publisher.priority.clone();
	let priority = kio::Producer::new(PRIORITY);
	let ranking = Ranking {
		queue: queue.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: priority.consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let [higher, _older, _later, _lower] = rival_streams(&queue, ranking.request_id);
	// Newest first: the subscription's group 5 goes ahead of the fill, and group 3 after.
	let _groups = [5, 3].map(|group| ranking.rank(Location { group, object: 0 }));

	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 4, object: 0 },
		last: 4,
		until: None,
	};
	let mut fill = std::pin::pin!(
		h.publisher
			.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
	);
	assert!(futures::poll!(fill.as_mut()).is_pending(), "the group is still open");
	assert_eq!(
		h.log.priorities(),
		[252],
		"behind the higher priority, the older subscription, and group 5"
	);

	drop(higher);
	assert!(futures::poll!(fill.as_mut()).is_pending());
	assert_eq!(h.log.priorities(), [252, 253], "the queue moved it up");

	{
		let Ok(mut current) = priority.write() else {
			unreachable!("this test holds the producer")
		};
		*current = i8::MAX;
	}
	assert!(futures::poll!(fill.as_mut()).is_pending());
	assert_eq!(
		h.log.priorities(),
		[252, 253, 255],
		"a REQUEST_UPDATE moved it to the top"
	);

	group.finish().unwrap();
	fill.await;
	assert_eq!(occurrences(&h.log, b"fill"), 1);
	assert!(h.log.resets().is_empty(), "a served fill must not reset");
}

/// A fill spanning past groups up to the live one writes them oldest first on its one
/// stream: each past group whole, the live one capped at Largest Object.
#[kio::test]
async fn a_multi_group_fill_writes_its_groups_in_order() {
	let h = serve(Version::Draft22);
	for key in 0..2 {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), format!("past-{key}").into_bytes()))
			.unwrap();
		group.finish().unwrap();
	}
	let mut live = h.track.create_empty(group::Info { start: 2 }).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"head".as_slice()))
		.unwrap();
	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 0, object: 0 },
		last: 2,
		until: Some(1),
	};
	h.publisher
		.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
		.await;
	let writes = h.log.writes.lock().unwrap().clone();
	let at = |needle: &[u8]| writes.windows(needle.len()).position(|window| window == needle);
	let (first, second, head) = (at(b"past-0"), at(b"past-1"), at(b"head"));
	assert!(
		first.is_some() && first < second && second < head,
		"{first:?} {second:?} {head:?}"
	);
	assert!(h.log.resets().is_empty(), "a served fill must not reset");
	drop(live);
}

/// A fill whose last key was never produced ends with the last group it reaches, as a
/// range FETCH does, rather than failing on that key.
#[kio::test]
async fn a_multi_group_fill_ends_with_the_last_group_it_reaches() {
	let h = serve(Version::Draft22);
	for key in 0..2 {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), format!("past-{key}").into_bytes()))
			.unwrap();
		group.finish().unwrap();
	}
	h.track.skip_groups(2..4);
	let mut live = h.track.create_empty(group::Info { start: 4 }).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"head".as_slice()))
		.unwrap();
	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 0, object: 0 },
		last: 3,
		until: None,
	};
	h.publisher
		.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
		.await;
	let writes = h.log.writes.lock().unwrap().clone();
	let at = |needle: &[u8]| writes.windows(needle.len()).position(|window| window == needle);
	let (first, second) = (at(b"past-0"), at(b"past-1"));
	assert!(first.is_some() && first < second, "{first:?} {second:?}");
	assert_eq!(at(b"head"), None, "the fill ends below the live group");
	assert!(h.log.resets().is_empty(), "a served fill must not reset");
	drop(live);
}

/// A fill of the current group outranks the live stream carrying the rest of that group,
/// which the subscriber cannot use without the fill's objects first.
#[kio::test]
async fn a_fill_outranks_the_rest_of_its_group() {
	let h = serve(Version::Draft22);
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();

	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	// The live stream, from object 1 on, queued first so the slab id alone would favor it.
	let Rank::Queue(mut live) = ranking.rank(Location { group: 4, object: 1 }) else {
		unreachable!("no send groups")
	};
	assert_eq!(live.handle.send_order(), 255);

	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 4, object: 0 },
		last: 4,
		until: Some(1),
	};
	h.publisher
		.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
		.await;
	assert_eq!(h.log.priorities(), [255], "the start of the group goes first");
	assert_eq!(occurrences(&h.log, b"head"), 1);
}

/// A standalone FETCH competes with group streams by its subscriber priority alone, its
/// request id breaking ties, whatever group and GROUP_ORDER it asks for.
#[kio::test]
async fn a_standalone_fetch_ranks_by_its_priority() {
	for version in [Version::Draft22, Version::Draft23] {
		for (group, group_order) in [(1, GroupOrder::Ascending), (3, GroupOrder::Descending)] {
			let mut h = serve(version);
			publish_groups(&mut h, 3);
			settle().await;
			let _rivals = rival_streams(&h.publisher.priority, FETCH_ID);

			let whole = Location { group, object: 0 };
			let wire = standalone_fetch(&h, whole, whole, group_order).await;
			assert_eq!(fetch_answer(wire, version).1.len(), 1, "{version}: one object");
			// The fetch stream opens last, after the request stream.
			assert_eq!(
				h.log.priorities().last(),
				Some(&253),
				"{version} {group_order:?}: between its rivals at the same priority"
			);
		}
	}
}

/// A joining FETCH ranks as the group it fetches in the subscription it joins, not as a
/// request of its own.
#[kio::test]
async fn a_joining_fetch_ranks_in_its_subscription() {
	const LATEST: u64 = 5;

	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, LATEST);
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serve.as_mut()).await;

	// Keyed by the FETCH's own id, it would land after both of the subscription's.
	let queue = h.publisher.priority.clone();
	let subscription = RequestId(REQUEST_ID);
	let _streams = [
		queue.insert(Priority::new(PRIORITY, subscription.0, LATEST + 1)),
		queue.insert(Priority::new(PRIORITY, subscription.0, LATEST - 1)),
	];
	let _rivals = rival_streams(&queue, subscription);

	let mark = h.log.writes.lock().unwrap().len();
	joining_fetch(&h, mark).await.unwrap();
	// The fetch stream opens last, after the request stream.
	assert_eq!(
		h.log.priorities().last(),
		Some(&252),
		"{version}: behind the higher priority, the older subscription, and the newer group"
	);
}

/// The request id of the joining FETCH, distinct from the subscription's.
const FETCH_ID: RequestId = RequestId(0x2C);

const INVALID_JOINING_REQUEST_ID: u64 = 0x32;

const INVALID_RANGE: u64 = 0x11;

/// The registry's "does not exist" value.
const DOES_NOT_EXIST: u64 = 0x10;

/// Yield so the broadcast registered by `serve` is visible to the lookup.
async fn settle() {
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
}

/// Fill the track with finished groups 0..=`latest`, so the live edge is a group past 0
/// and a `{0, 0}` End Location would be below the subscriber's own Start.
fn publish_groups(h: &mut Serve, latest: u64) {
	for key in 0..=latest {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
}

/// Run a relative joining FETCH with an offset of 0, returning what the peer reads off
/// the fetch's own request stream.
///
/// Every stream shares one write log, so the caller passes the length it had before the
/// fetch ran; the subscription is parked at the live edge and writes nothing meanwhile.
async fn joining_fetch(h: &Serve, mark: usize) -> Result<Vec<u8>, Error> {
	let version = h.publisher.version;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: RequestId(REQUEST_ID),
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		)
		.await?;

	Ok(h.log.writes.lock().unwrap()[mark..].to_vec())
}

/// Drive a subscription until its snapshot is available, failing if it ends first.
async fn registered(h: &Serve, serving: impl std::future::Future<Output = Result<(), Error>>) {
	registered_as(h, RequestId(REQUEST_ID), serving).await
}

/// [`registered`], for the subscription with request id `id`.
async fn registered_as(h: &Serve, id: RequestId, serving: impl std::future::Future<Output = Result<(), Error>>) {
	let joined = h.publisher.joins.wait(|joins| {
		if matches!(joins.get(&id), Some(Some(_))) {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	});
	match futures::future::select(std::pin::pin!(joined), std::pin::pin!(serving)).await {
		futures::future::Either::Left(_) => {}
		futures::future::Either::Right((result, _)) => panic!("subscription ended before registering: {result:?}"),
	}
}

/// A cold copy's frame zero retains the upstream Object ID, so a Next Object floor
/// compares wire IDs rather than discarding that many locally received frames.
#[kio::test]
async fn a_cold_reported_copy_serves_its_first_wire_object() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for streamed in [false, true] {
			let h = serve(version);
			h.track.report_object(3, 4);
			settle().await;
			let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
				.await
				.unwrap();
			let mut serving = std::pin::pin!(
				h.publisher
					.clone()
					.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
			);
			std::future::poll_fn(|cx| {
				assert!(std::future::Future::poll(serving.as_mut(), cx).is_pending());
				if !h.log.trail().is_empty() && Wire::read(&h.log, version).sent(ietf::SubscribeOk::ID).is_some() {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
			.await;
			let group = h.track.create_empty(group::Info { start: 3 }).unwrap();
			group
				.set_wire(group::Wire {
					sparse: true,
					first_object: false,
					first_id: 5,
					extensions: true,
					has_end: true,
					hole: None,
					last: None,
				})
				.unwrap();
			group.mark_gap(5, None).unwrap();
			let payload = b"first locally received";
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: payload.len() as u64,
						timestamp: timestamp(),
					},
					fields: Some(std::sync::Arc::new(crate::model::object::Fields {
						id: 5,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(payload.as_slice()).unwrap();
			if streamed {
				assert!(futures::poll!(serving.as_mut()).is_pending());
			}
			frame.finish().unwrap().finish().unwrap();
			h.track.finish_shared().unwrap();
			served(&h, serving.as_mut()).await;
			assert_eq!(occurrences(&h.log, payload), 1, "{version} streamed={streamed}");
			assert!(h.log.resets().is_empty(), "{version} streamed={streamed}");

			// The first object's delta is its absolute Object ID.
			let ids: Vec<u64> = data_streams(&h.log)
				.into_values()
				.filter_map(|sent| {
					let bytes: Vec<u8> = sent
						.into_iter()
						.filter_map(|sent| match sent {
							Sent::Write(bytes) => Some(bytes),
							_ => None,
						})
						.flatten()
						.collect();
					let mut buf = bytes::Bytes::from(bytes);
					let header =
						crate::coding::decode_buf(&mut buf, version, |r, v| ietf::GroupHeader::decode(r, v)).ok()?;
					(header.group_id == 3).then(|| crate::coding::decode_varint(&mut &buf[..], version).unwrap())
				})
				.collect();
			assert_eq!(ids, [5], "{version} streamed={streamed}");
		}
	}
}

/// An upstream's Largest Object can be the last Object ID a group holds, which no
/// exclusive end within the group follows: the join asks for that whole group, which
/// this cache holds only the head of.
#[kio::test]
async fn a_joining_fetch_through_the_last_object_id_reads_its_whole_group() {
	const LATEST: u64 = 5;

	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, LATEST);
	h.track.report_object(LATEST, u64::MAX);
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serve.as_mut()).await;
	assert_eq!(joining_refusal(&h, version).await, DOES_NOT_EXIST, "{version}");
}

/// FETCH returns the saved multi-object prefix, including empty objects, and excludes
/// later objects that belong to the subscription. Decode the wire fields independently.
#[kio::test]
async fn a_joining_fetch_is_answered_with_fetch_ok() {
	const LATEST: u64 = 5;

	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, LATEST - 1);
	let mut group = h.track.create_empty(group::Info { start: LATEST }).unwrap();
	let payloads: &[&[u8]] = &[b"first-object", b"", b"third-object"];
	for (i, payload) in payloads.iter().enumerate() {
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(LATEST + i as u64).unwrap(),
				*payload,
			))
			.unwrap();
	}

	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);

	// Drive the subscription until its snapshot is registered.
	registered(&h, serve.as_mut()).await;
	assert_eq!(
		occurrences(&h.log, b"first-object"),
		0,
		"subscription replayed the prefix"
	);
	group
		.write_frame(Frame::new(
			crate::Timestamp::from_millis(LATEST + 3).unwrap(),
			b"new-object".as_slice(),
		))
		.unwrap();
	let mark = h.log.writes.lock().unwrap().len();

	let response = joining_fetch(&h, mark).await.unwrap();

	let mut buf = bytes::Bytes::from(response);
	let id = crate::coding::decode_varint(&mut buf, version).unwrap();
	assert_eq!(id, ietf::FetchOk::ID, "{version}: not a FETCH_OK");

	let ok = crate::coding::decode_buf(&mut buf, version, |r, v| ietf::FetchOk::decode(r, v)).unwrap();
	assert!(!ok.end_of_track, "{version}: the track has not ended");
	let properties = track_properties(&track::Info::timed(), true, version, true).unwrap();
	assert_eq!(ok.properties, properties, "{version}: wrong properties");
	assert_eq!(
		ok.end_location,
		Location {
			group: LATEST,
			object: payloads.len() as u64
		},
		"{version}: wrong saved end boundary"
	);

	assert_eq!(
		crate::coding::decode_varint(&mut buf, version).unwrap(),
		FetchHeader::TYPE
	);
	assert_eq!(
		crate::coding::decode_buf(&mut buf, version, |r, v| FetchHeader::decode(r, v))
			.unwrap()
			.request_id,
		FETCH_ID
	);
	for (index, payload) in payloads.iter().enumerate() {
		// GROUP_ID | OBJECT_ID | PRIORITY on the first, then nothing: no properties.
		let flags = if index == 0 { 0x1c } else { 0x00 };
		assert_eq!(
			crate::coding::decode_varint(&mut buf, version).unwrap(),
			flags,
			"{version}"
		);
		if index == 0 {
			assert_eq!(crate::coding::decode_varint(&mut buf, version).unwrap(), LATEST);
			assert_eq!(crate::coding::decode_varint(&mut buf, version).unwrap(), 0);
			// The track's Publisher Priority, as FETCH_OK states it: unset is wire 127.
			assert_eq!(bytes::Buf::try_get_u8(&mut buf).unwrap(), 127);
		}
		let size = crate::coding::decode_varint(&mut buf, version).unwrap() as usize;
		assert_eq!(size, payload.len());
		assert_eq!(buf.split_to(size).as_ref(), *payload);
	}
	assert!(buf.is_empty(), "FETCH delivered objects beyond the saved prefix");
	let mark = h.log.writes.lock().unwrap().len();
	assert!(futures::poll!(serve.as_mut()).is_pending());
	let mut tail = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());
	assert_eq!(
		crate::coding::decode_varint(&mut tail, version).unwrap(),
		payloads.len() as u64
	);
	assert_eq!(occurrences(&h.log, b"new-object"), 1);
	assert!(h.log.resets().is_empty(), "{version}: an answered fetch must not reset");
}

/// Dispatch order must not depend on which request task gets polled first.
#[kio::test]
async fn a_joining_fetch_waits_for_its_dispatched_subscription() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut data = Vec::new();
	subscribe(Filter::NextObject, None)
		.encode_msg(&mut Encoder::new(&mut data, version.into()), version)
		.unwrap();
	let mut serving = kio::wait(
		h.publisher
			.handle_stream(ietf::Subscribe::ID, ietf::Body(bytes::Bytes::from(data)), stream)
			.unwrap(),
	);
	let mut fetching = Box::pin(joining_fetch(&h, 0));
	assert!(
		futures::poll!(fetching.as_mut()).is_pending(),
		"FETCH must wait for the dispatched subscription"
	);
	match futures::future::select(&mut fetching, &mut serving).await {
		futures::future::Either::Left((response, _)) => {
			response.unwrap();
		}
		futures::future::Either::Right(_) => panic!("subscription ended before FETCH"),
	}
	assert_eq!(occurrences(&h.log, b"frame"), 1, "FETCH delivers the saved prefix");
	assert!(h.log.resets().is_empty());
}

#[kio::test]
async fn a_joining_fetch_waits_for_a_reordered_subscription() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	settle().await;
	let mut fetching = Box::pin(joining_fetch(&h, 0));
	assert!(
		futures::poll!(fetching.as_mut()).is_pending(),
		"allow SUBSCRIBE to arrive on its stream"
	);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut data = Vec::new();
	subscribe(Filter::NextObject, None)
		.encode_msg(&mut Encoder::new(&mut data, version.into()), version)
		.unwrap();
	let mut serving = kio::wait(
		h.publisher
			.handle_stream(ietf::Subscribe::ID, ietf::Body(bytes::Bytes::from(data)), stream)
			.unwrap(),
	);
	match futures::future::select(&mut fetching, &mut serving).await {
		futures::future::Either::Left((response, _)) => {
			response.unwrap();
		}
		futures::future::Either::Right(_) => panic!("subscription ended before FETCH"),
	}
	assert_eq!(occurrences(&h.log, b"frame"), 1);
	assert!(h.log.resets().is_empty());
}

#[kio::test]
async fn a_joining_fetch_wakes_when_its_pending_subscription_is_dropped() {
	let version = Version::Draft18;
	let h = serve(version);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut data = Vec::new();
	subscribe(Filter::NextObject, None)
		.encode_msg(&mut Encoder::new(&mut data, version.into()), version)
		.unwrap();
	let serving = kio::wait(
		h.publisher
			.handle_stream(ietf::Subscribe::ID, ietf::Body(bytes::Bytes::from(data)), stream)
			.unwrap(),
	);
	let mut fetching = Box::pin(joining_fetch(&h, 0));
	assert!(futures::poll!(fetching.as_mut()).is_pending());
	drop(serving);
	let mut response = bytes::Bytes::from(fetching.await.unwrap());
	let id = crate::coding::decode_varint(&mut response, version).unwrap();
	assert_eq!(id, ietf::RequestError::ID);
	assert_eq!(
		crate::coding::decode_buf(&mut response, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		INVALID_JOINING_REQUEST_ID
	);
	assert!(response.is_empty());
	assert!(h.publisher.joins.read().is_empty());
}

#[kio::test]
async fn a_joining_fetch_times_out_an_unresolved_subscription() {
	let version = Version::Draft18;
	let h = serve(version);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let _serving = h
		.publisher
		.clone()
		.run_subscribe_stream(stream, subscribe(Filter::NextObject, None));
	let mut response = bytes::Bytes::from(joining_fetch(&h, 0).await.unwrap());
	assert_eq!(
		crate::coding::decode_varint(&mut response, version).unwrap(),
		ietf::RequestError::ID
	);
	assert_eq!(
		crate::coding::decode_buf(&mut response, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		0x2
	);
	assert!(response.is_empty());
	assert!(h.log.resets().is_empty());
}

/// The group never held the promised prefix, so the fetch itself fails and the
/// refusal carries that error: refused before FETCH_OK, and never reset.
#[kio::test]
async fn a_joining_fetch_refuses_a_missing_prefix_before_fetch_ok() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 5 }).unwrap();
	group.start_at(1).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = Box::pin(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None)),
	);
	registered(&h, serving.as_mut()).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut response = bytes::Bytes::from(joining_fetch(&h, mark).await.expect("refuse before opening data"));
	assert_eq!(
		crate::coding::decode_varint(&mut response, version).unwrap(),
		ietf::RequestError::ID
	);
	assert_eq!(
		crate::coding::decode_buf(&mut response, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		DOES_NOT_EXIST
	);
	assert!(response.is_empty());
	assert!(h.log.resets().is_empty());
}

/// A relayed group that ended with an End of Group status reports that status as its
/// Largest Object. FETCH carries no status, so the join's prefix is every object before it.
#[kio::test]
async fn a_joining_fetch_ending_at_the_end_of_group_status_is_answered() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 5 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"catalog".as_slice()))
		.unwrap();
	group
		.set_end_object(crate::model::object::Fields {
			id: 1,
			properties: Default::default(),
		})
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = Box::pin(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None)),
	);
	registered(&h, serving.as_mut()).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(&h, mark).await.unwrap());
	assert_eq!(
		crate::coding::decode_varint(&mut buf, version).unwrap(),
		ietf::FetchOk::ID,
		"{version}"
	);
	let ok = crate::coding::decode_buf(&mut buf, version, |r, v| ietf::FetchOk::decode(r, v)).unwrap();
	assert_eq!(ok.end_location, Location { group: 5, object: 2 }, "{version}");
	assert_eq!(occurrences(&h.log, b"catalog"), 1, "{version}");
	assert!(h.log.resets().is_empty(), "{version}");
}

/// A joining FETCH whose prefix group was evicted is refused as missing before FETCH_OK.
#[kio::test]
async fn a_joining_fetch_refuses_a_prefix_group_it_lost() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut prefix = h.track.create_empty(group::Info { start: 5 }).unwrap();
	prefix
		.write_frame(Frame::new(prefix.key_time(), b"frame".as_slice()))
		.unwrap();
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = Box::pin(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None)),
	);
	registered(&h, serving.as_mut()).await;
	prefix.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();

	let mark = h.log.writes.lock().unwrap().len();
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: RequestId(REQUEST_ID),
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		)
		.await
		.unwrap();
	let mut response = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());
	assert_eq!(
		crate::coding::decode_varint(&mut response, version).unwrap(),
		ietf::RequestError::ID
	);
	assert_eq!(
		crate::coding::decode_buf(&mut response, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		DOES_NOT_EXIST
	);
	assert!(response.is_empty());
	assert!(h.log.resets().is_empty());
}

/// A joining FETCH that arrives after its subscription ended and the subscriber closed the
/// request has no live edge to name, so it is refused rather than answered from a group
/// that is no longer the edge of anything.
#[kio::test]
async fn a_joining_fetch_without_its_subscription_is_refused() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	run_live(&mut h, subscribe(Filter::NextObject, None)).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(&h, mark).await.unwrap());
	let id = crate::coding::decode_varint(&mut buf, version).unwrap();
	assert_eq!(id, ietf::RequestError::ID);
	assert_eq!(
		crate::coding::decode_buf(&mut buf, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		INVALID_JOINING_REQUEST_ID
	);
	assert!(buf.is_empty());
	assert!(h.log.resets().is_empty());
}

/// The refusal code of the REQUEST_ERROR a joining FETCH is answered with, failing on a
/// FETCH_OK.
async fn joining_refusal(h: &Serve, version: Version) -> u64 {
	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(h, mark).await.unwrap());
	assert_eq!(
		crate::coding::decode_varint(&mut buf, version).unwrap(),
		ietf::RequestError::ID,
		"{version}: the joining FETCH was answered"
	);
	crate::coding::decode_buf(&mut buf, version, |r, v| {
		Ok(ietf::RequestError::decode(r, v)?.error_code)
	})
	.unwrap()
}

/// Finish the track and drive `serving` until its PUBLISH_DONE is out, failing if the
/// request ends with it: a finished subscription keeps its join until the subscriber
/// closes the request.
async fn finish_and_retain(h: &mut Serve, mut serving: std::pin::Pin<&mut impl Future<Output = Result<(), Error>>>) {
	// Drop the finished producer before the subscription can process the end.
	let replacement = track::Producer::new(Default::default(), "unused", track::Info::timed());
	drop(std::mem::replace(&mut h.track, replacement).finish().unwrap());
	for _ in 0..200 {
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the request ended with the subscription"
		);
		if publish_done_sent(h) {
			return;
		}
		kio::clock::sim::yield_now().await;
	}
	panic!("PUBLISH_DONE never went out");
}

/// A track that ends within an RTT of SUBSCRIBE_OK ends its subscription before the
/// joining FETCH sent on that SUBSCRIBE_OK arrives. The FETCH is still answered with the
/// Largest group's head, until the subscriber closes the request.
#[kio::test]
async fn a_joining_fetch_after_the_track_ends_is_answered() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 4);
	let mut group = h.track.create_empty(group::Info { start: 5 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"the-head".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;
	finish_and_retain(&mut h, serving.as_mut()).await;

	// The FETCH lands an RTT after PUBLISH_DONE.
	kio::clock::sleep(Duration::from_millis(100)).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(&h, mark).await.unwrap());
	assert_eq!(
		crate::coding::decode_varint(&mut buf, version).unwrap(),
		ietf::FetchOk::ID,
		"{version}: the joining FETCH was refused"
	);
	let ok = crate::coding::decode_buf(&mut buf, version, |r, v| ietf::FetchOk::decode(r, v)).unwrap();
	assert_eq!(ok.end_location, Location { group: 5, object: 1 }, "{version}");
	assert_eq!(
		occurrences(&h.log, b"the-head"),
		1,
		"{version}: the head was not served"
	);
	assert!(h.log.resets().is_empty(), "{version}");

	// Closing the request drops the join, and a FETCH after that is refused.
	assert!(futures::poll!(serving.as_mut()).is_pending(), "{version}");
	assert!(!h.publisher.joins.read().is_empty(), "{version}");
	h.session.close(Close::Fin);
	serving.await.unwrap();
	assert!(
		h.publisher.joins.read().is_empty(),
		"{version}: the join outlived its request"
	);
	h.session.reopen();
	assert_eq!(joining_refusal(&h, version).await, INVALID_JOINING_REQUEST_ID);
}

/// A REQUEST_UPDATE that crossed PUBLISH_DONE is skipped, not taken as a protocol
/// violation, and the join stays until the subscriber's FIN.
#[kio::test]
async fn an_update_after_publish_done_keeps_the_join() {
	let version = Version::Draft18;
	// One script shared by every stream, so the update can arrive after PUBLISH_DONE.
	let mut h = serve_session(version, crate::track::Info::timed(), ScriptedSession::new(Vec::new()));
	publish_groups(&mut h, 5);
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;
	finish_and_retain(&mut h, serving.as_mut()).await;

	// REQUEST_UPDATE, Request ID 2, no parameters.
	h.session.push(&ietf::message::framed(0x02, &[2, 0], version));
	for _ in 0..10 {
		assert!(futures::poll!(serving.as_mut()).is_pending(), "{version}");
		kio::clock::sim::yield_now().await;
	}
	assert!(h.log.closes().is_empty(), "{version}: the update closed the session");
	assert!(
		!h.publisher.joins.read().is_empty(),
		"{version}: the update dropped the join"
	);

	h.session.close(Close::Fin);
	serving.await.unwrap();
	assert!(h.publisher.joins.read().is_empty(), "{version}");
}

/// A peer holding back flow control parks PUBLISH_DONE, and the kept join still goes
/// once the subscription's request token is revoked meanwhile.
#[kio::test]
async fn a_kept_join_ends_with_its_token_while_publish_done_waits() {
	let version = Version::Draft18;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".to_vec()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let bi = kio::Producer::new(true);
	let session = SinkSession::gated_bi(bi.consume());
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	// A limit of nothing, so only the token admits the subscription.
	auth.handle().authorize(&crate::auth::Grant::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	)
	.with_auth(auth.clone());

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	let accepted = async { requests.next().await.expect("a request") };
	let request = match futures::future::select(std::pin::pin!(accepted), serving.as_mut()).await {
		futures::future::Either::Left((request, _)) => request,
		futures::future::Either::Right((res, _)) => panic!("{version}: ended unverified: {res:?}"),
	};
	let enforced = request.accept(crate::auth::Grant::all());
	let joined = publisher.joins.wait(|joins| match joins.get(&RequestId(REQUEST_ID)) {
		Some(Some(_)) => Poll::Ready(()),
		_ => Poll::Pending,
	});
	match futures::future::select(std::pin::pin!(joined), serving.as_mut()).await {
		futures::future::Either::Left(_) => {}
		futures::future::Either::Right((res, _)) => panic!("{version}: subscription ended: {res:?}"),
	}

	// The request stream takes nothing more, so PUBLISH_DONE parks.
	{
		let Ok(mut writable) = bi.write() else {
			panic!("request stream gate closed");
		};
		*writable = false;
	}
	let _track = track.finish().unwrap();
	for _ in 0..50 {
		assert!(futures::poll!(serving.as_mut()).is_pending(), "{version}");
		settle().await;
	}
	assert!(
		!publisher.joins.read().is_empty(),
		"{version}: the finished join was not kept"
	);

	enforced.revoke(crate::SessionError::Unauthorized, "revoked");
	for _ in 0..10 {
		let _ = futures::poll!(serving.as_mut());
		settle().await;
	}
	assert!(
		publisher.joins.read().is_empty(),
		"{version}: the join outlived its grant while PUBLISH_DONE waited"
	);
}

/// A subscription the subscriber cancels before the track ends keeps nothing for a later
/// joining FETCH.
#[kio::test]
async fn an_unsubscribed_join_is_not_kept() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;
	h.session.close(Close::Fin);
	serving.await.unwrap();
	assert!(h.publisher.joins.read().is_empty(), "{version}");
	h.session.reopen();
	assert_eq!(joining_refusal(&h, version).await, INVALID_JOINING_REQUEST_ID);
}

/// The session closing frees every join a finished subscription kept.
#[kio::test]
async fn a_session_close_frees_every_kept_join() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	settle().await;
	let mut servings = Vec::new();
	for id in [REQUEST_ID, REQUEST_ID + 2] {
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mut msg = subscribe(Filter::NextObject, None);
		msg.request_id = RequestId(id);
		let mut serving = Box::pin(h.publisher.clone().run_subscribe_stream(stream, msg));
		registered_as(&h, RequestId(id), serving.as_mut()).await;
		servings.push(serving);
	}
	h.track.finish_shared().unwrap();
	for _ in 0..50 {
		for serving in &mut servings {
			assert!(futures::poll!(serving.as_mut()).is_pending(), "{version}");
		}
		kio::clock::sim::yield_now().await;
	}
	assert_eq!(
		h.publisher.joins.read().len(),
		2,
		"{version}: the finished joins were not kept"
	);

	crate::transport::poll::Session::close(&h.session, 0, "done");
	for serving in servings {
		serving.await.unwrap();
	}
	assert!(h.publisher.joins.read().is_empty(), "{version}");
}

/// A join kept past the track's end reads the cache on the session's scope, so it goes once
/// the token whose grant covered it leaves the scope, revoked as expired or otherwise, and a
/// late FETCH is refused.
#[kio::test]
async fn a_kept_join_ends_with_its_session_token() {
	const VERSION: Version = Version::Draft18;
	for code in [crate::SessionError::Expired, crate::SessionError::Unauthorized] {
		let end = &code;
		let (auth, mut requests, _cred) = auth_covering_other();
		let mut h = serve_with_auth(VERSION, auth, Vec::new());
		publish_groups(&mut h, 5);
		settle().await;

		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		let accepted = async { requests.next().await.expect("a request") };
		let request = match futures::future::select(std::pin::pin!(accepted), serving.as_mut()).await {
			futures::future::Either::Left((request, _)) => request,
			futures::future::Either::Right((res, _)) => panic!("{end:?}: ended unverified: {res:?}"),
		};
		let enforced = request.accept(grant_all_expiring(None));
		registered(&h, serving.as_mut()).await;
		finish_and_retain(&mut h, serving.as_mut()).await;

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(futures::poll!(serving.as_mut()).is_pending(), "{end:?}");
		enforced.revoke(code.clone(), "revoked");
		let _ = kio::clock::timeout(Duration::from_secs(1), serving.as_mut())
			.await
			.unwrap_or_else(|_| panic!("{end:?}: the join outlived its grant"));
		assert!(h.publisher.joins.read().is_empty(), "{end:?}");
		assert_eq!(
			joining_refusal(&h, VERSION).await,
			INVALID_JOINING_REQUEST_ID,
			"{end:?}"
		);
	}
}

#[kio::test]
async fn a_joining_fetch_rejects_unsupported_filters() {
	let version = Version::Draft18;
	for filter in [Filter::Unfiltered, Filter::Relative(0)] {
		let mut h = serve(version);
		publish_groups(&mut h, 5);
		settle().await;
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(
			h.publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(filter, None))
		);
		registered(&h, serving.as_mut()).await;
		let mark = h.log.writes.lock().unwrap().len();
		let result = joining_fetch(&h, mark).await;
		let mut buf = bytes::Bytes::from(result.unwrap());
		assert_eq!(
			crate::coding::decode_varint(&mut buf, version).unwrap(),
			ietf::RequestError::ID
		);
		assert_eq!(
			crate::coding::decode_buf(&mut buf, version, |r, v| Ok(
				ietf::RequestError::decode(r, v)?.error_code
			))
			.unwrap(),
			0x3
		);
	}
}

/// A subscription that started on an empty track has no prefix to serve, so the
/// fetch range is invalid on every draft that carries joining FETCH.
#[kio::test]
async fn a_joining_fetch_rejects_an_empty_snapshot() {
	let version = Version::Draft18;
	let h = serve(version);
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut buf = bytes::Bytes::from(joining_fetch(&h, mark).await.unwrap());
	let id = crate::coding::decode_varint(&mut buf, version).unwrap();
	assert_eq!(id, ietf::RequestError::ID);
	assert_eq!(
		crate::coding::decode_buf(&mut buf, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		INVALID_RANGE
	);
	assert!(buf.is_empty());
	assert!(h.log.resets().is_empty());
}

/// Every draft, each carrying a standalone FETCH or draft-22's filtered one.
const FETCH_DRAFTS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

/// A bounded FETCH_OK's End Location: one past `last` before draft 22,
/// and the object itself from then on. Whole-group answers use Object 0 before draft 22.
fn end_location(version: Version, group: u64, last: u64) -> Location {
	let object = match Filter::is_draft20(version) {
		true => last,
		false => last + 1,
	};
	Location { group, object }
}

/// Groups `0..count`, each holding `g-0` and `g-1`, skipping `hole`.
fn publish_pairs(h: &mut Serve, count: u64, hole: Option<u64>) {
	for key in (0..count).filter(|key| Some(*key) != hole) {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		for object in 0..2 {
			group
				.write_frame(Frame::new(group.key_time(), format!("{key}-{object}").into_bytes()))
				.unwrap();
		}
		group.finish().unwrap();
	}
}

/// Run a standalone FETCH of `room/video`, returning what the peer reads back.
///
/// `end` is spelled as draft 18 does: the last object plus one, or 0 for the whole
/// End Group. From draft 22 the same range goes out as an inclusive LOCATION_FILTER.
async fn standalone_fetch(h: &Serve, start: Location, end: Location, group_order: GroupOrder) -> bytes::Bytes {
	let fetch_type = fetch_range(h.publisher.version, "video", start, end);
	run_fetch(h, fetch_type, group_order, true).await
}

#[kio::test]
async fn a_cached_standalone_fetch_yields_while_writing() {
	for version in FETCH_DRAFTS {
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		for _ in 0..256 {
			group.write_frame(Frame::new(group.key_time(), vec![7; 1024])).unwrap();
		}
		group.finish().unwrap();
		settle().await;

		// A yield can reschedule the fetch itself. Observe Pending directly while
		// the always-writable sink has received only part of the payload.
		let mark = h.log.writes.lock().unwrap().len();
		let mut fetch = std::pin::pin!(standalone_fetch(
			&h,
			Location { group: 0, object: 0 },
			Location { group: 0, object: 256 },
			GroupOrder::Ascending,
		));
		let mut yielded = false;
		let wire = std::future::poll_fn(|cx| {
			let result = fetch.as_mut().poll(cx);
			if result.is_pending() {
				let written = h.log.writes.lock().unwrap().len() - mark;
				yielded |= (1024..256 * 1024).contains(&written);
			}
			result
		})
		.await;
		assert!(wire.len() > 256 * 1024);
		assert!(yielded, "{version}: wrote the cached group without yielding");
	}
}

/// A requester may FIN its request stream as soon as the FETCH is out (a relay proxying
/// a FETCH does): that ends its input, not the request, so the group is still served.
#[kio::test]
async fn a_fetch_is_served_after_its_requester_fins() {
	for version in FETCH_DRAFTS {
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"fetched after FIN".as_slice()))
			.unwrap();
		group.finish().unwrap();
		settle().await;

		// The request stream reads as finished from the start: the FETCH, then a FIN.
		let requester = ScriptedSession::per_stream_eof(vec![Vec::new()]);
		let stream = Stream::open(&crate::driver::Transport::new(requester), version)
			.await
			.unwrap();
		let fetch_type = fetch_range(
			version,
			"video",
			Location { group: 0, object: 0 },
			Location { group: 0, object: 1 },
		);
		h.publisher
			.clone()
			.run_fetch_stream(
				stream,
				ietf::Fetch {
					authorization_token: None,
					request_id: FETCH_ID,
					subscriber_priority: 128,
					group_order: GroupOrder::Ascending,
					fetch_type,
					range_filters: false,
					fill_timeout: true,
					properties_wanted: true,
				},
			)
			.await
			.unwrap();
		assert_eq!(
			occurrences(&h.log, b"fetched after FIN"),
			1,
			"{version}: the FETCH was dropped at its requester's FIN"
		);
	}
}

/// A standalone FETCH of `room/<track>`, spelled as [`standalone_fetch`] describes.
fn fetch_range(version: Version, track: &'static str, start: Location, end: Location) -> FetchType<'static> {
	let namespace = crate::Path::from_static("room");
	let track = track.into();
	match Filter::is_draft20(version) {
		true => FetchType::Filtered {
			namespace,
			track,
			filter: Filter::Absolute {
				start,
				end: Some(EndLocation {
					group: end.group,
					object: end.object.checked_sub(1),
				}),
			},
		},
		false => FetchType::Standalone {
			namespace,
			track,
			start,
			end,
		},
	}
}

fn largest_fetch(filter: Filter) -> FetchType<'static> {
	FetchType::Filtered {
		namespace: crate::Path::from_static("room"),
		track: "video".into(),
		filter,
	}
}

/// Run a FETCH, returning what the peer reads back.
async fn run_fetch(
	h: &Serve,
	fetch_type: FetchType<'static>,
	group_order: GroupOrder,
	properties_wanted: bool,
) -> bytes::Bytes {
	let version = h.publisher.version;
	let mark = h.log.writes.lock().unwrap().len();
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order,
				fetch_type,
				range_filters: false,
				fill_timeout: true,
				properties_wanted,
			},
		)
		.await
		.unwrap();
	bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec())
}

/// Whether `version` answers a FETCH with FETCH_OK. Its End Location and End Of Track have
/// no counterpart in draft-23's REQUEST_OK, which decodes them as their defaults: there the
/// fetch stream's own End of Group or End of Track says where the response ends.
fn names_its_end(version: Version) -> bool {
	ietf::FetchOk::id(version) == ietf::FetchOk::ID
}

/// Decode a FETCH_OK and the ascending fetch stream after it, as `(group, object, payload)`.
fn fetch_answer(wire: bytes::Bytes, version: Version) -> (ietf::FetchOk, Vec<(u64, u64, String)>) {
	fetch_answer_in(wire, version, GroupOrder::Ascending)
}

/// Decode a FETCH_OK and the fetch stream after it, its groups in `order`.
fn fetch_answer_in(
	wire: bytes::Bytes,
	version: Version,
	order: GroupOrder,
) -> (ietf::FetchOk, Vec<(u64, u64, String)>) {
	let (ok, objects, _) = fetch_answer_tail(wire, version, order);
	(ok, objects)
}

/// Decode the answer to a FETCH and the fetch stream after it, its groups in `order`,
/// with draft-23's End of Group (`false`) or End of Track (`true`) if one ends the stream.
fn fetch_answer_tail(
	wire: bytes::Bytes,
	version: Version,
	order: GroupOrder,
) -> (ietf::FetchOk, Vec<(u64, u64, String)>, Option<bool>) {
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(
		buf.varint().unwrap(),
		ietf::FetchOk::id(version),
		"{version}: not a FETCH_OK"
	);
	let ok = ietf::FetchOk::decode(&mut buf, version).unwrap();
	let (objects, tail) = fetch_entries(&mut buf, version, order);
	(ok, objects, tail)
}

/// Decode a fetch stream from its type, as [`fetch_answer_tail`] does past the answer.
fn fetch_entries(
	buf: &mut Decoder<'_>,
	version: Version,
	order: GroupOrder,
) -> (Vec<(u64, u64, String)>, Option<bool>) {
	assert_eq!(buf.varint().unwrap(), FetchHeader::TYPE);
	assert_eq!(FetchHeader::decode(buf, version).unwrap().request_id, FETCH_ID);

	let mut objects = Vec::new();
	let mut prior: Option<(u64, u64)> = None;
	let mut tail = None;
	while !buf.is_empty() {
		let (group, object) = {
			let (group, object) = match ietf::FetchObject::decode(buf, version).unwrap() {
				ietf::FetchObject::Object { group, object, .. } => (group, object),
				ietf::FetchObject::EndOfGroup { track } => {
					// End of Track ends the stream; End of Group only its group.
					assert!(!track || buf.is_empty(), "{version}: entries after the track's end");
					tail = Some(track);
					continue;
				}
				// Recorded as an entry of its own, its payload naming its reason. Draft-23 spells
				// it against the prior entry.
				ietf::FetchObject::EndOfRange { reason, group, object } => {
					let delta = ietf::FetchObject::has_group_end(version);
					let (group, object) = match prior.filter(|_| delta) {
						Some((prior, id)) if group == 0 => (prior, id + 1 + object),
						Some((prior, _)) => (prior + group, object),
						None => (group, object),
					};
					objects.push((group, object, format!("end of range {reason:#x}")));
					prior = Some((group, object));
					continue;
				}
			};
			match (prior, group) {
				(None, group) => (group.unwrap(), object.unwrap()),
				// No Group ID: the same group, and an absent Object ID Delta is one.
				(Some((group, prior)), None) => (
					group,
					prior + object.map_or(1, |delta| delta + ietf::FetchObject::object_delta_bias(version)),
				),
				(Some((prior, _)), Some(group)) => {
					let group = match (version, order) {
						(_, GroupOrder::Descending) => prior - group - 1,
						_ => prior + group + 1,
					};
					(group, object.unwrap())
				}
			}
		};
		let size = buf.varint().unwrap() as usize;
		let payload = String::from_utf8(buf.slice(size).unwrap().to_vec()).unwrap();
		objects.push((group, object, payload));
		prior = Some((group, object));
	}
	(objects, tail)
}

/// The `(group, object, payload)` a range of two-frame groups holds.
fn pairs(groups: impl IntoIterator<Item = u64>) -> Vec<(u64, u64, String)> {
	groups
		.into_iter()
		.flat_map(|group| (0..2).map(move |object| (group, object, format!("{group}-{object}"))))
		.collect()
}

/// A whole group is answered on one fetch stream.
#[kio::test]
async fn a_standalone_fetch_serves_one_whole_group() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 5, None);
		settle().await;

		// An End Object of 0 asks for the whole End Group.
		let buf = standalone_fetch(
			&h,
			Location { group: 2, object: 0 },
			Location { group: 2, object: 0 },
			GroupOrder::Ascending,
		)
		.await;
		let (ok, objects) = fetch_answer(buf, version);
		let end = match Filter::is_draft20(version) {
			true => Location { group: 2, object: 1 },
			false => Location { group: 2, object: 0 },
		};
		if names_its_end(version) {
			assert_eq!(ok.end_location, end, "{version}");
		}
		assert!(!ok.end_of_track, "{version}");
		assert_eq!(objects, pairs([2]), "{version}");
		assert!(h.log.resets().is_empty(), "{version}");
	}
}

/// A standalone FETCH spanning finished groups writes them in ascending order.
#[kio::test]
async fn a_standalone_fetch_serves_a_range_of_groups() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 3, None);
		settle().await;
		let buf = standalone_fetch(
			&h,
			Location { group: 0, object: 0 },
			Location { group: 2, object: 0 },
			GroupOrder::Ascending,
		)
		.await;
		let (_, objects) = fetch_answer(buf, version);
		assert_eq!(objects, pairs([0, 1, 2]), "{version}");
	}
}

/// A range whose last group's first object is still arriving streams it as it lands, with
/// that group's Group ID still a delta past the group before it.
#[kio::test]
async fn a_range_fetch_streams_a_half_written_last_object_under_its_group_id() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 4, None);
		let live = h.track.create_empty(group::Info { start: 4 }).unwrap();
		let timestamp = live.key_time();
		let mut frame = live.create_frame(frame::Info { timestamp, size: 3 }).unwrap();
		frame.write(b"4-".as_slice()).unwrap();
		settle().await;
		let fetch = standalone_fetch(
			&h,
			Location { group: 3, object: 0 },
			Location { group: 4, object: 1 },
			GroupOrder::Ascending,
		);
		let finish = async {
			settle().await;
			frame.write(b"0".as_slice()).unwrap();
			// The group stays open, live past the range.
			frame.finish().unwrap()
		};
		let (buf, _live) = futures::join!(fetch, finish);
		let (_, objects) = fetch_answer(buf, version);
		let mut want = pairs([3]);
		want.push((4, 0, "4-0".into()));
		assert_eq!(objects, want, "{version}");
	}
}

/// A range is served in ascending order only: a descending one is refused before FETCH_OK.
#[kio::test]
async fn a_descending_range_fetch_is_refused() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 3, None);
		settle().await;
		let buf = standalone_fetch(
			&h,
			Location { group: 0, object: 0 },
			Location { group: 2, object: 0 },
			GroupOrder::Descending,
		)
		.await;
		assert_eq!(fetch_refusal(buf, version), request::NOT_SUPPORTED, "{version}");
	}
}

/// Timed groups keyed by their start leave the keys inside each group's span unproduced, so
/// a range starting or ending there is answered with the groups it reaches, the keys before
/// each marked never produced.
#[kio::test]
async fn a_range_fetch_bounded_inside_group_spans_serves_the_groups_it_reaches() {
	for version in FETCH_DRAFTS {
		let h = serve(version);
		// Appended, so the keys between group starts are declared never produced.
		for key in [0, 10, 20, 30] {
			let mut group = h
				.track
				.append_empty(crate::Timestamp::from_millis(key).unwrap())
				.unwrap();
			for object in 0..2 {
				group
					.write_frame(Frame::new(group.key_time(), format!("{key}-{object}").into_bytes()))
					.unwrap();
			}
			group.finish().unwrap();
		}
		settle().await;
		let buf = standalone_fetch(
			&h,
			Location { group: 5, object: 0 },
			Location { group: 25, object: 0 },
			GroupOrder::Ascending,
		)
		.await;
		let (_, objects) = fetch_answer(buf, version);
		let mut want = vec![nonexistent(9)];
		want.extend(pairs([10]));
		want.push(nonexistent(19));
		want.extend(pairs([20]));
		assert_eq!(objects, want, "{version}");
	}
}

/// A key skipped between two groups is marked never produced, while one the cache simply
/// lacks, as when it was never received, leaves a copy with nowhere to fill it from no
/// way to answer the range: an origin, or a copy from a moq-lite-05/06 upstream.
#[kio::test]
async fn a_range_fetch_marks_a_skipped_key_and_refuses_a_missing_one() {
	for version in FETCH_DRAFTS {
		for (skipped, received) in [(true, false), (false, false), (false, true)] {
			let mut h = serve(version);
			if received {
				h.track.received();
			}
			publish_pairs(&mut h, 4, Some(2));
			if skipped {
				h.track.skip_groups(2..3);
			}
			settle().await;
			let buf = standalone_fetch(
				&h,
				Location { group: 1, object: 0 },
				Location { group: 3, object: 0 },
				GroupOrder::Ascending,
			)
			.await;
			if !skipped {
				assert_eq!(fetch_refusal(buf, version), request::NOT_SUPPORTED, "{version}");
				continue;
			}
			let (_, objects) = fetch_answer(buf, version);
			let mut want = pairs([1]);
			want.push(nonexistent(2));
			want.extend(pairs([3]));
			assert_eq!(objects, want, "{version}");
		}
	}
}

/// A track that can fill history answers a range whose newest groups it lacks: it waits
/// for them however they arrive, newest last, then serves the range in order.
#[kio::test]
async fn a_range_fetch_waits_for_its_missing_newest_groups() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		let dynamic = h.track.requests();
		publish_pairs(&mut h, 1, None);
		settle().await;
		let fetch = standalone_fetch(
			&h,
			Location { group: 0, object: 0 },
			Location { group: 2, object: 0 },
			GroupOrder::Ascending,
		);
		let fill = async {
			let fill = kio::wait(|waiter| dynamic.poll_requested_fill(waiter))
				.await
				.unwrap()
				.expect("the range asks a fill");
			// Newest last: the range's last group is known only once it lands.
			for key in [1, 2] {
				let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
				for object in 0..2 {
					group
						.write_frame(Frame::new(group.key_time(), format!("{key}-{object}").into_bytes()))
						.unwrap();
				}
				group.finish().unwrap();
				settle().await;
			}
		};
		let (buf, ()) = futures::join!(fetch, fill);
		let (_, objects) = fetch_answer(buf, version);
		assert_eq!(objects, pairs([0, 1, 2]), "{version}");
	}
}

/// Keys past the newest group declared never produced end the range at that group, even
/// with no group after them yet. Before draft 20 the answer still covers the end asked for
/// (draft-18 section 10.13), unless the track ended short of it.
#[kio::test]
async fn a_range_fetch_ends_before_a_trailing_skip() {
	for version in FETCH_DRAFTS {
		for ended in [false, true] {
			let mut h = serve(version);
			publish_pairs(&mut h, 2, None);
			match ended {
				true => h.track.finish_shared().unwrap(),
				false => h.track.skip_groups(2..4),
			}
			settle().await;
			let buf = standalone_fetch(
				&h,
				Location { group: 0, object: 0 },
				Location { group: 3, object: 0 },
				GroupOrder::Ascending,
			)
			.await;
			let (ok, objects) = fetch_answer(buf, version);
			assert_eq!(objects, pairs([0, 1]), "{version} ended={ended}");
			if names_its_end(version) {
				let end = match (Filter::is_draft20(version), ended) {
					(true, _) => end_location(version, 1, 1),
					(false, true) => Location { group: 1, object: 0 },
					(false, false) => Location { group: 3, object: 0 },
				};
				assert_eq!(ok.end_location, end, "{version} ended={ended}");
				assert_eq!(ok.end_of_track, ended, "{version}");
			}
		}
	}
}

/// A group below the range's last that is still arriving is streamed as it lands, and the
/// range goes on once it ends, rather than the FETCH being refused or that group sent cut.
#[kio::test]
async fn a_range_fetch_streams_an_older_group_still_arriving() {
	for version in FETCH_DRAFTS {
		let h = serve(version);
		let mut arriving = h.track.create_empty(group::Info { start: 0 }).unwrap();
		arriving
			.write_frame(Frame::new(arriving.key_time(), b"0-0".to_vec()))
			.unwrap();
		let mut last = h.track.create_empty(group::Info { start: 1 }).unwrap();
		for object in 0..2 {
			last.write_frame(Frame::new(last.key_time(), format!("1-{object}").into_bytes()))
				.unwrap();
		}
		last.finish().unwrap();
		settle().await;
		let fetch = standalone_fetch(
			&h,
			Location { group: 0, object: 0 },
			Location { group: 1, object: 0 },
			GroupOrder::Ascending,
		);
		let finish = async {
			settle().await;
			arriving
				.write_frame(Frame::new(arriving.key_time(), b"0-1".to_vec()))
				.unwrap();
			arriving.finish().unwrap();
		};
		let (buf, ()) = futures::join!(fetch, finish);
		let (_, objects) = fetch_answer(buf, version);
		assert_eq!(objects, pairs([0, 1]), "{version}");
	}
}

/// The entry `fetch_answer` decodes an End of Non-Existent Range closing group `key` as.
fn nonexistent(key: u64) -> (u64, u64, String) {
	(key, (1 << 62) - 1, "end of range 0x8c".into())
}

/// Draft-23 answers with REQUEST_OK, which has no End Location and no End Of Track. A
/// group below the newest ends at the requested end, so the answer names no Largest
/// Object, and End of Group follows its last object. The last group of a finished track
/// reaches the Largest Object, which the answer names, and End of Track follows.
#[kio::test]
async fn a_draft23_fetch_is_answered_with_request_ok() {
	let version = Version::Draft23;
	let mut h = serve(version);
	publish_pairs(&mut h, 5, None);
	settle().await;

	let whole = Location { group: 2, object: 0 };
	let buf = standalone_fetch(&h, whole, whole, GroupOrder::Ascending).await;
	let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
	assert_eq!(ok.largest, None, "an older group ends below the Largest Object");
	assert_eq!(objects, pairs([2]));
	assert_eq!(tail, Some(false), "End of Group follows the group's last object");

	h.track.finish_shared().unwrap();
	settle().await;
	let buf = standalone_fetch(
		&h,
		Location { group: 4, object: 1 },
		Location { group: 4, object: 0 },
		GroupOrder::Any,
	)
	.await;
	let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
	assert_eq!(ok.largest, Some(Location { group: 4, object: 1 }));
	assert_eq!(objects, pairs([4])[1..].to_vec());
	assert_eq!(tail, Some(true), "End of Track follows the track's last object");
	assert!(h.log.resets().is_empty());
}

/// A standalone FETCH's token is a session token: its grant joins the scope, outliving the
/// request, and admits the next unnamed FETCH too.
#[kio::test]
async fn a_standalone_fetch_token_joins_the_scope() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 1, None);
		settle().await;
		let auth = crate::auth::Link::new(false);
		let mut requests = auth.handle().requests();
		auth.handle().authorize(&crate::auth::Grant::default());
		h.publisher = h.publisher.clone().with_auth(auth);
		let msg = ietf::Fetch {
			authorization_token: Some(request_token()),
			request_id: FETCH_ID,
			subscriber_priority: 128,
			group_order: GroupOrder::Ascending,
			fetch_type: fetch_range(
				version,
				"video",
				Location { group: 0, object: 0 },
				Location { group: 0, object: 0 },
			),
			range_filters: false,
			fill_timeout: false,
			properties_wanted: true,
		};
		let mut body = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
			.unwrap();
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		let serving = kio::wait(
			h.publisher
				.clone()
				.handle_stream(ietf::Fetch::ID, ietf::Body(body.into()), stream)
				.unwrap(),
		);
		let ((), issued) = futures::join!(serving, async {
			requests.next().await.unwrap().accept(crate::auth::Grant::all())
		});
		let wire = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());
		let (_, objects) = fetch_answer(wire, version);
		assert_eq!(objects, pairs([0]));
		assert!(futures::FutureExt::now_or_never(issued.closed()).is_none());
		let mut unnamed = msg;
		unnamed.authorization_token = None;
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		h.publisher
			.clone()
			.run_fetch_stream(stream, unnamed.clone())
			.await
			.unwrap();
		let wire = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());
		let (_, objects) = fetch_answer(wire, version);
		assert_eq!(objects, pairs([0]), "{version}: the unnamed FETCH rides the scope");

		issued.revoke(crate::SessionError::Expired, "expired");
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mark = h.log.writes.lock().unwrap().len();
		h.publisher.clone().run_fetch_stream(stream, unnamed).await.unwrap();
		assert_eq!(
			refusal_code(&h.log.writes.lock().unwrap()[mark..], version),
			Some(request::to_code(
				&Error::Stream(StreamError::Unauthorized),
				request::Kind::Fetch,
				version
			))
		);
	}
}

/// FETCH_OK carries the properties SUBSCRIBE_OK would, as far as each draft has room for
/// them, and INCLUDE_PROPERTIES=0 empties the block. The objects never carry a Timestamp.
#[kio::test]
async fn fetch_ok_carries_the_track_properties() {
	let info = track::Info {
		max_age: Some(Duration::from_secs(5)),
		priority: 72,
		timescale: Some(crate::Timescale::MILLI),
		..Default::default()
	};
	let stamp = crate::Timestamp::from_millis(123_456).unwrap();

	for version in FETCH_DRAFTS {
		// Only draft-22's FETCH can carry the opt-out.
		let opt_out = Filter::is_draft20(version).then_some(false);
		for wanted in [Some(true), opt_out].into_iter().flatten() {
			let h = serve(version);
			let track = h._broadcast.broadcast().create_track("timed", info.clone()).unwrap();
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group.write_frame(Frame::new(stamp, b"stamped".as_slice())).unwrap();
			group.finish().unwrap();
			settle().await;

			let range = fetch_range(
				version,
				"timed",
				Location { group: 0, object: 0 },
				Location { group: 0, object: 0 },
			);
			let (ok, objects) = fetch_answer(run_fetch(&h, range, GroupOrder::Ascending, wanted).await, version);
			assert_eq!(objects.len(), 1, "{version}");

			let expected = track_properties(&info, wanted, version, true).unwrap();
			assert_eq!(ok.properties, expected, "{version} wanted={wanted}");

			let mut timestamp = Vec::new();
			let mut encoder = Encoder::new(&mut timestamp, version.into());
			encoder.varint(0x10).unwrap();
			encoder.varint(stamp.value()).unwrap();
			assert_eq!(occurrences(&h.log, &timestamp), 0, "{version} wanted={wanted}");
		}
	}
}

/// The Publisher Priority each object on a fetch stream states, after its FETCH_HEADER.
fn fetch_object_priorities(buf: &mut Decoder<'_>, version: Version) -> Vec<Option<u8>> {
	assert_eq!(buf.varint().unwrap(), FetchHeader::TYPE, "{version}");
	FetchHeader::decode(buf, version).unwrap();
	let mut priorities = Vec::new();
	while !buf.is_empty() {
		let priority = match ietf::FetchObject::decode(buf, version).unwrap() {
			ietf::FetchObject::Object { priority, .. } => priority,
			// Draft-23 follows a group read to its end with End of Group, the last thing
			// on the stream.
			ietf::FetchObject::EndOfGroup { .. } => {
				assert!(buf.is_empty(), "{version}: objects after the group's end");
				break;
			}
			ietf::FetchObject::EndOfRange { .. } => panic!("{version}: unexpected End of Range"),
		};
		let size = buf.varint().unwrap() as usize;
		buf.slice(size).unwrap();
		priorities.push(priority);
	}
	priorities
}

/// A fetch stream's first object states the track's Publisher Priority, as a subgroup
/// header does, and every later one inherits it. Model 72 is wire 55 (lower first).
#[kio::test]
async fn a_standalone_fetch_states_the_track_priority() {
	for version in FETCH_DRAFTS {
		let mut h = serve_track(
			version,
			track::Info {
				priority: 72,
				..track::Info::timed()
			},
		);
		publish_pairs(&mut h, 3, None);
		settle().await;

		let wire = standalone_fetch(
			&h,
			Location { group: 2, object: 0 },
			Location { group: 2, object: 0 },
			GroupOrder::Ascending,
		)
		.await;
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::FetchOk::id(version), "{version}");
		ietf::FetchOk::decode(&mut buf, version).unwrap();
		assert_eq!(
			fetch_object_priorities(&mut buf, version),
			[Some(55), None],
			"{version}"
		);
	}
}

/// A fill's fetch stream states the track's Publisher Priority the same way.
#[kio::test]
async fn a_fill_states_the_track_priority() {
	let version = Version::Draft22;
	let h = serve_track(
		version,
		track::Info {
			priority: 72,
			..track::Info::timed()
		},
	);
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"fill".as_slice()))
		.unwrap();
	group.finish().unwrap();

	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 4, object: 0 },
		last: 4,
		until: None,
	};
	h.publisher
		.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
		.await;
	let wire = bytes::Bytes::from(h.log.writes.lock().unwrap().to_vec());
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(fetch_object_priorities(&mut buf, version), [Some(55)]);
}

/// A fill reaching the Largest Object of a group a relay holds with its END_OF_GROUP, which
/// Largest names, ends cleanly at that status rather than resetting: it is no frame, so the
/// objects below it are the whole fill.
#[kio::test]
async fn a_fill_through_the_terminal_object_is_served_whole() {
	let h = serve(Version::Draft22);
	let group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	let key_time = group.key_time();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	let mut frame = group
		.create_object(frame::Header {
			info: frame::Info {
				size: 4,
				timestamp: key_time,
			},
			fields: Some(std::sync::Arc::new(crate::model::object::Fields {
				id: 0,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	frame.write(&b"head"[..]).unwrap();
	let group = frame.finish().unwrap();
	group
		.set_end_object(crate::model::object::Fields {
			id: 1,
			properties: Default::default(),
		})
		.unwrap();
	group.finish().unwrap();

	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let opened = AtomicU64::new(0);
	// The wire still names the terminal object as Largest, as a relay preserves it, so the
	// fill's cap lands one past it.
	assert_eq!(
		super::live_edge(&h.track.consume()).largest,
		Some(Location { group: 4, object: 1 })
	);
	let fill = FillServe::Range {
		start: Location { group: 4, object: 0 },
		last: 4,
		until: Some(2),
	};
	h.publisher
		.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
		.await;
	assert_eq!(occurrences(&h.log, b"head"), 1);
	assert!(h.log.resets().is_empty(), "{:?}", h.log.resets());
}

/// A fill sent whole whose FIN the subscriber never acknowledges resets once its group goes
/// stale, rather than hold the connection for stale bytes until the subscription ends. With
/// every byte acknowledged and only the FIN outstanding, it keeps waiting so the reader still
/// sees clean EOF.
#[kio::test]
async fn a_stale_fill_resets_only_with_bytes_unacknowledged() {
	for acked in [false, true] {
		stale_fill(acked).await;
	}
}

async fn stale_fill(acked: bool) {
	let version = Version::Draft22;
	let budget = Duration::from_secs(2);
	let session = ScriptedSession::per_stream(vec![Vec::new()]).with_unacked_uni_fins(1);
	let h = serve_session(version, track::Info::timed().with_max_age(Some(budget)), session);
	if !acked {
		h.log.ack(0);
	}
	// Frozen timestamps, so only the wall clock since group 5 arrived convicts group 4.
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"fill".as_slice()))
		.unwrap();
	group.finish().unwrap();

	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: None,
		request_id: RequestId(REQUEST_ID),
		priority: kio::Producer::new(PRIORITY).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	let opened = AtomicU64::new(0);
	let fill = FillServe::Range {
		start: Location { group: 4, object: 0 },
		last: 4,
		until: None,
	};
	let mut run = std::pin::pin!(
		h.publisher
			.run_fill(fill, &ranking, h.track.consume(), &opened, ranking.request_id)
	);
	let finished = || h.log.trail().iter().any(|(_, sent)| *sent == Sent::Finish);
	kio::clock::timeout(Duration::from_secs(1), async {
		while !finished() {
			assert!(futures::poll!(run.as_mut()).is_pending(), "the FIN is unacknowledged");
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	})
	.await
	.expect("the fill went out whole");

	let mut next = h.track.create_empty(group::Info { start: 5 }).unwrap();
	next.write_frame(Frame::new(next.key_time(), b"next".as_slice()))
		.unwrap();
	next.finish().unwrap();
	kio::clock::sim::advance(budget - Duration::from_millis(1)).await;
	assert!(futures::poll!(run.as_mut()).is_pending(), "still within the budget");
	assert!(h.log.resets().is_empty());

	kio::clock::sim::advance(Duration::from_millis(1)).await;
	if acked {
		assert!(futures::poll!(run.as_mut()).is_pending(), "only the FIN is outstanding");
		assert!(h.log.resets().is_empty(), "{:?}", h.log.resets());
		return;
	}
	kio::clock::timeout(budget, run).await.expect("the stale fill resets");
	assert_eq!(h.log.resets().len(), 1, "the fill's stream reset");
}

/// A draft-23 FETCH whose every object went out but whose End of Group is parked on flow
/// control resets once its group goes stale, as one parked on its FETCH_HEADER does.
#[kio::test]
async fn a_fetch_parked_on_its_end_of_group_resets_once_its_group_goes_stale() {
	let version = Version::Draft23;
	let budget = Duration::from_secs(2);
	let fetch = || ietf::Fetch {
		authorization_token: None,
		request_id: FETCH_ID,
		subscriber_priority: 128,
		group_order: GroupOrder::Ascending,
		fetch_type: fetch_range(
			version,
			"video",
			Location { group: 0, object: 0 },
			Location { group: 0, object: 0 },
		),
		range_filters: false,
		fill_timeout: true,
		properties_wanted: false,
	};
	let answer = |session: ScriptedSession| {
		let h = serve_session(version, track::Info::timed().with_max_age(Some(budget)), session);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"fetch".as_slice()))
			.unwrap();
		group.finish().unwrap();
		h
	};
	let written = |h: &Serve| -> Vec<u8> {
		data_streams(&h.log)
			.into_values()
			.flatten()
			.filter_map(|sent| match sent {
				Sent::Write(bytes) => Some(bytes),
				_ => None,
			})
			.flatten()
			.collect()
	};

	// The whole answer, read with credit to spare, ends with End of Group. It can finish on
	// the very poll that sends the FIN, so a ready answer ends the wait too.
	let h = answer(ScriptedSession::per_stream(vec![Vec::new()]));
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut fetching = std::pin::pin!(h.publisher.clone().run_fetch_stream(stream, fetch()));
	let finished = |h: &Serve| {
		data_streams(&h.log)
			.values()
			.flatten()
			.any(|sent| *sent == Sent::Finish)
	};
	kio::clock::timeout(Duration::from_secs(10), async {
		while !finished(&h) && futures::poll!(fetching.as_mut()).is_pending() {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	})
	.await
	.expect("the answer went out whole");
	assert!(finished(&h), "the answer was finished");
	let whole = written(&h);
	let mut marker = Vec::new();
	crate::coding::Encode::encode(
		&ietf::FetchObject::EndOfGroup { track: false },
		&mut crate::coding::Encoder::new(&mut marker, version.into()),
		version,
	)
	.unwrap();
	assert!(whole.ends_with(&marker), "the answer ends with End of Group: {whole:?}");

	// One byte short, so every object goes out and only End of Group's last byte parks.
	let session = ScriptedSession::per_stream(vec![Vec::new()]).with_uni_send_window(whole.len() - 1);
	let h = answer(session);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut fetching = std::pin::pin!(h.publisher.clone().run_fetch_stream(stream, fetch()));
	serve_until(fetching.as_mut(), "the objects went out", || {
		written(&h).len() == whole.len() - 1
	})
	.await;

	let mut next = h.track.create_empty(group::Info { start: 1 }).unwrap();
	next.write_frame(Frame::new(next.key_time(), b"next".as_slice()))
		.unwrap();
	next.finish().unwrap();
	kio::clock::sim::advance(budget - Duration::from_millis(1)).await;
	assert!(futures::poll!(fetching.as_mut()).is_pending(), "within the budget");
	assert!(h.log.resets().is_empty());

	kio::clock::sim::advance(Duration::from_millis(1)).await;
	let _ = kio::clock::timeout(budget, fetching.as_mut())
		.await
		.expect("the stale fetch stayed parked on its End of Group");
	let resets = data_streams(&h.log)
		.into_values()
		.flatten()
		.filter(|sent| matches!(sent, Sent::Reset(_)))
		.count();
	assert_eq!(resets, 1, "the fetch stream reset");
}

/// A standalone FETCH whose FETCH_HEADER is parked on flow control resets once its group
/// goes stale, rather than hold the stream and its rank for a response nobody wants.
#[kio::test]
async fn a_fetch_parked_on_its_header_resets_once_its_group_goes_stale() {
	for version in FETCH_DRAFTS {
		let budget = Duration::from_secs(2);
		// One byte of credit, so the FETCH_HEADER starts and then parks.
		let session = ScriptedSession::per_stream(vec![Vec::new()]).with_uni_send_window(1);
		let h = serve_session(version, track::Info::timed().with_max_age(Some(budget)), session);
		// Frozen timestamps, so only the wall clock since group 1 arrived convicts group 0.
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"fetch".as_slice()))
			.unwrap();
		group.finish().unwrap();

		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let fetch_type = fetch_range(
			version,
			"video",
			Location { group: 0, object: 0 },
			Location { group: 0, object: 0 },
		);
		let mut fetching = std::pin::pin!(h.publisher.clone().run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: true,
				properties_wanted: false,
			},
		));
		serve_until(fetching.as_mut(), "the FETCH_HEADER started", || {
			!data_streams(&h.log).is_empty()
		})
		.await;

		let mut next = h.track.create_empty(group::Info { start: 1 }).unwrap();
		next.write_frame(Frame::new(next.key_time(), b"next".as_slice()))
			.unwrap();
		next.finish().unwrap();
		kio::clock::sim::advance(budget - Duration::from_millis(1)).await;
		assert!(
			futures::poll!(fetching.as_mut()).is_pending(),
			"{version}: within the budget"
		);
		assert!(h.log.resets().is_empty(), "{version}");

		kio::clock::sim::advance(Duration::from_millis(1)).await;
		let _ = kio::clock::timeout(budget, fetching.as_mut())
			.await
			.unwrap_or_else(|_| panic!("{version}: the stale fetch stayed parked"));
		let resets: Vec<_> = data_streams(&h.log)
			.into_values()
			.flatten()
			.filter(|sent| matches!(sent, Sent::Reset(_)))
			.collect();
		assert_eq!(resets.len(), 1, "{version}: the fetch stream reset");
	}
}

/// The Track Properties block a publisher upstream of a relay sent on `version`: an even
/// property the draft defines but moq-net does not implement (OBJECT_DELIVERY_TIMEOUT),
/// and an odd one from the application range.
fn unknown_properties(version: Version) -> ietf::Properties {
	let mut block = Vec::new();
	let mut w = Encoder::new(&mut block, version.into());
	w.varint(0x02).unwrap();
	w.varint(5000).unwrap();
	w.varint(0x3801 - 0x02).unwrap();
	w.bytes(b"opaque").unwrap();
	let properties = crate::coding::decode_buf(&mut bytes::Bytes::from(block), version, |r, v| {
		ietf::Properties::decode(r, v)
	})
	.unwrap();
	assert_eq!(properties.unknown.len(), 2, "{version}");
	properties
}

/// Every answer describing the track forwards the properties moq-net does not interpret
/// unchanged, beside the ones it does, on every draft with a Track Properties block.
#[kio::test]
async fn unknown_track_properties_are_forwarded() {
	for version in [Version::Draft22, Version::Draft23] {
		let upstream = unknown_properties(version);
		let info = track::Info {
			properties: Some(Arc::new(crate::model::object::TrackProperties {
				version,
				values: upstream.unknown.clone(),
			})),
			..track::Info::timed()
		};

		let mut h = serve_track(version, info.clone());
		run_live(&mut h, subscribe(Filter::NextObject, None)).await;
		assert_eq!(
			subscribe_ok(&h.log, version).properties.unknown,
			upstream.unknown,
			"{version}: SUBSCRIBE_OK"
		);

		let h = serve_track(version, info.clone());
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"a".as_slice()))
			.unwrap();
		group.finish().unwrap();
		settle().await;
		let range = fetch_range(
			version,
			"video",
			Location { group: 0, object: 0 },
			Location { group: 0, object: 0 },
		);
		let (ok, _) = fetch_answer(run_fetch(&h, range, GroupOrder::Ascending, true).await, version);
		assert_eq!(ok.properties.unknown, upstream.unknown, "{version}: FETCH_OK");

		let h = serve_track(version, info);
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		kio::wait(
			h.publisher
				.clone()
				.handle_stream(
					ietf::TrackStatus::ID,
					ietf::Body(track_status("room", true, version).into()),
					stream,
				)
				.unwrap(),
		)
		.await;
		let wire = h.log.writes.lock().unwrap().clone();
		let mut buf = Decoder::new(&wire, version.into());
		assert_eq!(buf.varint().unwrap(), ietf::TrackStatusOk::ID);
		let ok = ietf::TrackStatusOk::decode(&mut buf, version).unwrap();
		assert_eq!(ok.properties.unknown, upstream.unknown, "{version}: TRACK_STATUS_OK");
	}
}

/// Immutable Properties keep the bytes their publisher sealed.
#[kio::test]
async fn immutable_track_properties_keep_their_encoding() {
	// Sealed: OBJECT_DELIVERY_TIMEOUT = 42 and DYNAMIC_GROUPS = 1.
	let block = [0x0b, 4, 0x02, 42, 0x2e, 1];
	let upstream = crate::coding::decode_buf(&mut bytes::Bytes::copy_from_slice(&block), Version::Draft22, |r, v| {
		ietf::Properties::decode(r, v)
	})
	.unwrap();
	assert!(upstream.dynamic_groups);
	let info = track::Info {
		refresh: crate::track::Refresh::default().with_ratio(0),
		properties: Some(Arc::new(crate::model::object::TrackProperties {
			version: Version::Draft22,
			values: upstream.unknown.clone(),
		})),
		..track::Info::timed()
	};

	let mut h = serve_track(Version::Draft22, info.clone());
	run_live(&mut h, subscribe(Filter::NextObject, None)).await;
	// DYNAMIC_GROUPS stays sealed: restating it as mutable too would fail this decode.
	let ok = subscribe_ok(&h.log, Version::Draft22);
	assert!(ok.properties.dynamic_groups);
	assert_eq!(ok.properties.unknown, upstream.unknown);
	// Its key is delta-encoded against TIMESCALE now, but the sealed bytes are verbatim.
	assert_eq!(occurrences(&h.log, &block[1..]), 1);
}

/// The info a relay behind a moq-lite hop with the `ietf` extension, over a Kixel `link` or not,
/// learns of a track published with `info`.
async fn across_a_hop(info: track::Info, link: bool) -> track::Info {
	let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
	let _track = broadcast.broadcast().received_track("video", info).unwrap();
	let (downstream, _sessions) = crate::lite::ietf::test_hop(&upstream, "room", link, [true, true]).await;
	let broadcast = downstream.consume().request("room", None).await.unwrap();
	broadcast.track("video").unwrap().info().await.unwrap()
}

/// Draft 22 assigns 0x06 to SUBGROUP_DELIVERY_TIMEOUT, so a track property 0x06 crosses
/// that boundary as an object property does: dropped when mutable, refused when sealed.
/// Drafts 18 and 22 serialize alike, so across a relay hop only the track's carried
/// ingress draft says which meaning it has.
#[kio::test]
async fn track_property_0x06_does_not_cross_to_draft_22() {
	let upstream = |block: &[u8]| {
		let properties =
			crate::coding::decode_buf(&mut bytes::Bytes::copy_from_slice(block), Version::Draft18, |r, v| {
				ietf::Properties::decode(r, v)
			})
			.unwrap();
		track::Info {
			properties: Some(Arc::new(crate::model::object::TrackProperties {
				version: Version::Draft18,
				values: properties.unknown,
			})),
			..Default::default()
		}
	};
	let ids = |properties: ietf::Properties| properties.unknown.iter().map(|p| p.id).collect::<Vec<_>>();

	// 0x06 = 42, 0x3801 = "hi"
	let mut block = Vec::new();
	let mut w = Encoder::new(&mut block, Version::Draft18.into());
	w.varint(0x06).unwrap();
	w.varint(42).unwrap();
	w.varint(0x3801 - 0x06).unwrap();
	w.bytes(b"hi").unwrap();
	let sealed = upstream(&[0x0b, 2, 0x06, 42]);
	for hop in [None, Some(false), Some(true)] {
		let (mutable, sealed) = match hop {
			None => (upstream(&block), sealed.clone()),
			Some(link) => (
				across_a_hop(upstream(&block), link).await,
				across_a_hop(sealed.clone(), link).await,
			),
		};
		assert_eq!(mutable.ietf(), Some(Version::Draft18), "link={hop:?}");
		assert_eq!(
			ids(track_properties(&mutable, true, Version::Draft18, true).unwrap()),
			[0x06, 0x3801],
			"link={hop:?}"
		);
		assert_eq!(
			ids(track_properties(&mutable, true, Version::Draft22, true).unwrap()),
			[0x3801],
			"link={hop:?}"
		);

		assert!(
			track_properties(&sealed, true, Version::Draft18, true).is_ok(),
			"link={hop:?}"
		);
		assert!(
			matches!(
				track_properties(&sealed, true, Version::Draft22, true),
				Err(Error::Stream(StreamError::NotSupported))
			),
			"link={hop:?}"
		);
	}
}

/// LOC's TIMESCALE (0x08) is opaque on every draft, so it crosses between any two drafts
/// as sent, mutable or sealed, beside the ID_TIMESCALE (0x40B70) the egress restates.
#[test]
fn track_property_0x08_crosses_every_draft() {
	const DRAFTS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];
	let ids = |properties: &ietf::Properties| properties.unknown.iter().map(|p| p.id).collect::<Vec<_>>();
	for source in DRAFTS {
		let upstream = |block: &[u8]| {
			let properties = crate::coding::decode_buf(&mut bytes::Bytes::copy_from_slice(block), source, |r, v| {
				ietf::Properties::decode(r, v)
			})
			.unwrap();
			assert_eq!(properties.timescale, None, "{source}: 0x08 times nothing");
			track::Info {
				properties: Some(Arc::new(crate::model::object::TrackProperties {
					version: source,
					values: properties.unknown,
				})),
				..track::Info::timed()
			}
		};

		// 0x08 = 90000, 0x3801 = "hi"
		let mut block = Vec::new();
		let mut w = Encoder::new(&mut block, source.into());
		w.varint(0x08).unwrap();
		w.varint(90_000).unwrap();
		w.varint(0x3801 - 0x08).unwrap();
		w.bytes(b"hi").unwrap();
		let mutable = upstream(&block);
		let sealed = upstream(&[0x0b, 2, 0x08, 42]);
		for egress in DRAFTS {
			let label = format!("{source} -> {egress}");
			let properties = track_properties(&mutable, true, egress, true).unwrap();
			assert_eq!(ids(&properties), [0x08, 0x3801], "{label}");
			assert_eq!(properties.timescale, mutable.timescale, "{label}");
			assert!(track_properties(&sealed, true, egress, true).is_ok(), "{label}");
		}
	}
}

/// A range ending inside its group stops at its End Object, which draft 22 counts
/// inclusively and older drafts count as one past.
#[kio::test]
async fn a_standalone_fetch_stops_at_its_end_object() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 5, None);
		settle().await;

		let buf = standalone_fetch(
			&h,
			Location { group: 2, object: 0 },
			Location { group: 2, object: 1 },
			GroupOrder::Ascending,
		)
		.await;
		let (ok, objects) = fetch_answer(buf, version);
		if names_its_end(version) {
			assert_eq!(ok.end_location, end_location(version, 2, 0), "{version}");
		}
		assert!(!ok.end_of_track, "{version}");
		assert_eq!(objects, pairs([2])[..1].to_vec(), "{version}");
	}
}

/// A group holding no objects at or past the start is answered empty, on draft 22 with
/// an End Location covering the range asked for (section 9.11). The whole group covers
/// at least its start.
#[kio::test]
async fn a_standalone_fetch_past_the_last_object_is_empty() {
	for version in FETCH_DRAFTS {
		for (end, covered) in [(0, 2), (6, 5)] {
			let mut h = serve(version);
			publish_pairs(&mut h, 5, None);
			settle().await;

			let buf = standalone_fetch(
				&h,
				Location { group: 2, object: 2 },
				Location { group: 2, object: end },
				GroupOrder::Ascending,
			)
			.await;
			let (ok, objects) = fetch_answer(buf, version);
			assert_eq!(objects, Vec::new(), "{version} end={end}");
			if Filter::is_draft20(version) && names_its_end(version) {
				assert_eq!(
					ok.end_location,
					Location {
						group: 2,
						object: covered
					},
					"{version}"
				);
			}
		}
	}
}

/// How much a draft-22 publisher knows of Largest Object.
#[derive(Clone, Copy, Debug)]
enum Largest {
	/// The track is finished: its last object.
	Finished,
	/// A live feed: the newest object, here behind a newer group with no objects yet.
	Live,
	/// A relay's copy with no upstream subscription: unknown.
	Idle,
	/// An idle copy that learned a later end of track: still unknown.
	IdleEnded,
	/// An idle copy whose track ends after its newest group: that group's last object.
	IdleFinished,
	/// A live feed whose newest group was aborted mid-write: the last object before it.
	Aborted,
}

/// Groups 0 to 4 of two objects each, with Largest Object known as `largest` says.
fn publish_largest(h: &mut Serve, largest: Largest) -> Option<group::Producer> {
	publish_pairs(h, 5, None);
	match largest {
		Largest::Finished => {
			h.track.finish_shared().unwrap();
			None
		}
		Largest::Live => Some(h.track.create_empty(group::Info { start: 5 }).unwrap()),
		Largest::Idle => {
			h.track.set_idle();
			None
		}
		Largest::IdleEnded => {
			h.track.set_idle();
			h.track.finish_at(track::Position::group(10)).unwrap();
			None
		}
		Largest::IdleFinished => {
			h.track.set_idle();
			h.track.finish_shared().unwrap();
			None
		}
		Largest::Aborted => {
			let mut newer = h.track.create_empty(group::Info { start: 5 }).unwrap();
			newer
				.write_frame(Frame::new(newer.key_time(), b"5-0".to_vec()))
				.unwrap();
			newer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
			None
		}
	}
}

/// On draft 22, a start past Largest Object is refused INVALID_RANGE (section 9.11),
/// wherever the publisher knows it. Where it does not, it answers empty. A start beyond
/// the final group's last object still finds the track's end there.
#[kio::test]
async fn a_draft22_fetch_past_the_largest_object_is_refused() {
	let version = Version::Draft22;
	for largest in [
		Largest::Finished,
		Largest::Live,
		Largest::Idle,
		Largest::IdleEnded,
		Largest::IdleFinished,
		Largest::Aborted,
	] {
		for start in [2, 3] {
			let mut h = serve(version);
			let _newer = publish_largest(&mut h, largest);
			settle().await;

			let buf = standalone_fetch(
				&h,
				Location {
					group: 4,
					object: start,
				},
				Location { group: 4, object: 6 },
				GroupOrder::Ascending,
			)
			.await;
			match largest {
				Largest::Finished | Largest::Live | Largest::IdleFinished | Largest::Aborted => assert_eq!(
					fetch_refusal(buf, version),
					INVALID_RANGE,
					"{version} {largest:?} start={start}"
				),
				_ => {
					let (ok, objects) = fetch_answer(buf, version);
					assert_eq!(
						ok.end_location,
						Location { group: 4, object: 5 },
						"{version} {largest:?} start={start}"
					);
					assert_eq!(objects, Vec::new(), "{version} {largest:?} start={start}");
				}
			}
		}
	}
}

/// On a live feed whose newest group finished with no objects, Largest Object sits in the
/// group before it, so a draft-22 FETCH of the empty group starts past it.
#[kio::test]
async fn a_draft22_fetch_of_an_empty_newest_group_is_refused() {
	let version = Version::Draft22;
	let mut h = serve(version);
	publish_pairs(&mut h, 5, None);
	let empty = h.track.create_empty(group::Info { start: 5 }).unwrap();
	empty.finish().unwrap();
	settle().await;

	let buf = standalone_fetch(
		&h,
		Location { group: 5, object: 0 },
		Location { group: 5, object: 4 },
		GroupOrder::Ascending,
	)
	.await;
	assert_eq!(fetch_refusal(buf, version), INVALID_RANGE, "{version}");
}

/// On draft 22, an End Object past a finished group's last object is still the End
/// Location reported (section 10.14), even in the group holding Largest Object, unless
/// the track ends there.
#[kio::test]
async fn a_draft22_fetch_past_a_group_end_reports_the_requested_end() {
	let version = Version::Draft22;
	for (group, largest, reported) in [
		(2, Largest::Live, 7),
		(4, Largest::Live, 7),
		(4, Largest::Finished, 1),
		(4, Largest::Idle, 7),
		(4, Largest::IdleEnded, 7),
		(4, Largest::Aborted, 7),
	] {
		let mut h = serve(version);
		let _newer = publish_largest(&mut h, largest);
		settle().await;

		let buf = standalone_fetch(
			&h,
			Location { group, object: 0 },
			Location { group, object: 8 },
			GroupOrder::Ascending,
		)
		.await;
		let (ok, objects) = fetch_answer(buf, version);
		assert_eq!(
			ok.end_location,
			Location {
				group,
				object: reported
			},
			"{version} group {group} {largest:?}"
		);
		assert_eq!(ok.end_of_track, matches!(largest, Largest::Finished), "{version}");
		assert_eq!(objects, pairs([group]), "{version}");
	}
}

/// A track whose cache only ever answered a fetch has no live feed, so its newest
/// object is not Largest Object: a draft-22 FETCH past it echoes the requested end.
#[kio::test]
async fn a_draft22_fetch_of_a_fetch_only_cache_is_not_capped() {
	let version = Version::Draft22;
	let h = serve(version);
	let request = h._broadcast.broadcast().reserve_track("cam").unwrap();
	let dynamic = request.requests();
	let fetching = request.consume().fetch_group(4, None);
	let mut fetched = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(None)
		.unwrap()
		.expect("a fresh group");
	for object in 0..2 {
		fetched
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(fetched.start),
				format!("4-{object}").into_bytes(),
			))
			.unwrap();
	}
	fetched.finish().unwrap();
	fetching.await.unwrap();

	let fetch_type = fetch_range(
		version,
		"cam",
		Location { group: 4, object: 2 },
		Location { group: 4, object: 6 },
	);
	let buf = run_fetch(&h, fetch_type, GroupOrder::Ascending, true).await;
	let (ok, objects) = fetch_answer(buf, version);
	assert_eq!(ok.end_location, Location { group: 4, object: 5 }, "{version}");
	assert!(!ok.end_of_track, "{version}");
	assert_eq!(objects, Vec::new(), "{version}");
}

/// The last group of a finished track ends the response at its last object, with End
/// of Track set.
#[kio::test]
async fn a_standalone_fetch_of_the_last_group_reports_the_end_of_track() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 5, None);
		h.track.finish_shared().unwrap();
		settle().await;

		let buf = standalone_fetch(
			&h,
			Location { group: 4, object: 1 },
			Location { group: 4, object: 0 },
			GroupOrder::Any,
		)
		.await;
		let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
		if names_its_end(version) {
			let end = match Filter::is_draft20(version) {
				true => end_location(version, 4, 1),
				false => Location { group: 4, object: 0 },
			};
			assert_eq!(ok.end_location, end, "{version}");
			assert!(ok.end_of_track, "{version}");
		} else {
			assert_eq!(tail, Some(true), "{version}: End of Track ends the fetch stream");
		}
		assert_eq!(objects, pairs([4])[1..].to_vec(), "{version}");
	}
}

/// A bounded range ending at the last object still reports the track's end; a
/// shorter prefix must not claim that the track ends there.
#[kio::test]
async fn a_fetch_ending_at_the_final_object_reports_the_end_of_track() {
	for version in FETCH_DRAFTS {
		for end in [1, 2] {
			let mut h = serve(version);
			publish_pairs(&mut h, 5, None);
			h.track.finish_shared().unwrap();
			settle().await;

			let buf = standalone_fetch(
				&h,
				Location { group: 4, object: 0 },
				Location { group: 4, object: end },
				GroupOrder::Ascending,
			)
			.await;
			let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
			if names_its_end(version) {
				assert_eq!(ok.end_location, end_location(version, 4, end - 1), "{version}");
				assert_eq!(ok.end_of_track, end == 2, "{version}: exclusive end {end}");
			} else {
				assert_eq!(
					tail == Some(true),
					end == 2,
					"{version}: exclusive end {end}, tail {tail:?}"
				);
			}
			assert_eq!(objects, pairs([4])[..end as usize].to_vec(), "{version}");
		}
	}
}

/// A draft-22 filter bounded by Largest Object resolves against it, starting past it only
/// for Next Object. An idle copy resolves from its upstream report, and refuses
/// a relative filter when it has not learned that report.
#[kio::test]
async fn a_draft22_fetch_relative_to_largest_object_resolves_against_it() {
	for version in [Version::Draft22, Version::Draft23] {
		for (filter, groups) in [
			(Filter::Unfiltered, Some(vec![0, 1, 2])),
			(Filter::Relative(1), Some(vec![2])),
			(Filter::NextObject, None),
			(Filter::Relative(2), Some(vec![1, 2])),
			(
				Filter::Absolute {
					start: Location { group: 2, object: 0 },
					end: None,
				},
				Some(vec![2]),
			),
		] {
			for (idle, reported) in [(false, false), (true, false), (true, true)] {
				let mut h = serve(version);
				publish_pairs(&mut h, 3, None);
				if idle {
					h.track.set_idle();
					if reported {
						h.track.report_object(2, 1);
					}
				}
				settle().await;

				let fetch_type = FetchType::Filtered {
					namespace: crate::Path::from_static("room"),
					track: "video".into(),
					filter,
				};
				let buf = run_fetch(&h, fetch_type, GroupOrder::Ascending, true).await;
				match (&groups, idle && !reported) {
					(_, true) => assert_eq!(fetch_refusal(buf, version), 0x3, "{version}: {filter:?}"),
					(None, false) => {
						assert_eq!(fetch_refusal(buf, version), INVALID_RANGE, "{version}: {filter:?}")
					}
					(Some(_), false) if filter == Filter::Relative(2) => {
						assert_eq!(fetch_refusal(buf, version), 0x3, "{version}: {filter:?}");
					}
					(Some(groups), false) => {
						let (ok, objects) = fetch_answer(buf, version);
						assert_eq!(
							ok.end_location,
							Location { group: 2, object: 1 },
							"{version}: {filter:?}"
						);
						assert!(!ok.end_of_track, "{version}: {filter:?}");
						assert_eq!(objects, pairs(groups.clone()), "{version}: {filter:?}");
					}
				}
			}
		}
	}
}

#[kio::test]
async fn an_implicit_largest_fetch_caps_the_open_group() {
	for version in [Version::Draft20, Version::Draft22, Version::Draft23] {
		for filter in [
			Filter::Relative(1),
			Filter::Absolute {
				start: Location { group: 0, object: 0 },
				end: None,
			},
			Filter::Unfiltered,
		] {
			// Track properties can survive a lite-07 hop. The properties and the wire
			// used by the immediate upstream are independent.
			for (received, upstream, forwarded_properties) in [
				(false, false, false),
				(true, false, false),
				(true, false, true),
				(true, true, false),
			] {
				let mut info = track::Info::timed();
				if forwarded_properties {
					info.properties = Some(std::sync::Arc::new(crate::model::object::TrackProperties {
						version: Version::Draft22,
						values: Vec::new(),
					}));
				}
				assert_eq!(info.ietf().is_some(), forwarded_properties);
				let h = serve_track(version, info);
				if upstream {
					h.track.received_moq_transport();
				} else if received {
					h.track.received();
				}
				let mut live = h.track.create_empty(0u64.into()).unwrap();
				for payload in [b"0-0", b"0-1"] {
					live.write_frame(Frame::new(live.key_time(), payload.as_slice()))
						.unwrap();
				}
				settle().await;

				let buf = run_fetch(&h, largest_fetch(filter), GroupOrder::Ascending, true).await;
				if upstream {
					assert_eq!(
						fetch_refusal(buf, version),
						request::NOT_SUPPORTED,
						"{version}: {filter:?}"
					);
					continue;
				}
				let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
				let largest = Location { group: 0, object: 1 };
				if names_its_end(version) {
					assert_eq!(ok.end_location, largest, "{version}: {filter:?}");
				} else {
					assert_eq!(ok.largest, Some(largest), "{version}: {filter:?}");
				}
				assert!(!ok.end_of_track, "{version}: {filter:?}");
				assert_eq!(tail, None, "{version}: {filter:?}");
				assert_eq!(objects, pairs([0]), "{version}: {filter:?}");
			}
		}
	}
}

/// A moq-transport upstream's Largest Object can move past a finished group this copy holds
/// without saying so, so an implicit Largest FETCH is refused until the track ends there.
#[kio::test]
async fn an_implicit_largest_fetch_of_a_moq_transport_copy_needs_its_end() {
	for version in [Version::Draft20, Version::Draft22, Version::Draft23] {
		for ended in [false, true] {
			let h = serve_track(version, track::Info::timed());
			h.track.received_moq_transport();
			let mut group = h.track.create_empty(0u64.into()).unwrap();
			for payload in [b"0-0", b"0-1"] {
				group
					.write_frame(Frame::new(group.key_time(), payload.as_slice()))
					.unwrap();
			}
			group.finish().unwrap();
			if ended {
				h.track.finish_shared().unwrap();
			}
			settle().await;

			let buf = run_fetch(&h, largest_fetch(Filter::Relative(1)), GroupOrder::Ascending, true).await;
			if !ended {
				assert_eq!(fetch_refusal(buf, version), request::NOT_SUPPORTED, "{version}");
				continue;
			}
			let (ok, objects, _) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
			assert_eq!(objects, pairs([0]), "{version}");
			assert!(ok.end_of_track || !names_its_end(version), "{version}");
		}
	}
}

#[kio::test]
async fn a_draft23_live_fetch_uses_the_settled_largest_object() {
	let version = Version::Draft23;
	let h = serve(version);
	let mut live = h.track.create_empty(0u64.into()).unwrap();
	for payload in [b"0-0", b"0-1"] {
		live.write_frame(Frame::new(live.key_time(), payload.as_slice()))
			.unwrap();
	}
	let track = h.track.consume();
	let whole = Location { group: 0, object: 0 };
	let range = FetchRange {
		start: whole,
		end: whole,
	};
	let mut prepare = PrepareFetch::new(&track, range, Some(Filter::Relative(1)), false, 0, false);
	let prepared = kio::wait(|waiter| prepare.poll(waiter, &track)).await.unwrap();

	live.write_frame(Frame::new(live.key_time(), b"0-2".as_slice()))
		.unwrap();
	assert_eq!(fetch_largest(&track, false), Some(Location { group: 0, object: 2 }));

	let session = h.publisher.session.clone();
	let stream = Stream::open(&session, version).await.unwrap();
	let mut fetch = FetchOpen {
		publisher: h.publisher.clone(),
		stream,
		request_id: FETCH_ID,
		priority: 0,
		properties_wanted: true,
		descending: false,
		finished: false,
		messages: super::super::request_stream::Messages::new(session.clone()),
		state: FetchState::Done,
	};
	let gate = crate::auth::Gate::new(
		h.publisher.auth.clone(),
		crate::Path::from_static("room"),
		crate::auth::Direction::Publish,
	);
	let ranking = Ranking {
		queue: h.publisher.priority.clone(),
		group: session.send_group(crate::priority::group(0, 0)),
		request_id: FETCH_ID,
		priority: kio::Producer::new(0).consume(),
		publisher: 0,
		order: Order::Descending,
	};
	fetch
		.answer(Admitted::new(gate, None, ranking), track, prepared, false, false)
		.unwrap();
	let mut fetch = FetchServe::Open(fetch);
	kio::wait(|waiter| fetch.poll(waiter)).await.unwrap();
	let buf = bytes::Bytes::from(h.log.writes.lock().unwrap().clone());
	let (ok, objects, tail) = fetch_answer_tail(buf, version, GroupOrder::Ascending);
	assert_eq!(ok.largest, Some(Location { group: 0, object: 1 }));
	assert_eq!(objects, pairs([0]));
	assert_eq!(tail, None);
}

#[kio::test]
async fn a_live_fetch_waits_for_the_reported_largest_object() {
	let h = serve(Version::Draft23);
	let mut live = h.track.create_empty(0u64.into()).unwrap();
	h.track.report_object(0, 1);
	let group = live.consume();
	let track = h.track.consume();
	let whole = Location { group: 0, object: 0 };
	let range = FetchRange {
		start: whole,
		end: whole,
	};
	let waiter = kio::Waiter::noop();
	assert!(poll_settle(&waiter, &track, &range, &group, false, true).is_pending());
	live.write_frame(Frame::new(live.key_time(), b"0-0".as_slice()))
		.unwrap();
	assert!(poll_settle(&waiter, &track, &range, &group, false, true).is_pending());
	live.write_frame(Frame::new(live.key_time(), b"0-1".as_slice()))
		.unwrap();
	assert!(matches!(
		poll_settle(&waiter, &track, &range, &group, false, true),
		Poll::Ready(Ok(FetchSettle::Capped(2)))
	));
}

#[kio::test]
async fn an_implicit_largest_fetch_respects_the_lite_report() {
	let version = Version::Draft23;
	let h = serve_track(version, track::Info::timed().with_timescale(crate::Timescale::MILLI));
	h.track.received();
	let mut group = h.track.create_empty(0u64.into()).unwrap();
	// A timestamp ID can already exceed the reported ordinal while its frame is missing.
	let timestamp = crate::Timestamp::from_millis(100).unwrap();
	group.write_frame(Frame::new(timestamp, b"first".as_slice())).unwrap();
	let track = h.track.consume();
	let start = Location { group: 0, object: 0 };
	let range = FetchRange { start, end: start };
	let filter = Some(Filter::Relative(1));
	let mut fetch = PrepareFetch::new(&track, range, filter, false, 0, false);
	h.track.report_largest(track::Position { group: 0, frame: 1 }, false);
	let waiter = kio::Waiter::noop();
	assert!(fetch.poll(&waiter, &track).is_pending());
	group.write_frame(Frame::new(timestamp, b"second".as_slice())).unwrap();
	assert!(matches!(
		fetch.poll(&waiter, &track),
		Poll::Ready(Ok(PreparedFetch {
			settled: FetchSettle::Capped(102),
			..
		}))
	));

	h.track.report_largest(track::Position::group(1), false);
	let mut fetch = PrepareFetch::new(&track, range, filter, false, 0, false);
	assert!(matches!(
		fetch.poll(&waiter, &track),
		Poll::Ready(Err((Error::Stream(StreamError::NotSupported), _)))
	));

	group.finish().unwrap();
	h.track.create_empty(1u64.into()).unwrap().finish().unwrap();
	let mut fetch = PrepareFetch::new(&track, range, filter, false, 0, false);
	assert!(matches!(
		fetch.poll(&waiter, &track),
		Poll::Ready(Ok(PreparedFetch {
			settled: FetchSettle::Finished(102),
			..
		}))
	));
}

/// A newer group reported empty proves nothing about the groups before it: one still in
/// flight upstream may hold the source's Largest Object.
#[kio::test]
async fn an_implicit_largest_fetch_needs_every_newer_group_proven_empty() {
	let h = serve(Version::Draft23);
	h.track.received();
	let mut group = h.track.create_empty(0u64.into()).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"0-0".as_slice()))
		.unwrap();
	group.finish().unwrap();
	// Group 3 arrives whole and empty before groups 1 and 2.
	h.track.report_largest(track::Position::group(3), true);
	h.track.create_empty(3u64.into()).unwrap().finish().unwrap();
	let track = h.track.consume();
	let start = Location { group: 0, object: 0 };
	let range = FetchRange { start, end: start };
	let filter = Some(Filter::Relative(1));
	let waiter = kio::Waiter::noop();
	let refused = |track: &track::Consumer| {
		let mut fetch = PrepareFetch::new(track, range, filter, false, 0, false);
		matches!(
			fetch.poll(&waiter, track),
			Poll::Ready(Err((Error::Stream(StreamError::NotSupported), _)))
		)
	};
	assert!(refused(&track), "groups 1 and 2 are unknown");

	h.track.create_empty(1u64.into()).unwrap().finish().unwrap();
	assert!(refused(&track), "group 2 is unknown");

	h.track.skip_groups(2..3);
	let mut fetch = PrepareFetch::new(&track, range, filter, false, 0, false);
	assert!(matches!(
		fetch.poll(&waiter, &track),
		Poll::Ready(Ok(PreparedFetch {
			settled: FetchSettle::Finished(1),
			..
		}))
	));
}

#[kio::test]
async fn a_joining_fetch_waits_until_its_saved_boundary() {
	let h = serve(Version::Draft18);
	let mut live = h.track.create_empty(0u64.into()).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"0-0".as_slice()))
		.unwrap();
	let group = live.consume();
	let track = h.track.consume();
	let range = FetchRange {
		start: Location { group: 0, object: 0 },
		end: Location { group: 0, object: 2 },
	};
	let waiter = kio::Waiter::noop();
	assert!(poll_settle(&waiter, &track, &range, &group, true, false).is_pending());
	live.write_frame(Frame::new(live.key_time(), b"0-1".as_slice()))
		.unwrap();
	assert!(matches!(
		poll_settle(&waiter, &track, &range, &group, true, false),
		Poll::Ready(Ok(FetchSettle::Bounded(2)))
	));
}

/// Wider requests are refused before FETCH_OK, even if their end is past the track.
#[kio::test]
async fn a_standalone_fetch_spanning_several_groups_is_refused() {
	for version in FETCH_DRAFTS {
		for order in [GroupOrder::Ascending, GroupOrder::Descending] {
			let mut h = serve(version);
			publish_pairs(&mut h, 5, Some(2));
			settle().await;
			for end in [3, 9] {
				let buf = standalone_fetch(
					&h,
					Location { group: 0, object: 1 },
					Location { group: end, object: 0 },
					order,
				)
				.await;
				assert_eq!(fetch_refusal(buf, version), 0x3, "{version} {order:?}");
				assert!(h.log.resets().is_empty());
			}
		}
	}
}

/// A FETCH of the live group is refused unless it ends at or below the group's live
/// edge, which is answered at once and never claims the track ends.
#[kio::test]
async fn a_standalone_fetch_of_the_live_group_ends_below_its_edge() {
	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 4, None);
		let mut live = h.track.create_empty(group::Info { start: 4 }).unwrap();
		for object in 0..2 {
			live.write_frame(Frame::new(live.key_time(), format!("4-{object}").into_bytes()))
				.unwrap();
		}
		settle().await;

		let whole = Location { group: 4, object: 0 };
		let buf = standalone_fetch(&h, whole, whole, GroupOrder::Ascending).await;
		assert_eq!(fetch_refusal(buf, version), request::NOT_SUPPORTED, "{version}");
		let past = Location { group: 4, object: 3 };
		let buf = standalone_fetch(&h, whole, past, GroupOrder::Ascending).await;
		assert_eq!(fetch_refusal(buf, version), request::NOT_SUPPORTED, "{version}");

		let edge = Location { group: 4, object: 2 };
		let buf = standalone_fetch(&h, whole, edge, GroupOrder::Ascending).await;
		let (ok, objects) = fetch_answer(buf, version);
		if names_its_end(version) {
			assert_eq!(
				ok.end_location,
				if Filter::is_draft20(version) {
					Location { group: 4, object: 1 }
				} else {
					edge
				},
				"{version}"
			);
		} else {
			// Draft-23 has no End Location: the range reaches the Largest Object, which it names.
			assert_eq!(ok.largest, Some(Location { group: 4, object: 1 }), "{version}");
		}
		assert!(!ok.end_of_track, "{version}");
		assert_eq!(objects, pairs([4]), "{version}");

		if names_its_end(version) && Filter::is_draft20(version) {
			let bound = Location { group: 4, object: 1 };
			let buf = standalone_fetch(&h, whole, bound, GroupOrder::Ascending).await;
			let (ok, objects) = fetch_answer(buf, version);
			assert_eq!(ok.end_location, whole, "{version}: Object IDs end inclusively");
			assert_eq!(objects, pairs([4])[..1], "{version}");
		}
	}
}

/// An older group still arriving is not the live edge: a FETCH of it whole waits for
/// its end, then answers.
#[kio::test]
async fn a_standalone_fetch_waits_for_an_older_group_to_finish() {
	for (version, implicit_end) in FETCH_DRAFTS
		.into_iter()
		.map(|version| (version, false))
		.chain([Version::Draft20, Version::Draft22, Version::Draft23].map(|version| (version, true)))
	{
		let mut h = serve(version);
		publish_pairs(&mut h, 4, None);
		let mut older = h.track.create_empty(group::Info { start: 4 }).unwrap();
		older
			.write_frame(Frame::new(older.key_time(), b"4-0".to_vec()))
			.unwrap();
		let mut newer = h.track.create_empty(group::Info { start: 5 }).unwrap();
		if !implicit_end {
			newer
				.write_frame(Frame::new(newer.key_time(), b"5-0".to_vec()))
				.unwrap();
		}
		settle().await;

		let whole = Location { group: 4, object: 0 };
		let request = match implicit_end {
			true => largest_fetch(Filter::Relative(1)),
			false => fetch_range(version, "video", whole, whole),
		};
		let fetch = run_fetch(&h, request, GroupOrder::Ascending, true);
		let finish = async {
			settle().await;
			older
				.write_frame(Frame::new(older.key_time(), b"4-1".to_vec()))
				.unwrap();
			older.finish().unwrap();
		};
		let (buf, ()) = futures::join!(fetch, finish);
		let (ok, objects) = fetch_answer(buf, version);
		if names_its_end(version) {
			assert_eq!(
				ok.end_location,
				if Filter::is_draft20(version) {
					Location { group: 4, object: 1 }
				} else {
					whole
				},
				"{version}"
			);
		}
		assert!(!ok.end_of_track, "{version}");
		assert_eq!(objects, pairs([4]), "{version}");
	}
}

/// Read a REQUEST_ERROR off a refused FETCH, as its code.
fn fetch_refusal(wire: bytes::Bytes, version: Version) -> u64 {
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID);
	let code = ietf::RequestError::decode(&mut buf, version).unwrap().error_code;
	assert!(buf.is_empty(), "{version}: a refusal opens no fetch stream");
	code
}

/// A FETCH past a headless timed copy's estimated last Object ID, in that group, is refused
/// as unsupported on every draft: the true last ID may lie past the estimate, so neither
/// INVALID_RANGE nor an end at the estimate holds. A group past every held one is still
/// refused as missing.
#[kio::test]
async fn a_fetch_past_an_estimated_largest_object_is_unsupported() {
	const NOT_SUPPORTED: u64 = 0x3;
	let cases = [(0, NOT_SUPPORTED), (1, DOES_NOT_EXIST)];
	for (version, (group_id, expected)) in FETCH_DRAFTS.into_iter().flat_map(|v| cases.map(|c| (v, c))) {
		let h = serve(version);
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group.start_at(1).unwrap();
		// Offsets 5, 10, 10: Object IDs 5, 10, 11, estimated as 10 without frame 0.
		for ms in [5, 10, 10] {
			group
				.write_frame(Frame::new(crate::Timestamp::from_millis(ms).unwrap(), b"x".to_vec()))
				.unwrap();
		}
		group.finish().unwrap();
		settle().await;

		let buf = standalone_fetch(
			&h,
			Location {
				group: group_id,
				object: 11,
			},
			Location {
				group: group_id,
				object: 12,
			},
			GroupOrder::Ascending,
		)
		.await;
		assert_eq!(fetch_refusal(buf, version), expected, "{version} group {group_id}");
	}
}

/// A group that does not exist, below the newest one or past it, is refused.
#[kio::test]
async fn a_standalone_fetch_of_a_missing_group_is_refused() {
	for version in FETCH_DRAFTS {
		for missing in [2, 5] {
			let mut h = serve(version);
			publish_pairs(&mut h, 4, Some(2));
			settle().await;

			let buf = standalone_fetch(
				&h,
				Location {
					group: missing,
					object: 0,
				},
				Location {
					group: missing,
					object: 0,
				},
				GroupOrder::Ascending,
			)
			.await;
			assert_eq!(
				fetch_refusal(buf, version),
				DOES_NOT_EXIST,
				"{version}: group {missing}"
			);
		}
	}
}

/// A standalone FETCH outside what the peer may subscribe to is refused before it
/// reaches the origin, and one whose grant narrows while its group loads is refused too.
#[kio::test]
async fn a_standalone_fetch_outside_the_grant_is_refused() {
	let unauthorized = |version| {
		crate::ietf::error::request::to_code(
			&Error::Stream(StreamError::Unauthorized),
			crate::ietf::error::request::Kind::Fetch,
			version,
		)
	};
	let nothing = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = Default::default();
		grant.subscribe = Default::default();
		grant.expires = None;
		grant
	};
	let location = Location { group: 0, object: 0 };

	for version in FETCH_DRAFTS {
		let mut h = serve(version);
		publish_pairs(&mut h, 1, None);
		settle().await;
		let auth = crate::auth::Link::new(false);
		auth.handle().authorize(&nothing);
		h.publisher = h.publisher.clone().with_auth(auth);

		let buf = standalone_fetch(&h, location, location, GroupOrder::Ascending).await;
		assert_eq!(
			fetch_refusal(buf, version),
			unauthorized(version),
			"{version}: denied up front"
		);
	}

	for version in FETCH_DRAFTS {
		// The group is still being written, so the fetch waits on it when the grant narrows.
		let h = serve(version);
		let _group = h.track.clone().create_empty(group::Info { start: 0 }).unwrap();
		settle().await;
		let auth = crate::auth::Link::new(false);
		let mut h = h;
		h.publisher = h.publisher.clone().with_auth(auth.clone());

		let mut fetch = std::pin::pin!(standalone_fetch(
			&h,
			location,
			Location { group: 0, object: 1 },
			GroupOrder::Ascending
		));
		assert!(
			futures::poll!(fetch.as_mut()).is_pending(),
			"{version}: served an unwritten group"
		);
		auth.handle().authorize(&nothing);
		let buf = kio::clock::timeout(std::time::Duration::from_secs(1), fetch)
			.await
			.unwrap_or_else(|_| panic!("{version}: still loading after the grant narrowed"));
		assert_eq!(
			fetch_refusal(buf, version),
			unauthorized(version),
			"{version}: narrowed mid-load"
		);
	}
}

/// A grant that narrows while a standalone FETCH waits on stream credit for its response
/// stops it there: nothing it no longer may send reaches the wire.
#[kio::test]
async fn a_standalone_fetch_narrowed_while_responding_stops() {
	for version in FETCH_DRAFTS {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"0-0".to_vec()))
			.unwrap();
		group.finish().unwrap();
		settle().await;

		// Request streams flow, but no uni stream credit is ever granted.
		let bi = kio::Producer::new(true);
		let credit = kio::Producer::new(false);
		let session = SinkSession::gated_bi(bi.consume()).with_open_uni_gate(credit.consume());
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let auth = crate::auth::Link::new(false);
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		)
		.with_auth(auth.clone());

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mark = session.log.writes.lock().unwrap().len();
		let location = Location { group: 0, object: 0 };
		let mut fetch = std::pin::pin!(publisher.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::Standalone {
					namespace: crate::Path::from_static("room"),
					track: "video".into(),
					start: location,
					end: Location { group: 0, object: 1 },
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		));
		// Driven until FETCH_OK is out, so the fetch is parked on uni stream credit.
		for _ in 0..100 {
			assert!(
				futures::poll!(fetch.as_mut()).is_pending(),
				"{version}: never waited on credit"
			);
			if session.log.writes.lock().unwrap().len() > mark {
				break;
			}
			kio::clock::sim::yield_now().await;
		}
		assert!(
			session.log.writes.lock().unwrap().len() > mark,
			"{version}: FETCH_OK never went out"
		);

		auth.handle().authorize(&{
			let mut grant = crate::auth::Grant::default();
			grant.publish = Default::default();
			grant.subscribe = Default::default();
			grant.expires = None;
			grant
		});
		let res = kio::clock::timeout(std::time::Duration::from_secs(1), fetch)
			.await
			.unwrap_or_else(|_| panic!("{version}: still responding after the grant narrowed"));
		assert!(
			matches!(res, Err(Error::Stream(StreamError::Unauthorized))),
			"{version}: {res:?}"
		);
		drop(credit);
	}
}

/// A joining FETCH answers from its subscription's cache, which outlives the
/// subscription, so it holds its own gate: one parked on stream credit when the grant
/// narrows stops there, and nothing reaches the wire once credit returns.
#[kio::test]
async fn a_joining_fetch_narrowed_while_responding_stops() {
	const PAYLOAD: &[u8] = b"joined-prefix";

	let version = Version::Draft18;
	for fetch_type in [
		FetchType::RelativeJoining {
			subscriber_request_id: RequestId(REQUEST_ID),
			group_offset: 0,
		},
		FetchType::AbsoluteJoining {
			subscriber_request_id: RequestId(REQUEST_ID),
			group_id: 0,
		},
	] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), PAYLOAD.to_vec()))
			.unwrap();
		settle().await;

		// Request streams flow, but no uni stream credit is granted until the end.
		let bi = kio::Producer::new(true);
		let credit = kio::Producer::new(false);
		let session = SinkSession::gated_bi(bi.consume()).with_open_uni_gate(credit.consume());
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let auth = crate::auth::Link::new(false);
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		)
		.with_auth(auth.clone());

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut subscription = std::pin::pin!(
			publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
		);
		let joined = publisher.joins.wait(|joins| match joins.get(&RequestId(REQUEST_ID)) {
			Some(Some(_)) => Poll::Ready(()),
			_ => Poll::Pending,
		});
		match futures::future::select(std::pin::pin!(joined), subscription.as_mut()).await {
			futures::future::Either::Left(_) => {}
			futures::future::Either::Right((res, _)) => panic!("{version}: subscription ended: {res:?}"),
		}

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mark = session.log.writes.lock().unwrap().len();
		let mut fetch = std::pin::pin!(publisher.clone().run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		));
		// Driven until FETCH_OK is out, so the fetch is parked on uni stream credit.
		for _ in 0..100 {
			assert!(
				futures::poll!(fetch.as_mut()).is_pending(),
				"{version}: never waited on credit"
			);
			if session.log.writes.lock().unwrap().len() > mark {
				break;
			}
			kio::clock::sim::yield_now().await;
		}
		assert!(
			session.log.writes.lock().unwrap().len() > mark,
			"{version}: FETCH_OK never went out"
		);

		auth.handle().authorize(&{
			let mut grant = crate::auth::Grant::default();
			grant.publish = Default::default();
			grant.subscribe = Default::default();
			grant.expires = None;
			grant
		});
		let res = kio::clock::timeout(std::time::Duration::from_secs(1), fetch)
			.await
			.unwrap_or_else(|_| panic!("{version}: still responding after the grant narrowed"));
		assert!(
			matches!(res, Err(Error::Stream(StreamError::Unauthorized))),
			"{version}: {res:?}"
		);

		{
			let Ok(mut open) = credit.write() else {
				panic!("credit gate closed");
			};
			*open = true;
		}
		let _ = futures::poll!(subscription.as_mut());
		settle().await;
		assert_eq!(
			occurrences(&session.log, PAYLOAD),
			0,
			"{version}: revoked media reached the wire"
		);
	}
}

/// How a joining FETCH's subscription ends while the answer, past FETCH_OK, waits on
/// stream credit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum JoinEnd {
	/// The subscription ends, and the session grant still covers the fetch.
	Ended,
	/// A token-authorized subscription ends, and its token is still granted.
	TokenEnded,
	/// The token's grant stops covering the track while its subscription still serves.
	Narrowed,
	/// The token is revoked after its subscription ended.
	RevokedAfter,
}

/// Past FETCH_OK, a joining FETCH finishes its head on its own authority: the subscription
/// ending leaves it to finish, but the token that authorized the subscription still ends
/// it, before or after the subscription has.
#[kio::test]
async fn a_joining_fetch_outlives_its_subscription_but_not_its_token() {
	const PAYLOAD: &[u8] = b"joined-prefix";
	let version = Version::Draft18;
	for end in [
		JoinEnd::Ended,
		JoinEnd::TokenEnded,
		JoinEnd::Narrowed,
		JoinEnd::RevokedAfter,
	] {
		let token = end != JoinEnd::Ended;
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), PAYLOAD.to_vec()))
			.unwrap();
		settle().await;

		let bi = kio::Producer::new(true);
		let credit = kio::Producer::new(false);
		let session = SinkSession::gated_bi(bi.consume()).with_open_uni_gate(credit.consume());
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let auth = crate::auth::Link::new(false);
		let mut requests = auth.handle().requests();
		// A limit of nothing, so only the token admits the subscription.
		auth.handle().authorize(&match token {
			true => crate::auth::Grant::default(),
			false => crate::auth::Grant::all(),
		});
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		)
		.with_auth(auth.clone());

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut msg = token_subscribe();
		if !token {
			msg.authorization_token = None;
		}
		let mut subscription = Box::pin(publisher.clone().run_subscribe_stream(stream, msg));
		let mut enforced = if token {
			let accepted = async { requests.next().await.expect("a request") };
			let request = match futures::future::select(std::pin::pin!(accepted), subscription.as_mut()).await {
				futures::future::Either::Left((request, _)) => request,
				futures::future::Either::Right((res, _)) => panic!("{version}: subscription ended: {res:?}"),
			};
			Some(request.accept(crate::auth::Grant::all()))
		} else {
			None
		};

		let joined = publisher.joins.wait(|joins| match joins.get(&RequestId(REQUEST_ID)) {
			Some(Some(_)) => Poll::Ready(()),
			_ => Poll::Pending,
		});
		match futures::future::select(std::pin::pin!(joined), subscription.as_mut()).await {
			futures::future::Either::Left(_) => {}
			futures::future::Either::Right((res, _)) => panic!("{version}: subscription ended: {res:?}"),
		}

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mark = session.log.writes.lock().unwrap().len();
		let mut fetch = std::pin::pin!(publisher.clone().run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: RequestId(REQUEST_ID),
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		));
		for _ in 0..100 {
			assert!(
				futures::poll!(fetch.as_mut()).is_pending(),
				"{version}: never waited on credit"
			);
			if session.log.writes.lock().unwrap().len() > mark {
				break;
			}
			kio::clock::sim::yield_now().await;
		}
		assert!(
			session.log.writes.lock().unwrap().len() > mark,
			"{version}: FETCH_OK never went out"
		);

		let mut subscription = Some(subscription);
		if end == JoinEnd::Narrowed {
			enforced
				.as_ref()
				.expect("a token")
				.update(crate::auth::Grant::default());
		} else {
			subscription = None;
			for _ in 0..10 {
				assert!(
					futures::poll!(fetch.as_mut()).is_pending(),
					"{version} {end:?}: the fetch ended with its subscription"
				);
				kio::clock::sim::yield_now().await;
			}
			if end == JoinEnd::RevokedAfter {
				let enforced = enforced.take().expect("a token");
				enforced.revoke(crate::SessionError::Unauthorized, "revoked");
			}
		}

		{
			let Ok(mut open) = credit.write() else {
				panic!("credit gate closed");
			};
			*open = true;
		}
		let res = kio::clock::timeout(std::time::Duration::from_secs(1), fetch)
			.await
			.unwrap_or_else(|_| panic!("{version} {end:?}: the fetch never ended"));
		let finished = matches!(end, JoinEnd::Ended | JoinEnd::TokenEnded);
		match finished {
			true => assert!(res.is_ok(), "{version} {end:?}: {res:?}"),
			// The token's own refusal, as the subscription reports it: the acceptor's code for a
			// revocation, and no longer granted for a narrowing.
			false => assert!(
				matches!(
					res,
					Err(Error::Stream(StreamError::Unauthorized) | Error::Session(crate::SessionError::Unauthorized))
				),
				"{version} {end:?}: {res:?}"
			),
		}
		if let Some(subscription) = subscription {
			let _ = kio::clock::timeout(std::time::Duration::from_secs(1), subscription)
				.await
				.unwrap_or_else(|_| panic!("{version}: the revoked subscription kept serving"));
		}
		assert_eq!(
			occurrences(&session.log, PAYLOAD),
			usize::from(finished),
			"{version} {end:?}: the head on the wire"
		);
		drop(enforced);
	}
}

/// Where a token subscription is parked when its grant ends.
#[derive(Clone, Copy, Debug)]
enum Parked {
	/// Resolving a broadcast whose route never answers.
	Resolving,
	/// Writing SUBSCRIBE_OK to a peer that grants no flow control.
	Acking,
	/// Writing the END_OF_TRACK marker without stream credit.
	Ending,
}

/// A token subscription's grant ending ends it at every await, setup and teardown
/// included, not only while it serves: what it holds upstream is released first, and the
/// peer is then told as far as it got, refused before SUBSCRIBE_OK and done after it.
#[kio::test]
async fn a_revoked_token_ends_a_subscription_wherever_it_waits() {
	for version in ALL_VERSIONS {
		for parked in [Parked::Resolving, Parked::Acking, Parked::Ending] {
			revoked_while(version, parked).await;
		}
	}
}

async fn revoked_while(version: Version, parked: Parked) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let (claim, published) = match parked {
		Parked::Resolving => (
			Some(origin.forward("room", crate::origin::RouteInfo::new()).unwrap()),
			None,
		),
		Parked::Acking | Parked::Ending => {
			let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
			let track = broadcast
				.broadcast()
				.create_track("video", crate::track::Info::timed())
				.unwrap();
			match parked {
				// One published group, so the subscription parks at the live edge.
				Parked::Acking => {
					let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
					group
						.write_frame(Frame::new(group.key_time(), b"frame".to_vec()))
						.unwrap();
					group.finish().unwrap();
				}
				// An empty finished track: nothing to serve but the marker.
				_ => {
					track.finish_shared().unwrap();
				}
			}
			(None, Some((broadcast, track)))
		}
	};
	settle().await;

	let bi = kio::Producer::new(!matches!(parked, Parked::Acking));
	let credit = kio::Producer::new(false);
	let session = SinkSession::gated_bi(bi.consume()).with_open_uni_gate(credit.consume());
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	// A limit of nothing, so only the token admits the subscription.
	auth.handle().authorize(&crate::auth::Grant::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	)
	.with_auth(auth.clone());

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut subscription = std::pin::pin!(publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	let accepted = async { requests.next().await.expect("a request") };
	let request = match futures::future::select(std::pin::pin!(accepted), subscription.as_mut()).await {
		futures::future::Either::Left((request, _)) => request,
		futures::future::Either::Right((res, _)) => panic!("{version} {parked:?}: ended unverified: {res:?}"),
	};
	let enforced = request.accept(crate::auth::Grant::all());

	// Drive the subscription to where it parks.
	let _route = match &claim {
		Some(claim) => {
			let requested = std::pin::pin!(claim.requested());
			match futures::future::select(requested, subscription.as_mut()).await {
				futures::future::Either::Left((route, _)) => Some(route.unwrap()),
				futures::future::Either::Right((res, _)) => panic!("{version} {parked:?}: ended: {res:?}"),
			}
		}
		None => None,
	};
	for _ in 0..50 {
		assert!(
			futures::poll!(subscription.as_mut()).is_pending(),
			"{version} {parked:?}: ended before its grant did"
		);
		settle().await;
	}
	let subscribed = || {
		published
			.as_ref()
			.is_some_and(|(_, track)| track.subscription().is_some())
	};
	match parked {
		Parked::Resolving => {}
		Parked::Acking => {
			assert!(subscribed(), "{version}: never subscribed upstream");
			assert!(
				session.log.writes.lock().unwrap().is_empty(),
				"{version}: SUBSCRIBE_OK was not held"
			);
		}
		Parked::Ending => assert!(
			session.log.trail().iter().all(|(stream, _)| *stream == 0),
			"{version}: the marker went out without credit"
		),
	}

	enforced.revoke(crate::SessionError::Unauthorized, "revoked");
	if matches!(parked, Parked::Acking) {
		// The peer cannot read a word yet, but the upstream subscription is already gone.
		for _ in 0..10 {
			assert!(futures::poll!(subscription.as_mut()).is_pending(), "{version}");
			settle().await;
		}
		assert!(!subscribed(), "{version}: held upstream until the peer could be told");
		{
			let Ok(mut writable) = bi.write() else {
				panic!("request stream gate closed");
			};
			*writable = true;
		}
	}
	let _ = kio::clock::timeout(std::time::Duration::from_secs(1), subscription.as_mut())
		.await
		.unwrap_or_else(|_| panic!("{version} {parked:?}: outlived its grant"));

	let wire = Wire::read(&session.log, version);
	let sent: Vec<u64> = wire.messages.iter().map(|(id, _)| *id).collect();
	let expected = match (parked, version) {
		(Parked::Resolving, _) => vec![ietf::RequestError::ID],
		_ => vec![ietf::SubscribeOk::ID, ietf::PublishDone::ID],
	};
	assert_eq!(sent, expected, "{version} {parked:?}");
	drop(credit);
}

/// Where a SUBSCRIBE's setup waits on a producer that never answers.
#[derive(Clone, Copy, Debug)]
enum Setup {
	/// Resolving a broadcast whose route never answers.
	Resolving,
	/// Subscribing to a track its broadcast never answers.
	Subscribing,
	/// Waiting for an idle copy's live edge, which its route never reports.
	Live,
}

/// Withdraw the SUBSCRIBE on `request` as `version` cancels one: a FIN on draft 18, a
/// reset after.
fn withdraw(request: &ScriptedSession, version: Version) {
	use crate::lite::test_transport::Close;
	match version {
		Version::Draft18 => request.close(Close::Fin),
		_ => request.close(Close::Reset),
	}
}

/// A subscriber withdrawing a SUBSCRIBE while its setup waits on a producer that never
/// answers ends it at once: its demand and its slot are given back, and nothing answers it.
#[kio::test]
async fn a_subscribe_withdrawn_during_setup_releases_its_demand() {
	for version in ALL_VERSIONS {
		for setup in [Setup::Resolving, Setup::Subscribing, Setup::Live] {
			withdrawn_during(version, setup, request::Kind::Subscribe).await;
		}
	}
}

/// Broadcast resolution cannot hold a withdrawn FETCH or TRACK_STATUS alive.
#[kio::test]
async fn requests_withdrawn_while_resolving_release_their_demand() {
	for version in ALL_VERSIONS {
		for kind in [request::Kind::Fetch, request::Kind::TrackStatus] {
			withdrawn_during(version, Setup::Resolving, kind).await;
		}
	}
}

async fn withdrawn_during(version: Version, setup: Setup, kind: request::Kind) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let session = ScriptedSession::new(Vec::new());
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	);
	let request = ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(async {
		match kind {
			request::Kind::Subscribe => {
				publisher
					.clone()
					.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
					.await
			}
			request::Kind::Fetch => {
				publisher
					.clone()
					.run_fetch_stream(
						stream,
						ietf::Fetch {
							authorization_token: None,
							request_id: RequestId(REQUEST_ID),
							subscriber_priority: 128,
							group_order: GroupOrder::Ascending,
							fetch_type: fetch_range(
								version,
								"video",
								Location { group: 0, object: 0 },
								Location { group: 0, object: 1 },
							),
							range_filters: false,
							fill_timeout: false,
							properties_wanted: true,
						},
					)
					.await
			}
			request::Kind::TrackStatus => {
				publisher
					.clone()
					.run_track_status_stream(
						stream,
						ietf::TrackStatus {
							authorization_token: None,
							request_id: RequestId(REQUEST_ID),
							track_namespace: crate::Path::from_static("room"),
							track_name: "video".into(),
							properties_wanted: true,
						},
					)
					.await
			}
			_ => unreachable!(),
		}
	});

	// Drive the subscription to where it waits, holding what it asked for.
	let mut claim = None;
	let mut asked = None;
	let mut idle = None;
	match setup {
		Setup::Resolving => {
			let route = origin.forward("room", crate::origin::RouteInfo::new()).unwrap();
			let request = {
				let requested = std::pin::pin!(route.requested());
				match futures::future::select(requested, serving.as_mut()).await {
					futures::future::Either::Left((request, _)) => request.unwrap(),
					futures::future::Either::Right((res, _)) => panic!("{version} {setup:?}: ended: {res:?}"),
				}
			};
			claim = Some((route, request));
		}
		Setup::Subscribing => {
			let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
			let mut dynamic = broadcast.broadcast().requests();
			let request = {
				let requested = std::pin::pin!(dynamic.requested_track());
				match futures::future::select(requested, serving.as_mut()).await {
					futures::future::Either::Left((request, _)) => request.unwrap(),
					futures::future::Either::Right((res, _)) => panic!("{version} {setup:?}: ended: {res:?}"),
				}
			};
			asked = Some((broadcast, dynamic, request));
		}
		Setup::Live => {
			let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
			let mut track = broadcast
				.broadcast()
				.create_track("video", crate::track::Info::timed())
				.unwrap();
			track.set_idle();
			serve_until(serving.as_mut(), "the upstream subscription", || {
				track.subscription().is_some()
			})
			.await;
			idle = Some((broadcast, track));
		}
	}
	let demanded = || {
		asked
			.as_ref()
			.is_some_and(|(_, _, request)| request.subscription().is_some())
			|| idle.as_ref().is_some_and(|(_, track)| track.subscription().is_some())
	};
	for _ in 0..10 {
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"{version} {setup:?}: setup ended unanswered"
		);
		settle().await;
	}
	assert_eq!(
		publisher.subscriptions.available(),
		usize::MAX - usize::from(matches!(kind, request::Kind::Subscribe)),
		"{version} {setup:?}"
	);
	assert_eq!(demanded(), !matches!(setup, Setup::Resolving), "{version} {setup:?}");

	match kind {
		// A FIN only ends a FETCH requester's input, which a relay proxying it may send at
		// once; STOP_SENDING then cancels it (draft-18 section 5.2).
		request::Kind::Fetch => {
			request.close(crate::lite::test_transport::Close::Fin);
			for _ in 0..10 {
				assert!(
					futures::poll!(serving.as_mut()).is_pending(),
					"{version} {setup:?}: a FIN cancelled the FETCH"
				);
				settle().await;
			}
			// The scripted stream learns of the stop when next polled, as the timeout below does.
			request.log.stop_sends(version.encode_stream_code(&StreamError::Cancel));
		}
		// A FIN only ends a TRACK_STATUS requester's input; a reset withdraws it.
		request::Kind::TrackStatus => request.close(crate::lite::test_transport::Close::Reset),
		_ => withdraw(&request, version),
	}
	let res = kio::clock::timeout(std::time::Duration::from_secs(1), serving)
		.await
		.unwrap_or_else(|_| panic!("{version} {setup:?}: outlived its withdrawal"));
	assert!(res.is_ok(), "{version} {setup:?}: {res:?}");
	settle().await;
	assert!(!demanded(), "{version} {setup:?}: held its demand");
	assert_eq!(publisher.subscriptions.available(), usize::MAX, "{version} {setup:?}");
	assert!(
		request.log.writes.lock().unwrap().is_empty(),
		"{version} {setup:?}: answered a withdrawn request"
	);
	drop(claim);
}

/// Who refuses the track a request asks for.
enum Refuser {
	/// The origin, with this error.
	Local(Error),
	/// An upstream moq-transport publisher, relayed: its REQUEST_ERROR's (code, Retry Interval).
	Upstream(u64, u64),
}

/// A `kind` request whose track `refuser` refuses, as the REQUEST_ERROR the publisher
/// writes: (code, Retry Interval).
async fn refused_track(version: Version, kind: request::Kind, refuser: Refuser) -> (u64, u64) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let route = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let mut requests = route.broadcast().requests();
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	);
	let session = ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let mut serving: std::pin::Pin<Box<dyn Future<Output = Result<(), Error>>>> = match kind {
		request::Kind::Subscribe => {
			Box::pin(publisher.run_subscribe_stream(stream, subscribe(Filter::NextObject, None)))
		}
		request::Kind::Fetch => {
			let (namespace, track) = (crate::Path::from_static("room"), "video".into());
			let fetch_type = match version {
				Version::Draft18 => FetchType::Standalone {
					namespace,
					track,
					start: Location { group: 0, object: 0 },
					end: Location { group: 0, object: 1 },
				},
				_ => FetchType::Filtered {
					namespace,
					track,
					filter: Filter::Unfiltered,
				},
			};
			let msg = ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			};
			Box::pin(publisher.run_fetch_stream(stream, msg))
		}
		request::Kind::TrackStatus => Box::pin(publisher.run_track_status_stream(
			stream,
			ietf::TrackStatus {
				authorization_token: None,
				request_id: RequestId(REQUEST_ID),
				track_namespace: crate::Path::from_static("room"),
				track_name: "video".into(),
				properties_wanted: true,
			},
		)),
		kind => unreachable!("{kind:?} asks for no track"),
	};
	let rejecting = async move {
		let request = requests.requested_track().await.unwrap();
		match refuser {
			Refuser::Local(err) => request.reject(err),
			Refuser::Upstream(error_code, retry_interval) => {
				let (mut upstream, _tasks) = super::super::subscriber::refusing_upstream(
					version,
					ietf::RequestError {
						error_code,
						reason_phrase: "upstream".into(),
						retry_interval,
					},
				)
				.await;
				upstream
					.run_subscribe(crate::Path::from_static("room"), requests, None, request)
					.await;
			}
		}
	};
	futures::pin_mut!(rejecting);
	if let futures::future::Either::Right((res, _)) = futures::future::select(rejecting, serving.as_mut()).await {
		panic!("{version} {kind:?}: ended unasked: {res:?}");
	}
	kio::clock::timeout(std::time::Duration::from_secs(10), async {
		while session.log.writes.lock().unwrap().is_empty() && futures::poll!(serving.as_mut()).is_pending() {
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{version} {kind:?}: the refusal never went out"));

	let wire = session.log.writes.lock().unwrap().clone();
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID, "{version} {kind:?}");
	let error = ietf::RequestError::decode(&mut buf, version).unwrap();
	(error.error_code, error.retry_interval)
}

/// A refused track invites a retry on every request for it when asking again may pass,
/// and asks the peer never to retry a verdict.
#[kio::test]
async fn a_track_refusal_that_may_pass_invites_a_retry() {
	let retry = crate::auth::RETRY_INITIAL.as_millis() as u64;
	for version in ALL_VERSIONS {
		for kind in [
			request::Kind::Subscribe,
			request::Kind::Fetch,
			request::Kind::TrackStatus,
		] {
			for (err, expected) in [
				(Error::GoingAway, (0x6, retry)),
				(Error::Session(crate::SessionError::Expired), (0x0, retry)),
				(Error::Stream(StreamError::NotFound), (0x10, 0)),
				(Error::Stream(StreamError::Unauthorized), (0x1, 0)),
			] {
				let case = format!("{version} {kind:?} {err:?}");
				assert_eq!(
					refused_track(version, kind, Refuser::Local(err)).await,
					expected,
					"{case}"
				);
			}
		}
	}
}

/// A relay refuses its reader with the Retry Interval its upstream's refusal asked for,
/// where deriving one from the code would differ: DOES_NOT_EXIST reads as `NotFound`,
/// which derives "never retry", and GOING_AWAY derives a retry the upstream declined.
#[kio::test]
async fn a_relay_forwards_an_upstream_refusal_s_retry_interval() {
	for version in ALL_VERSIONS {
		for (refusal, expected) in [((0x10, 5000), 0x10), ((0x6, 0), 0x6), ((0x5, 0), 0x0), ((0x4, 0), 0x0)] {
			let relayed = refused_track(
				version,
				request::Kind::Subscribe,
				Refuser::Upstream(refusal.0, refusal.1),
			);
			assert_eq!(relayed.await, (expected, refusal.1), "{version}");
		}
	}
}

/// A relay refuses a resume with the Retry Interval its upstream's refusal of the resumed
/// track asked for, where `NotFound` would derive "never retry".
#[kio::test]
async fn a_relay_forwards_a_resume_refusal_s_retry_interval() {
	for version in ALL_VERSIONS {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let route = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let mut requests = route.broadcast().requests();
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let session = ScriptedSession::new(Vec::new());
		let log = session.log.clone();
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut serve = std::pin::pin!(
			publisher
				.clone()
				.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
		);

		// The first subscription is served, then paused, which drops its track.
		let request = {
			let asked = std::pin::pin!(requests.requested_track());
			match futures::future::select(asked, serve.as_mut()).await {
				futures::future::Either::Left((request, _)) => request.unwrap(),
				futures::future::Either::Right((res, _)) => panic!("{version}: ended unasked: {res:?}"),
			}
		};
		let track = request.accept(crate::track::Info::timed());
		serve_until(serve.as_mut(), "SUBSCRIBE_OK", || !log.trail().is_empty()).await;
		session.push(&forward_update(version, 4, false));
		serve_until(serve.as_mut(), "the pause", || track.subscription().is_none()).await;
		track.abort(Error::Stream(StreamError::Cancel)).unwrap();
		settle().await;

		// The resume asks for the track again, which the upstream refuses.
		session.push(&forward_update(version, 6, true));
		let request = {
			let asked = std::pin::pin!(requests.requested_track());
			match futures::future::select(asked, serve.as_mut()).await {
				futures::future::Either::Left((request, _)) => request.unwrap(),
				futures::future::Either::Right((res, _)) => panic!("{version}: ended before the resume: {res:?}"),
			}
		};
		request.refuse(crate::track::Refusal::Failed {
			err: Error::Stream(StreamError::NotFound),
			retry: Some(std::time::Duration::from_millis(5000)),
		});
		let _ = kio::clock::timeout(std::time::Duration::from_secs(1), serve)
			.await
			.unwrap_or_else(|_| panic!("{version}: outlived its refusal"));
		assert_eq!(Wire::read(&log, version).request_error, Some((0x10, 5000)), "{version}");
	}
}

/// A resume subscribes again as a new SUBSCRIBE does, so a subscriber withdrawing the
/// request while the resume waits on an idle copy's live edge ends it at once too.
#[kio::test]
async fn a_subscribe_withdrawn_while_resuming_releases_its_demand() {
	for version in ALL_VERSIONS {
		let mut h = serve(version);
		let mut request = ScriptedSession::new(Vec::new());
		request.log = h.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
			.await
			.unwrap();
		let mut msg = subscribe(Filter::NextObject, None);
		msg.forward = false;
		let mut serve = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
		serve_until(serve.as_mut(), "the pause", || {
			!h.log.trail().is_empty() && h.track.subscription().is_none()
		})
		.await;

		h.track.set_idle();
		request.push(&forward_update(version, 4, true));
		serve_until(serve.as_mut(), "the resume", || h.track.subscription().is_some()).await;
		for _ in 0..10 {
			assert!(
				futures::poll!(serve.as_mut()).is_pending(),
				"{version}: the resume ended unanswered"
			);
			settle().await;
		}

		withdraw(&request, version);
		kio::clock::timeout(std::time::Duration::from_secs(1), serve)
			.await
			.unwrap_or_else(|_| panic!("{version}: outlived its withdrawal"))
			.unwrap();
		assert!(
			Wire::read(&h.log, version).publish_done.is_some(),
			"{version}: missing PUBLISH_DONE"
		);
		settle().await;
		assert!(h.track.subscription().is_none(), "{version}: held its demand");
	}
}

/// A joining FETCH reaching back before the subscription's group is refused.
#[kio::test]
async fn a_joining_fetch_spanning_several_groups_is_refused() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_pairs(&mut h, 4, None);
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"4-0".as_slice()))
		.unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;

	for (fetch_type, _first) in [
		(
			FetchType::RelativeJoining {
				subscriber_request_id: RequestId(REQUEST_ID),
				group_offset: 2,
			},
			2,
		),
		(
			FetchType::AbsoluteJoining {
				subscriber_request_id: RequestId(REQUEST_ID),
				group_id: 1,
			},
			1,
		),
	] {
		let mark = h.log.writes.lock().unwrap().len();
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		h.publisher
			.clone()
			.run_fetch_stream(
				stream,
				ietf::Fetch {
					authorization_token: None,
					request_id: FETCH_ID,
					subscriber_priority: 128,
					group_order: GroupOrder::Ascending,
					fetch_type,
					range_filters: false,
					fill_timeout: false,
					properties_wanted: true,
				},
			)
			.await
			.unwrap();
		let buf = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());

		assert_eq!(fetch_refusal(buf, version), 0x3, "{version}");
	}
}

/// An absolute joining FETCH starting past the subscription's group names an empty range.
#[kio::test]
async fn an_absolute_joining_fetch_past_the_subscription_is_refused() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_pairs(&mut h, 3, None);
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;

	let mark = h.log.writes.lock().unwrap().len();
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::AbsoluteJoining {
					subscriber_request_id: RequestId(REQUEST_ID),
					group_id: 5,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		)
		.await
		.unwrap();
	let buf = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());
	assert_eq!(fetch_refusal(buf, version), INVALID_RANGE);
}

/// A fill against an empty track has an empty range: no fetch stream is owed.
#[kio::test]
async fn an_empty_track_opens_no_fill_stream() {
	let mut h = serve(Version::Draft22);

	run_live(
		&mut h,
		subscribe(
			Filter::NextObject,
			Some(ietf::Fill {
				group_order: None,
				filter: Some(Filter::Relative(1)),
				range_filters: false,
			}),
		),
	)
	.await;

	assert_eq!(occurrences(&h.log, FETCH_STREAM), 0);
	assert!(h.log.resets().is_empty());
}

/// Advertise the true snapshot used by a joining FETCH or subscription fill.
async fn subscribe_ok_largest(version: Version) -> Option<Location> {
	let mut h = serve(version);

	// A live edge in the middle of group 5: objects 0 through 3.
	let mut group = h.track.create_empty(group::Info { start: 5 }).unwrap();
	for payload in [b"5-0", b"5-1", b"5-2", b"5-3"] {
		group
			.write_frame(Frame::new(group.key_time(), payload.as_slice()))
			.unwrap();
	}
	group.finish().unwrap();

	run_live(&mut h, subscribe(Filter::Unfiltered, None)).await;

	// SUBSCRIBE_OK is the first thing written, before any group stream opens.
	let writes = h.log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	assert_eq!(
		crate::coding::decode_varint(&mut buf, version).unwrap(),
		ietf::SubscribeOk::ID
	);
	crate::coding::decode_buf(&mut buf, version, |r, v| ietf::SubscribeOk::decode(r, v))
		.unwrap()
		.largest
}

/// SUBSCRIBE_OK announces the publisher's default order, newest first, whatever the
/// subscription asked for.
#[kio::test]
async fn subscribe_ok_announces_the_default_order() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for requested in [GroupOrder::Ascending, GroupOrder::Descending, GroupOrder::Any] {
			let mut h = serve(version);
			let mut msg = subscribe(Filter::NextObject, None);
			msg.group_order = requested;
			run_live(&mut h, msg).await;

			let writes = h.log.writes.lock().unwrap().clone();
			let mut buf = writes.as_slice();
			assert_eq!(
				crate::coding::decode_varint(&mut buf, version).unwrap(),
				ietf::SubscribeOk::ID
			);
			let ok = crate::coding::decode_buf(&mut buf, version, |r, v| ietf::SubscribeOk::decode(r, v)).unwrap();
			assert_eq!(
				ok.properties.group_order,
				Some(GroupOrder::Descending),
				"{version:?} {requested:?}"
			);
		}
	}
}

/// Draft-18 advertises the snapshot a joining FETCH uses, and draft-22 the true edge a fill
/// sizes its backfill against: the same Largest Object.
#[kio::test]
async fn largest_object_is_the_live_edge() {
	for version in [Version::Draft18, Version::Draft22] {
		assert_eq!(
			subscribe_ok_largest(version).await,
			Some(Location { group: 5, object: 3 }),
			"{version:?}"
		);
	}
}

/// The filter's object bounds trim what `run_group` writes: the skipped head is not
/// sent, the first written object's delta is its absolute id, and a capped tail stops
/// early. Extensions are off so the wire is just deltas, sizes, and payloads.
#[kio::test]
async fn run_group_honors_the_slice() {
	fn header() -> ietf::GroupHeader {
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: ietf::GroupFlags {
				first_object: false,
				..Default::default()
			},
		}
	}

	async fn serve_slice(slice: GroupSlice) -> Vec<u8> {
		let log = Log::default();
		let session = SinkSession::new(log.clone());
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		for payload in [b"aa", b"bb", b"cc", b"dd"] {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(0), payload.as_slice()))
				.unwrap();
		}
		let consumer = group.consume();
		group.finish().unwrap();

		let mut serve = GroupServe::new(
			crate::driver::Transport::new(session.clone()),
			header(),
			Rank::solo(kio::Producer::new(0).consume()),
			consumer,
			Version::Draft22,
			slice,
		);
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();

		log.writes.lock().unwrap().clone()
	}

	// Skip 2: the head is dropped and the first delta is the absolute id 2.
	let trimmed = serve_slice(GroupSlice { skip: 2, until: None }).await;
	assert!(
		trimmed.ends_with(&[0x02, 0x02, b'c', b'c', 0x00, 0x02, b'd', b'd']),
		"expected delta 2 then cc, delta 0 then dd, got {trimmed:x?}"
	);

	// Until 2: only the head is written, stopping before the cap.
	let capped = serve_slice(GroupSlice {
		skip: 0,
		until: Some(2),
	})
	.await;
	assert!(
		capped.ends_with(&[0x00, 0x02, b'a', b'a', 0x00, 0x02, b'b', b'b']),
		"expected aa then bb only, got {capped:x?}"
	);
	assert_eq!(
		capped.windows(2).filter(|w| *w == b"cc").count(),
		0,
		"the cap excludes cc"
	);
}

/// A stream cut short by the range's end Location does not claim END_OF_GROUP, since
/// the group goes on past it, and neither does our own group's FIN, which a closed group
/// also sends. Only a group finished whole ends with an explicit END_OF_GROUP.
#[kio::test]
async fn only_a_whole_group_claims_its_end() {
	async fn serve(object: Option<u64>, whole: bool) -> (ietf::GroupHeader, bytes::Bytes) {
		let log = crate::lite::test_transport::Log::default();
		let session = SinkSession::new(log.clone());
		// No max age: a zero one, the default, would refuse the superseded group as old.
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::default().with_max_age(None),
		);
		let subscriber = track.subscribe(None);

		let mut group = track.append_next().unwrap();
		for payload in [b"aa", b"bb", b"cc"] {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), payload.as_slice()))
				.unwrap();
		}
		match whole {
			true => {
				let end = group.start + 1;
				group.finish_at(end).unwrap()
			}
			false => group.finish().unwrap(),
		};
		// The track goes on past the range, so no END_OF_TRACK marks the group's end.
		let mut next = track.append_next().unwrap();
		next.write_frame(Frame::new(crate::Timestamp::unscaled(next.start), b"dd".as_slice()))
			.unwrap();
		next.finish().unwrap();
		let _track = track.finish().unwrap();

		let range = ServeRange {
			start: Some(Location { group: 0, object: 0 }),
			end: Some(EndLocation { group: 0, object }),
		};
		let mut serve = TrackServe::new(
			crate::driver::Transport::new(session.clone()),
			subscriber,
			RequestId(0),
			Version::Draft22,
			range,
		);
		kio::wait(|waiter| serve.poll(waiter)).await.unwrap();

		let mut buf = bytes::Bytes::from(log.writes.lock().unwrap().clone());
		let header = crate::coding::decode_buf(&mut buf, Version::Draft22, |r, v| ietf::GroupHeader::decode(r, v))
			.expect("a group header");
		(header, buf)
	}

	const FRAMES: [u8; 12] = [0, 2, b'a', b'a', 0, 2, b'b', b'b', 0, 2, b'c', b'c'];
	for whole in [false, true] {
		for (object, frames) in [(Some(0), 4), (Some(2), 12), (Some(3), 12), (None, 12)] {
			let (header, body) = serve(object, whole).await;
			assert!(!header.flags.has_end, "{object:?} whole={whole}");
			let mut expected = FRAMES[..frames].to_vec();
			// A range reaching one past the last Object ID covers the END_OF_GROUP there.
			if whole && object.is_none_or(|object| object >= 3) {
				expected.extend([0, 0, END_OF_GROUP as u8]);
			}
			assert_eq!(&body[..], expected, "{object:?} whole={whole}");
		}
	}
}

/// A group's first object names the keys just below it that the publisher declared it
/// never produced, as a Prior Group ID Gap: what `append_group` skips, or `skip_groups`.
/// Only object 0 carries it, so a group with none sends no properties at all.
#[kio::test]
async fn the_first_object_names_the_skipped_keys_below() {
	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		// Keeps a superseded group, so a later one landing does not give up on it.
		track::Info::default().with_max_age(None),
	);
	let subscriber = track.subscribe(Some(
		track::Subscription::default()
			.ordered(track::Order::Ascending)
			.with_max(None),
	));
	let write = |group: group::Producer| {
		let mut group = group;
		for payload in [b"aa", b"bb"] {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), payload.as_slice()))
				.unwrap();
		}
		group.finish().unwrap();
	};
	// The track's first group, appended, so keys 0 and 1 never exist.
	write(track.append_empty(crate::Timestamp::unscaled(2)).unwrap());
	// Appending says the producer will not go back, so keys 3 and 4 never exist.
	write(track.append_empty(crate::Timestamp::unscaled(5)).unwrap());
	// A gap between created groups says nothing.
	write(track.create_empty(group::Info { start: 7 }).unwrap());
	let _track = track.finish().unwrap();

	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft22,
		ServeRange {
			start: Some(Location { group: 2, object: 0 }),
			end: Some(EndLocation { group: 7, object: None }),
		},
	);
	kio::wait(|waiter| serve.poll(waiter)).await.unwrap();

	let mut streams = std::collections::BTreeMap::<u64, Vec<u8>>::new();
	for (id, event) in log.trail() {
		if let Sent::Write(bytes) = event {
			streams.entry(id as u64).or_default().extend(bytes);
		}
	}
	let mut groups = std::collections::BTreeMap::new();
	for bytes in streams.into_values() {
		let mut buf = bytes::Bytes::from(bytes);
		let header =
			crate::coding::decode_buf(&mut buf, Version::Draft22, |r, v| ietf::GroupHeader::decode(r, v)).unwrap();
		groups.insert(header.group_id, (header.flags.has_extensions, buf));
	}
	assert_eq!(groups.keys().copied().collect::<Vec<_>>(), [2, 5, 7]);
	let plain = [0, 2, b'a', b'a', 0, 2, b'b', b'b'];
	// Object 0 with a one-property block, 0x3c = 2; object 1 with an empty one.
	let gapped = [0, 2, 0x3c, 2, 2, b'a', b'a', 0, 0, 2, b'b', b'b'];
	for key in [2, 5] {
		let (extensions, body) = &groups[&key];
		assert!(extensions, "group {key}");
		assert_eq!(&body[..], gapped, "group {key}");
	}
	let (extensions, body) = &groups[&7];
	assert!(!extensions);
	assert_eq!(&body[..], plain);
}

/// Like [`serve`], but with an app auth acceptor wired in and the subscribe stream's
/// reader scripted with `first_script` (a REQUEST_UPDATE, for the renewal tests).
fn serve_with_auth(version: Version, auth: crate::auth::Link, first_script: Vec<u8>) -> Serve {
	serve_on(version, auth, ScriptedSession::per_stream(vec![first_script]))
}

/// [`serve_with_auth`] over a given session, such as one that finishes the stream after
/// its script.
fn serve_on(version: Version, auth: crate::auth::Link, session: ScriptedSession) -> Serve {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let log = session.log.clone();

	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	)
	.with_auth(auth);

	Serve {
		publisher,
		session,
		log,
		track,
		_origin: origin,
		_broadcast: broadcast,
	}
}

/// A grant to subscribe to everything, lapsing in `secs` (or never), on the publisher's clock.
fn grant_all_expiring(secs: Option<u64>) -> crate::auth::Grant {
	{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefixes::all();
		grant.expires = secs.map(|s| kio::clock::wall().checked_add(Duration::from_secs(s)).unwrap());
		grant
	}
}

/// An auth handle whose session grant covers only `other`, so a SUBSCRIBE for `room`
/// falls to its request token. The presented credential is kept alive by the returned
/// [`crate::auth::Credential`].
fn auth_covering_other() -> (crate::auth::Link, crate::auth::Requests, crate::auth::Credential) {
	let auth = crate::auth::Link::new(true);
	let requests = auth.handle().requests();
	let cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	// The peer lets us publish everything, and we let it read only "other".
	auth.grant(0, crate::auth::Grant::all());
	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from("other").unwrap().into();
		grant.expires = None;
		grant
	});
	assert!(
		!auth.allows(crate::auth::Direction::Publish, "room"),
		"the limit must not cover the request path"
	);
	(auth, requests, cred)
}
/// An out-of-band request token, the only kind a session verifies.
/// A request token whose Token Type takes two varint bytes.
fn request_token() -> crate::ietf::token::RequestToken {
	crate::ietf::token::RequestToken(crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff],
	})
}

/// One REQUEST_UPDATE carrying a fresh AUTHORIZATION TOKEN, framed as the peer sends it.
async fn subscribe_update_with_token(version: Version, forward: bool) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::SubscribeUpdate {
		new_group: None,
		request_id: RequestId(0x40),
		subscriber_priority: Some(128),
		forward: Some(forward),
		filter: None,
		authorization_token: Some(crate::ietf::token::RequestToken(crate::setup::Token {
			kind: 0,
			value: 0x40_u64.to_be_bytes().to_vec(),
		})),
		fill: None,
	};
	writer.varint(ietf::SubscribeUpdate::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// The wire bytes of one REQUEST_OK.
async fn request_ok_bytes(version: Version) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: None,
		})
		.await
		.unwrap();
	log.writes.lock().unwrap().clone()
}

/// The REQUEST_ERROR a refused renewal writes before the subscription ends, matching
/// `buffer_subscribe_error(.., &Error::Stream(StreamError::Unauthorized), reason)`.
async fn request_error_bytes(version: Version, reason: &str) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	writer.varint(ietf::RequestError::ID).await.unwrap();
	writer
		.encode(&ietf::RequestError {
			error_code: request::to_code(
				&Error::Stream(StreamError::Unauthorized),
				request::Kind::Subscribe,
				version,
			),
			reason_phrase: reason.into(),
			retry_interval: 0,
		})
		.await
		.unwrap();
	log.writes.lock().unwrap().clone()
}

/// A live SUBSCRIBE for `room/video` presenting a request token, with one published
/// group so the subscription parks at the live edge rather than ending.
fn token_subscribe() -> ietf::Subscribe<'static> {
	let mut msg = subscribe(Filter::NextObject, None);
	msg.request_id = RequestId(REQUEST_ID);
	msg.authorization_token = Some(request_token());
	msg
}

/// A REQUEST_UPDATE whose token the acceptor renews keeps a token-authorized
/// subscription alive past the old grant's expiry: the reader re-verifies the token off
/// the subscribe stream and re-arms the deadline. Proven against the deadline the
/// original grant would otherwise have lapsed at.
#[kio::test]
async fn a_request_update_renews_a_token_subscription_past_the_old_expiry() {
	const VERSION: Version = Version::Draft18;

	let (auth, mut requests, _cred) = auth_covering_other();
	let h = serve_with_auth(VERSION, auth, subscribe_update_with_token(VERSION, true).await);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();

	let answered = std::sync::Arc::new(AtomicU64::new(0));
	let acceptor = {
		let answered = answered.clone();
		async move {
			let mut held = Vec::new();
			// The first grant lapses in 60s; the renewal never expires.
			let first = requests.next().await.unwrap();
			held.push(first.accept(grant_all_expiring(Some(60))));
			answered.fetch_add(1, Ordering::Relaxed);
			let renewal = requests.next().await.unwrap();
			held.push(renewal.accept(grant_all_expiring(None)));
			answered.fetch_add(1, Ordering::Relaxed);
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));

	// Drive until the acceptor has answered the initial token and the renewal.
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"subscription ended during setup"
		);
		if answered.load(Ordering::Relaxed) >= 2 {
			break;
		}
		settle().await;
	}
	assert_eq!(
		answered.load(Ordering::Relaxed),
		2,
		"acceptor never answered both tokens"
	);

	// Let the serve loop apply the renewal it read off the stream.
	for _ in 0..20 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(serving.as_mut()).is_pending());
		settle().await;
	}

	// Past the original 60s expiry: the renewal re-armed the deadline, so the
	// subscription lives on.
	kio::clock::sim::advance(Duration::from_secs(120)).await;
	for _ in 0..50 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the renewal did not extend the subscription past the old expiry"
		);
		settle().await;
	}
}

/// Pausing with a token drops demand and is answered without the token's verdict. Its
/// grant joins the scope, replacing the grant of the token that admitted the request, so the
/// paused subscription follows the new token alone.
#[kio::test]
async fn a_pause_carrying_a_token_renews_the_session() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		let (auth, mut requests, _cred) = auth_covering_other();
		let h = serve_with_auth(version, auth, subscribe_update_with_token(version, false).await);
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		assert!(futures::poll!(serving.as_mut()).is_pending());
		let first = requests.next().await.unwrap().accept(grant_all_expiring(Some(60)));
		for _ in 0..50 {
			assert!(futures::poll!(serving.as_mut()).is_pending());
			settle().await;
		}
		let next = match requests.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Some(request)) => request,
			_ => panic!("{version}: the pause's token never reached the verifier"),
		};
		assert!(
			Wire::read(&h.log, version).sent(ietf::RequestOk::ID).is_some(),
			"{version}: the pause waited on its token"
		);
		assert!(h.track.subscription().is_none(), "{version}: pause released demand");

		let issued = next.accept(grant_all_expiring(None));
		assert!(
			matches!(
				futures::FutureExt::now_or_never(first.closed()),
				Some(Error::Stream(StreamError::Cancel))
			),
			"{version}: the newer token's grant withdrew the first's"
		);
		first.revoke(crate::SessionError::Expired, "expired");
		for _ in 0..10 {
			assert!(
				futures::poll!(serving.as_mut()).is_pending(),
				"{version}: the new grant outlives the first token"
			);
			settle().await;
		}
		issued.revoke(crate::SessionError::Unauthorized, "revoked while paused");
		let mut ended = false;
		for _ in 0..50 {
			if futures::poll!(serving.as_mut()).is_ready() {
				ended = true;
				break;
			}
			settle().await;
		}
		assert!(ended, "{version}: the paused guard follows the new token");
	}
}

/// One token-less REQUEST_UPDATE (a priority or forward change) keyed to `rid`, framed as the
/// peer sends it. It carries no AUTHORIZATION TOKEN, so it starts no verify and is answered at
/// once rather than held.
async fn subscribe_update_bare_rid(version: Version, rid: u64) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::SubscribeUpdate {
		new_group: None,
		request_id: RequestId(rid),
		subscriber_priority: Some(128),
		forward: Some(true),
		filter: None,
		authorization_token: None,
		fill: None,
	};
	writer.varint(ietf::SubscribeUpdate::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// Every REQUEST_UPDATE owes one answer, token or not (moq-transport section 10.9), and that
/// answer restores one MAX_REQUEST_UPDATES credit. A peer that only sends token-less priority
/// updates must keep its credit so it can still renew, so each gets a REQUEST_OK and the
/// session stays up well past the advertised limit.
#[kio::test]
async fn token_less_updates_are_each_acknowledged() {
	const VERSION: Version = Version::Draft18;

	let (auth, mut requests, _cred) = auth_covering_other();
	// More than the advertised limit, none carrying a token: none starts a verify, so none is
	// ever outstanding.
	let count = crate::ietf::request_update::MAX_REQUEST_UPDATES + 4;
	let mut script = Vec::new();
	for rid in (0x40..0x40 + 2 * count).step_by(2) {
		script.extend(subscribe_update_bare_rid(VERSION, rid).await);
	}
	let h = serve_with_auth(VERSION, auth, script);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let first = requests.next().await.unwrap();
		let _held = first.accept(grant_all_expiring(None));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));

	for _ in 0..2000 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"token-less updates must not strand the request"
		);
		settle().await;
	}

	// Draft-22 answers each with a REQUEST_OK, request id omitted.
	let one_ok = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::RequestOk::ID).await.unwrap();
		writer
			.encode(&ietf::RequestOk {
				largest: None,
				active: None,
			})
			.await
			.unwrap();
		log.writes.lock().unwrap().clone()
	};
	let written = h.log.writes.lock().unwrap().clone();
	let acks = written
		.windows(one_ok.len())
		.filter(|w| *w == one_ok.as_slice())
		.count();
	assert_eq!(
		acks, count as usize,
		"each token-less update must get exactly one REQUEST_OK"
	);
	assert!(
		h.log.closes().is_empty(),
		"token-less updates must not close the session"
	);
}

/// A REQUEST_UPDATE whose token the acceptor refuses leaves a subscription something else
/// still covers: a token only adds to the scope, so the update is answered at once and
/// the subscription lives on the first token's grant, ending only once that is revoked.
#[kio::test]
async fn a_refused_renewal_leaves_a_covered_subscription() {
	const VERSION: Version = Version::Draft18;

	let (auth, mut requests, _cred) = auth_covering_other();
	let h = serve_with_auth(VERSION, auth, subscribe_update_with_token(VERSION, true).await);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();

	let first = std::sync::Arc::new(std::sync::Mutex::new(None));
	let answered = std::sync::Arc::new(AtomicU64::new(0));
	let acceptor = {
		let first = first.clone();
		let answered = answered.clone();
		async move {
			let request = requests.next().await.unwrap();
			*first.lock().unwrap() = Some(request.accept(grant_all_expiring(None)));
			answered.fetch_add(1, Ordering::Relaxed);
			let renewal = requests.next().await.unwrap();
			renewal.reject(crate::SessionError::Unauthorized, "no");
			answered.fetch_add(1, Ordering::Relaxed);
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the refused renewal ended the subscription"
		);
		if answered.load(Ordering::Relaxed) >= 2 {
			break;
		}
		settle().await;
	}
	assert_eq!(
		answered.load(Ordering::Relaxed),
		2,
		"the acceptor never saw the renewal"
	);
	for _ in 0..20 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the refused renewal ended the subscription"
		);
		settle().await;
	}
	let wire = Wire::read(&h.log, VERSION);
	assert!(wire.sent(ietf::RequestError::ID).is_none(), "the update was refused");
	assert_eq!(
		occurrences(&h.log, &request_ok_bytes(VERSION).await),
		1,
		"the update is answered at once"
	);

	// Only what nothing else covers ends: the first token's revocation.
	let first = first.lock().unwrap().take().expect("the first token was granted");
	first.revoke(crate::SessionError::Unauthorized, "revoked");
	let mut ended = None;
	for _ in 0..50 {
		if let Poll::Ready(res) = futures::poll!(serving.as_mut()) {
			ended = Some(res);
			break;
		}
		settle().await;
	}
	let res = ended.expect("revoking what covered it ends the subscription");
	assert!(matches!(res, Err(Error::Stream(StreamError::Unauthorized))), "{res:?}");
	assert!(h.log.closes().is_empty(), "the session stays up: {:?}", h.log.closes());
}

/// A slow acceptor answering a renewal must not stall serving nor let the request outlive
/// the scope: the renewal verifies in the background, and the gate still ends the request
/// with PUBLISH_DONE once the acceptor revokes the old token.
#[kio::test]
async fn a_slow_renewal_does_not_stall_serving() {
	const VERSION: Version = Version::Draft18;
	let (auth, mut requests, _cred) = auth_covering_other();
	let h = serve_with_auth(VERSION, auth, subscribe_update_with_token(VERSION, true).await);

	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();

	let popped = std::sync::Arc::new(AtomicU64::new(0));
	let held = std::sync::Arc::new(std::sync::Mutex::new(None));
	let acceptor = {
		let popped = popped.clone();
		let held = held.clone();
		async move {
			let first = requests.next().await.expect("a request");
			*held.lock().unwrap() = Some(first.accept(grant_all_expiring(None)));
			popped.fetch_add(1, Ordering::Relaxed);
			// The renewal is popped but never answered: a slow or hung acceptor.
			let _slow = requests.next().await.expect("a renewal");
			popped.fetch_add(1, Ordering::Relaxed);
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = Box::pin(acceptor);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));

	// Let the loop read the REQUEST_UPDATE and the acceptor pop both requests.
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the subscription ended during setup"
		);
		if popped.load(Ordering::Relaxed) >= 2 {
			break;
		}
		settle().await;
	}
	assert_eq!(popped.load(Ordering::Relaxed), 2, "the acceptor never saw the renewal");

	// The acceptor is stuck on the renewal, and revokes the first token as it expires: the
	// request must still end, rather than the pending renewal stalling serving.
	let first = held.lock().unwrap().take().expect("the first token was granted");
	first.revoke(crate::SessionError::Expired, "expired");
	let done = {
		let log = Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::PublishDone::ID).await.unwrap();
		log.writes.lock().unwrap().clone()
	};
	// PUBLISH_DONE goes out whole, so its write leads with the type.
	let sent_done = || {
		h.log.trail().iter().any(|(stream, sent)| {
			*stream == 0 && matches!(sent, crate::lite::test_transport::Sent::Write(bytes) if bytes.starts_with(&done))
		})
	};
	let mut ended = None;
	for _ in 0..50 {
		let _ = futures::poll!(acceptor.as_mut());
		if let Poll::Ready(res) = futures::poll!(serving.as_mut()) {
			ended = Some(res);
			break;
		}
		settle().await;
	}
	assert!(
		sent_done(),
		"serving must end with the old grant, not stall on the slow renewal"
	);
	let res = ended.expect("the request ends while the acceptor holds the renewal");
	assert!(matches!(res, Err(Error::Stream(StreamError::Unauthorized))), "{res:?}");
}

/// Publisher / SUBSCRIBE side: on a session without the AUTH extension the union is
/// `None` forever. A token-bearing SUBSCRIBE the limit does not cover is verified by the
/// application, not admitted by the permissive union.
#[kio::test]
async fn a_request_token_on_a_no_auth_session_is_verified() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	auth.handle().authorize(&crate::auth::Grant::default());

	let h = serve_with_auth(VERSION, auth, Vec::new());
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let consulted = std::sync::Arc::new(AtomicU64::new(0));
	let acceptor = {
		let consulted = consulted.clone();
		async move {
			let mut held = Vec::new();
			loop {
				let request = requests.next().await.expect("a request");
				consulted.fetch_add(1, Ordering::Relaxed);
				held.push(request.accept(crate::auth::Grant::all()));
			}
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the subscription ended early"
		);
		if consulted.load(Ordering::Relaxed) >= 1 {
			break;
		}
		settle().await;
	}
	assert!(
		consulted.load(Ordering::Relaxed) >= 1,
		"the token must be verified by the acceptor, not admitted by the permissive default"
	);
}

/// A token-bearing SUBSCRIBE being served on a no-AUTH session whose acceptor answers every
/// token with `grant`, after `limit` (if any) narrowed what the peer may do.
type Serving = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>>>>;

async fn serve_token_subscribe(
	grant: crate::auth::Grant,
	limit: Option<crate::auth::Grant>,
) -> (crate::auth::Link, Serve, Serving) {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	if let Some(limit) = &limit {
		auth.handle().authorize(limit);
	}
	let h = serve_with_auth(VERSION, auth.clone(), Vec::new());
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let serving = h.publisher.clone().run_subscribe_stream(stream, token_subscribe());
	let serving: Serving = Box::pin(async move {
		let acceptor = async move {
			let mut held = Vec::new();
			while let Some(request) = requests.next().await {
				held.push(request.accept(grant.clone()));
			}
			std::future::pending::<Result<(), Error>>().await
		};
		let acceptor = std::pin::pin!(acceptor);
		let serving = std::pin::pin!(serving);
		match futures::future::select(acceptor, serving).await {
			futures::future::Either::Left((res, _)) | futures::future::Either::Right((res, _)) => res,
		}
	});
	(auth, h, serving)
}

/// Whether `serving` is still running after the acceptor and the serve loop have had their
/// turns.
async fn still_serving(serving: &mut Serving) -> bool {
	for _ in 0..300 {
		if futures::poll!(serving.as_mut()).is_ready() {
			return false;
		}
		settle().await;
	}
	true
}

/// A subscriber's token grant is checked on its `subscribe` patterns: a write-only grant
/// does not admit a SUBSCRIBE, a read-only one does.
#[kio::test]
async fn a_subscribe_token_needs_a_subscribe_grant() {
	let read_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefixes::all();
		grant.expires = None;
		grant
	};
	let write_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::all();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	};
	let nothing = Some(crate::auth::Grant::default());
	let (_auth, _h, mut serving) = serve_token_subscribe(read_only, nothing.clone()).await;
	assert!(still_serving(&mut serving).await, "a read grant admits it");
	let (_auth, _h, mut serving) = serve_token_subscribe(write_only, nothing).await;
	assert!(!still_serving(&mut serving).await, "a write grant refuses it");
}

/// A request token stands in for the limit this side set on the peer, so a SUBSCRIBE the
/// limit refuses is admitted on the token and a later narrowing leaves it standing.
#[kio::test]
async fn a_request_token_stands_in_for_the_local_limit() {
	let nothing = Some(crate::auth::Grant::default());
	let (auth, _h, mut serving) = serve_token_subscribe(crate::auth::Grant::all(), nothing).await;
	assert!(
		still_serving(&mut serving).await,
		"a limit of nothing defers to the token"
	);
	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from("other").unwrap().into();
		grant.expires = None;
		grant
	});
	assert!(
		still_serving(&mut serving).await,
		"narrowing the limit leaves a token-authorized subscription"
	);
}

/// A SUBSCRIBE the scope already covers goes on while its token verifies: SUBSCRIBE_OK
/// goes out before the acceptor answers, and the acceptor refusing the token leaves the
/// subscription, since a token only adds to the scope. The verifier still runs, and what
/// the peer's AUTH_OK grants us never stands in for it.
#[kio::test]
async fn a_covered_subscribe_goes_on_while_its_token_verifies() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(true);
	let mut requests = auth.handle().requests();
	let _cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, crate::auth::Grant::all());
	auth.handle().authorize(&crate::auth::Grant::all());
	let h = serve_with_auth(VERSION, auth, Vec::new());
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let mut serving: Serving = Box::pin(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	let mut taken = None;
	for _ in 0..50 {
		assert!(futures::poll!(serving.as_mut()).is_pending(), "the subscription ended");
		if taken.is_none()
			&& let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop())
		{
			taken = Some(request);
		}
		settle().await;
	}
	let taken = taken.expect("the verifier never saw the token");
	assert!(
		Wire::read(&h.log, VERSION).sent(ietf::SubscribeOk::ID).is_some(),
		"the covered subscription waited on its token"
	);
	taken.reject(crate::SessionError::Unauthorized, "no");
	assert!(
		still_serving(&mut serving).await,
		"the refused token ended a subscription the scope covers"
	);
	assert!(Wire::read(&h.log, VERSION).sent(ietf::RequestError::ID).is_none());
}

/// Every token is verified, even on a SUBSCRIBE the limit already covers, and its grant
/// joins the scope beside the limit: one granting nothing leaves the limit to admit the
/// subscription, and one granting more keeps it once the limit narrows away from it.
#[kio::test]
async fn a_covering_limit_still_verifies_the_token() {
	let limit = |subtree: &str| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from(subtree).unwrap().into();
		grant.expires = None;
		grant
	};
	let (_auth, _h, mut serving) = serve_token_subscribe(crate::auth::Grant::default(), Some(limit("room"))).await;
	assert!(
		still_serving(&mut serving).await,
		"the limit admits what a token granting nothing does not"
	);

	let (auth, _h, mut serving) = serve_token_subscribe(crate::auth::Grant::all(), Some(limit("room"))).await;
	assert!(still_serving(&mut serving).await, "the verified token admits it");
	auth.handle().authorize(&limit("other"));
	assert!(
		still_serving(&mut serving).await,
		"narrowing the limit leaves what the token's grant covers"
	);
}
/// A token an update names on a subscription the session admitted is a session token like
/// any other, live or paused: it reaches the acceptor, and its grant keeps the
/// subscription, refusing nothing.
#[kio::test]
async fn a_token_on_a_session_subscription_update_renews_the_session() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for initially_forwarding in [false, true] {
			for forwarding in [false, true] {
				let case = format!("{version} initial={initially_forwarding} forward={forwarding}");
				let auth = crate::auth::Link::new(false);
				auth.handle().authorize(&crate::auth::Grant::all());
				let mut requests = auth.handle().requests();
				let h = serve_with_auth(version, auth, subscribe_update_with_token(version, forwarding).await);
				let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
					.await
					.unwrap();
				let mut msg = subscribe(Filter::NextObject, None);
				msg.forward = initially_forwarding;
				let mut run = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, msg));
				let mut request = None;
				for _ in 0..200 {
					assert!(futures::poll!(run.as_mut()).is_pending(), "{case}: the request ended");
					if let Poll::Ready(Some(taken)) = requests.poll_next(&kio::Waiter::noop()) {
						request = Some(taken);
						break;
					}
					settle().await;
				}
				let _issued = request
					.unwrap_or_else(|| panic!("{case}: the token never reached the acceptor"))
					.accept(crate::auth::Grant::all());
				for _ in 0..20 {
					assert!(futures::poll!(run.as_mut()).is_pending(), "{case}: the request ended");
					settle().await;
				}
				let wire = Wire::read(&h.log, version);
				assert!(
					wire.sent(ietf::RequestError::ID).is_none(),
					"{case}: the update was refused"
				);
				assert!(
					wire.sent(ietf::PublishDone::ID).is_none(),
					"{case}: the subscription ended"
				);
				assert!(h.log.closes().is_empty(), "{case}: the session closed");
			}
		}
	}
}

/// With no verifier, a token decides nothing: the request is judged as a tokenless one, so
/// a limited session serves what its limit covers and refuses the rest as unauthorized,
/// and a session never limited serves it.
#[kio::test]
async fn a_token_without_a_verifier_is_judged_by_the_scope() {
	const VERSION: Version = Version::Draft18;
	let serving_with = |limit: Option<crate::auth::Grant>| {
		let auth = crate::auth::Link::new(false);
		if let Some(limit) = &limit {
			auth.handle().authorize(limit);
		}
		serve_with_auth(VERSION, auth, Vec::new())
	};

	for limit in [None, Some(crate::auth::Grant::all())] {
		let h = serving_with(limit.clone());
		let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
			.unwrap();
		settle().await;
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
			.await
			.unwrap();
		let mut serving: Serving = Box::pin(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		assert!(
			still_serving(&mut serving).await,
			"{limit:?}: a covered request is served"
		);
	}

	let h = serving_with(Some(crate::auth::Grant::default()));
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let mut serving: Serving = Box::pin(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	let mut res = None;
	for _ in 0..50 {
		if let std::task::Poll::Ready(done) = futures::poll!(serving.as_mut()) {
			res = Some(done);
			break;
		}
		settle().await;
	}
	assert!(matches!(res, Some(Ok(()))), "refused, not failed or served: {res:?}");
	let refusal = request_error_bytes(VERSION, "not granted").await;
	assert_eq!(occurrences(&h.log, &refusal), 1, "refused as unauthorized");
}

/// A token the request waits on holds the subscription's slot. Withdrawn while still
/// queued it gives the slot back at once; once the application took it, the slot stays
/// counted until the application answers, which finds it withdrawn.
#[kio::test]
async fn a_stalled_verification_holds_the_subscription_slot() {
	const VERSION: Version = Version::Draft18;

	// Withdrawn before the application looked. A scope of nothing, so the request waits on
	// its token.
	let auth = crate::auth::Link::new(false);
	let _requests = auth.handle().requests();
	auth.handle().authorize(&crate::auth::Grant::default());
	let mut h = serve_with_auth(VERSION, auth, Vec::new());
	h.publisher.subscriptions = crate::session::Slots::new(1);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	{
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		for _ in 0..10 {
			assert!(futures::poll!(serving.as_mut()).is_pending(), "verification is pending");
			settle().await;
		}
		assert!(
			h.publisher.subscriptions.acquire().is_err(),
			"the pending token holds the slot"
		);
	}
	assert!(
		h.publisher.subscriptions.acquire().is_ok(),
		"a withdrawn queued token gives the slot back"
	);

	// Withdrawn after the application took it.
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	auth.handle().authorize(&crate::auth::Grant::default());
	let mut h = serve_with_auth(VERSION, auth, Vec::new());
	h.publisher.subscriptions = crate::session::Slots::new(1);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let taken = {
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		let mut taken = None;
		for _ in 0..10 {
			assert!(futures::poll!(serving.as_mut()).is_pending(), "verification is pending");
			if taken.is_none()
				&& let Poll::Ready(Some(event)) = requests.poll_next(&kio::Waiter::noop())
			{
				taken = Some(event);
			}
			settle().await;
		}
		taken.expect("the application took the token")
	};
	assert!(
		h.publisher.subscriptions.acquire().is_err(),
		"a token the application holds keeps its slot after the request ends"
	);
	let late = taken.accept(crate::auth::Grant::all());
	assert!(
		h.publisher.subscriptions.acquire().is_ok(),
		"answering releases the slot"
	);
	assert!(
		matches!(
			futures::FutureExt::now_or_never(late.closed()),
			Some(Error::Stream(StreamError::Cancel))
		),
		"the request withdrew the token it waited on"
	);
}

/// A peer that cancels a SUBSCRIBE whose token the application took keeps the request's
/// stream, and so its credit, until the application answers: cancelling and resubscribing
/// cannot leave more verifications in flight than the peer's credit admits.
#[kio::test]
async fn a_cancelled_subscribe_keeps_its_stream_until_the_application_answers() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(false);
	let mut requests = auth.handle().requests();
	// A scope of nothing, so the request waits on its token.
	auth.handle().authorize(&crate::auth::Grant::default());
	let h = serve_with_auth(VERSION, auth, Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
	let mut taken = None;
	for _ in 0..10 {
		assert!(futures::poll!(serving.as_mut()).is_pending(), "verification is pending");
		if taken.is_none()
			&& let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop())
		{
			taken = Some(request);
		}
		settle().await;
	}
	let taken = taken.expect("the application took the token");

	h.session.close(crate::lite::test_transport::Close::Reset);
	for _ in 0..10 {
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the cancelled request let go of its stream before the application answered"
		);
		settle().await;
	}
	drop(taken.accept(crate::auth::Grant::all()));
	let res = futures::poll!(serving.as_mut());
	assert!(
		matches!(res, Poll::Ready(Ok(()))),
		"answered, the request ends: {res:?}"
	);
}

/// What the peer granted us bounds what we send, so a request token never admits a
/// SUBSCRIBE outside it, and the application is not even asked.
#[kio::test]
async fn a_request_token_cannot_exceed_the_peers_grant() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(true);
	let mut requests = auth.handle().requests();
	let _cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from("other").unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	});
	auth.handle().authorize(&crate::auth::Grant::default());
	let h = serve_with_auth(VERSION, auth, Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let res = h
		.publisher
		.clone()
		.run_subscribe_stream(stream, token_subscribe())
		.await;
	assert!(res.is_ok(), "refused, not failed: {res:?}");
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"the token must not reach the application"
	);
}

/// A finished track that could not recover the history a subscription is owed fails it, but only
/// once the group still being sent has gone out whole.
#[kio::test]
async fn lost_history_ends_a_subscription_once_its_groups_drain() {
	let mut track = track::Producer::new(Default::default(), "video", track::Info::timed());
	track.received();
	let requests = track.requests();
	track.start_resolved(2).unwrap();
	let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"whole".as_slice()))
		.unwrap();
	group.finish().unwrap();
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_uni(gate.consume());
	let log = session.log.clone();
	let range = track::Range::groups(0..);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session),
		track.subscribe(track::Subscription::default().with_ranges([range])),
		RequestId(2),
		Version::Draft22,
		ServeRange {
			start: Some(Location { group: 0, object: 0 }),
			end: None,
		},
	);
	let waiter = kio::Waiter::noop();
	assert!(serve.poll(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the history is asked for");
	};
	track.finish_at(track::Position::group(3)).unwrap();
	fill.refuse_groups(0..2, Error::Stream(crate::StreamError::Internal));

	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll(waiter)));
	for _ in 0..10 {
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"the group in flight was cut"
		);
		kio::clock::sim::yield_now().await;
	}
	*gate.write().ok().expect("credit is live") = true;
	let end = serving.await;
	assert!(
		matches!(end, Err(Error::Stream(crate::StreamError::Internal))),
		"{end:?}"
	);
	assert_eq!(occurrences(&log, b"whole"), 1);
	assert_eq!(log.resets(), Vec::<u32>::new());
}

/// A fill marks each group it lost and serves every one it holds, down to one that lost its
/// last group or all of them. A standalone FETCH of the same range is still refused, since
/// its requester can act on that.
#[kio::test]
async fn a_fill_marks_the_groups_it_lost() {
	const UNKNOWN: &str = "end of range 0x10c";
	for version in [Version::Draft20, Version::Draft22, Version::Draft23] {
		// The keys lost of groups 0 to 3, whether the fill ends inside group 3, as at Largest
		// Object, and the `(group, what)` each entry of the fill is then.
		for (lost, capped, expected) in [
			(
				vec![1],
				false,
				vec![(0, "frame"), (1, UNKNOWN), (2, "frame"), (3, "frame")],
			),
			(
				vec![1],
				true,
				vec![(0, "frame"), (1, UNKNOWN), (2, "frame"), (3, "frame")],
			),
			(
				vec![0, 2],
				false,
				vec![(0, UNKNOWN), (1, "frame"), (2, UNKNOWN), (3, "frame")],
			),
			(vec![2, 3], false, vec![(0, "frame"), (1, "frame"), (3, UNKNOWN)]),
			(
				vec![3],
				true,
				vec![(0, "frame"), (1, "frame"), (2, "frame"), (3, UNKNOWN)],
			),
			(vec![0, 1, 2, 3], false, vec![(3, UNKNOWN)]),
		] {
			let name = format!("{version} lost={lost:?} capped={capped}");
			let h = serve(version);
			for key in 0..=3 {
				let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
					.unwrap();
				match lost.contains(&key) {
					true => group.abort(),
					false => drop(group.finish().unwrap()),
				}
			}
			let ranking = Ranking {
				queue: h.publisher.priority.clone(),
				group: None,
				request_id: FETCH_ID,
				priority: kio::Producer::new(PRIORITY).consume(),
				publisher: 0,
				order: Order::Descending,
			};
			let start = Location { group: 0, object: 0 };
			let fill = FillServe::Range {
				start,
				last: 3,
				until: capped.then_some(1),
			};
			h.publisher
				.run_fill(fill, &ranking, h.track.consume(), &AtomicU64::new(0), FETCH_ID)
				.await;
			assert!(h.log.resets().is_empty(), "{name}: the fill was reset");
			let wire = bytes::Bytes::from(h.log.writes.lock().unwrap().clone());
			let entries = fetch_entries(&mut Decoder::new(&wire, version.into()), version, GroupOrder::Ascending).0;
			let entries: Vec<_> = (entries.iter())
				.map(|(group, _, what)| (*group, what.as_str()))
				.collect();
			assert_eq!(entries, expected, "{name}");

			let last = Location { group: 3, object: 0 };
			let wire = standalone_fetch(&h, start, last, GroupOrder::Ascending).await;
			assert_eq!(
				Decoder::new(&wire, version.into()).varint().unwrap(),
				ietf::RequestError::ID,
				"{name}: a range FETCH is refused"
			);
		}
	}
}
