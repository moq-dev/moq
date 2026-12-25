use super::*;
use crate::frame::Frame;
use crate::model::ProduceTest as _;
use crate::transport::memory;

const TIMEOUT: Duration = Duration::from_secs(1);

type PeerStream = Stream<Transport, Version>;

/// A subscriber listing `broadcast` over a raw peer that plays the publisher.
struct Harness {
	subscriber: Subscriber,
	peer: memory::Session,
	tracks: crate::broadcast::Tracks,
	listening: Listening,
	version: Version,
	_broadcast: crate::broadcast::Producer,
	_driver: kio::clock::sim::JoinHandle<()>,
}

async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

fn harness(version: Version) -> Harness {
	harness_with(version, memory::Config::default())
}

fn harness_with(version: Version, config: memory::Config) -> Harness {
	let (session, peer) = memory::pair(config);
	let (tasks, mut task_set) = TaskSet::new();
	let driver = kio::clock::sim::spawn(async move { kio::wait(|waiter| task_set.poll(waiter)).await });
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	let broadcast = crate::broadcast::Info::default().produce();
	let lister = Arc::new(broadcast.requests().lister().unwrap());
	let tracks = broadcast.consume().tracks().unwrap();
	let listening = subscriber.listen(crate::Path::from_static("bcast"), lister);
	Harness {
		subscriber,
		peer,
		tracks,
		listening,
		version,
		_broadcast: broadcast,
		_driver: driver,
	}
}

async fn read(stream: &mut PeerStream) -> (u64, ietf::Body) {
	let read = async {
		let id = stream.reader.varint().await.unwrap();
		(id, stream.reader.decode::<ietf::Body>().await.unwrap())
	};
	kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("the subscriber sent nothing")
}

/// One message in one write, so a peer holding one message per stream still delivers it.
async fn write<'m, M: ietf::Message<'m> + std::fmt::Debug>(stream: &mut PeerStream, id: u64, msg: &M) {
	stream.writer.buffer_message(id, msg).unwrap();
	kio::wait(|waiter| stream.writer.poll_flush(waiter)).await.unwrap();
	settle().await;
}

/// The next listing event as `+name`, `-name`, or `synced`; `None` while pending.
fn event(tracks: &mut crate::broadcast::Tracks) -> Option<String> {
	match tracks.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(crate::broadcast::TracksEvent::Added { name, .. }))) => Some(format!("+{name}")),
		Poll::Ready(Ok(Some(crate::broadcast::TracksEvent::Removed { name, .. }))) => Some(format!("-{name}")),
		Poll::Ready(Ok(Some(crate::broadcast::TracksEvent::Finished { name, .. }))) => Some(format!("~{name}")),
		Poll::Ready(Ok(Some(crate::broadcast::TracksEvent::Synced))) => Some("synced".into()),
		Poll::Ready(other) => Some(format!("{other:?}")),
		Poll::Pending => None,
	}
}

impl Harness {
	/// Accept the SUBSCRIBE_TRACKS and establish it.
	async fn establish(&mut self) -> PeerStream {
		let mut stream = kio::clock::timeout(
			TIMEOUT,
			Stream::accept(&mut crate::driver::Transport::new(self.peer.clone()), self.version),
		)
		.await
		.expect("no SUBSCRIBE_TRACKS")
		.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::SubscribeTracks::ID);
		let msg: ietf::SubscribeTracks = body.message(self.version).unwrap();
		assert_eq!(msg.prefix.as_str(), "bcast");
		assert!(!msg.forward, "the listing asks for every track's objects");
		let ok = ietf::RequestOk {
			active: None,
			largest: None,
		};
		write(&mut stream, ietf::RequestOk::ID, &ok).await;
		assert_eq!(event(&mut self.tracks).as_deref(), Some("synced"));
		stream
	}

	/// PUBLISH `name` paused, returning the stream once the subscriber holds it.
	async fn publish(&mut self, name: &str, request_id: u64) -> PeerStream {
		let (stream, id, _) = self.offer(offered("bcast", name, request_id)).await;
		assert!(
			[ietf::RequestOk::ID, ietf::PublishOk::ID].contains(&id),
			"PUBLISH refused: {id:#x}"
		);
		stream
	}

	/// A reader of `name`, served by the subscriber as a broadcast's request would be.
	async fn read_track(
		&mut self,
		name: &str,
	) -> (
		crate::track::Consumer,
		kio::Pending<crate::track::Subscribing>,
		kio::clock::sim::JoinHandle<()>,
	) {
		let mut dynamic = self._broadcast.requests();
		let track = self._broadcast.consume().track(name).unwrap();
		let reader = track.subscribe(None);
		let request = dynamic.requested_track().await.expect("no track requested");
		let mut subscriber = self.subscriber.clone();
		let serving = kio::clock::sim::spawn(async move {
			subscriber
				.run_subscribe(Path::from_static("bcast"), dynamic, None, request)
				.await;
		});
		(track, reader, serving)
	}

	/// Resume the held `video` for a reader, returning it once accepted.
	async fn resume(
		&mut self,
		video: &mut PeerStream,
	) -> (
		crate::track::Consumer,
		crate::track::Subscriber,
		kio::clock::sim::JoinHandle<()>,
	) {
		let (track, reader, serving) = self.read_track("video").await;
		let (id, body) = read(video).await;
		assert_eq!(id, ietf::SubscribeUpdate::ID, "not resumed");
		let resume: ietf::SubscribeUpdate = body.message(self.version).unwrap();
		assert_eq!(resume.forward, Some(true));
		let ok = ietf::RequestOk {
			active: None,
			largest: None,
		};
		write(video, ietf::RequestOk::ID, &ok).await;
		let reader = kio::clock::timeout(TIMEOUT, reader)
			.await
			.expect("never accepted")
			.unwrap();
		(track, reader, serving)
	}

	/// Resume the held `video` for a reader, then let it go so the subscription pauses.
	async fn resume_and_pause(
		&mut self,
		video: &mut PeerStream,
	) -> (crate::track::Consumer, kio::clock::sim::JoinHandle<()>) {
		let (track, reader, serving) = self.resume(video).await;
		drop(reader);
		let (id, body) = read(video).await;
		assert_eq!(id, ietf::SubscribeUpdate::ID, "not paused");
		let pause: ietf::SubscribeUpdate = body.message(self.version).unwrap();
		assert_eq!(pause.forward, Some(false));
		settle().await;
		(track, serving)
	}

	/// Send `publish`, returning the answer.
	async fn offer(&mut self, publish: ietf::Publish<'_>) -> (PeerStream, u64, ietf::Body) {
		let mut stream = Stream::open(&crate::driver::Transport::new(self.peer.clone()), self.version)
			.await
			.unwrap();
		stream.writer.encode_message(&publish).await.unwrap();

		let mut ours = Stream::accept(&mut self.subscriber.session.clone(), self.version)
			.await
			.unwrap();
		let id = ours.reader.varint().await.unwrap();
		assert_eq!(id, ietf::Publish::ID);
		let body: ietf::Body = ours.reader.decode().await.unwrap();
		let subscriber = self.subscriber.clone();
		let version = self.version;
		kio::clock::sim::spawn(async move {
			let msg = body.message::<ietf::Publish>(version).unwrap().into_owned();
			let mut serve = ServePublish::new(subscriber, ours, msg);
			let _ = kio::wait(|waiter| serve.poll(waiter)).await;
		});
		let (id, body) = read(&mut stream).await;
		(stream, id, body)
	}
}

/// Readers coming and going while the peer withholds credit on a held track never pile
/// updates up behind it: the held subscription is handed over only once its pause is out,
/// and a reader leaving meanwhile stops waiting for it.
#[kio::test]
async fn churn_under_withheld_credit_buffers_one_resume_and_pause() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// One message in flight per stream, so a peer that stops reading withholds credit.
		let config = {
			let mut config = memory::Config::default();
			config.stream_buffer = 0;
			config
		};
		let mut h = harness_with(version, config);
		let _listing = h.establish().await;
		let mut video = h.publish("video", 1).await;

		for _ in 0..3 {
			let (track, reader, serving) = h.read_track("video").await;
			settle().await;
			drop(reader);
			drop(track);
			kio::clock::timeout(TIMEOUT, serving)
				.await
				.unwrap_or_else(|_| panic!("{version}: the abandoned resume stayed alive"))
				.unwrap();
		}

		let mut updates = Vec::new();
		while let Ok(Ok(id)) = kio::clock::timeout(TIMEOUT, video.reader.varint()).await {
			let body: ietf::Body = video.reader.decode().await.unwrap();
			assert_eq!(id, ietf::SubscribeUpdate::ID, "{version}");
			updates.push(body.message::<ietf::SubscribeUpdate>(version).unwrap().forward);
		}
		assert_eq!(updates, [Some(true), Some(false)], "{version}");
	}
}

/// A paused PUBLISH of `name` in `namespace`, aliased by its request ID.
fn offered<'a>(namespace: &'a str, name: &'a str, request_id: u64) -> ietf::Publish<'a> {
	ietf::Publish {
		authorization_token: None,
		request_id: RequestId(request_id),
		track_namespace: Path::new(namespace).unwrap(),
		track_name: name.into(),
		track_alias: request_id,
		largest_location: None,
		forward: false,
		properties: ietf::Properties::default(),
		subscriber_priority: None,
		group_order: None,
		filter: None,
	}
}

/// One SUBSCRIBE_TRACKS covers each nesting chain, since the peer refuses an overlapping
/// prefix: a nested listing reuses the broader request, and a broader one cancels the
/// nested requests and goes out only once they have left the wire.
#[test]
fn overlapping_listings_share_one_request() {
	let broadcasts: Vec<_> = (0..5).map(|_| crate::broadcast::Info::default().produce()).collect();
	let lister = |i: usize| Arc::new(broadcasts[i].requests().lister().unwrap());
	let live = |listings: &Listings| listings.requests.values().filter(|r| r.live.is_some()).count();

	let mut listings = Listings::default();
	let (_, _, outer) = listings.listen(Path::from_static("a"), lister(0));
	assert!(
		outer.is_some_and(|outer| outer.blockers.is_empty()),
		"the first listing waits"
	);
	let (_, _, nested) = listings.listen(Path::from_static("a/b"), lister(1));
	assert!(nested.is_none(), "a nested listing asked again");
	assert_eq!(live(&listings), 1);

	let mut listings = Listings::default();
	for (i, path) in ["a/b", "a/c"].into_iter().enumerate() {
		let (_, _, nested) = listings.listen(Path::new(path).unwrap(), lister(2 + i));
		assert!(nested.is_some_and(|nested| nested.blockers.is_empty()), "{path}");
	}
	let (_, _, outer) = listings.listen(Path::from_static("a"), lister(4));
	assert_eq!(outer.expect("the broader listing asks").blockers.len(), 2);
	assert_eq!(live(&listings), 1, "the nested requests stand beside it");
}

/// The error code a refused PUBLISH answered with.
fn refusal(id: u64, body: &ietf::Body, version: Version) -> u64 {
	assert_eq!(id, ietf::RequestError::ID, "accepted");
	body.message::<ietf::RequestError>(version).unwrap().error_code
}

/// A PUBLISH no listing asked for stays refused, and one for a track already held is
/// redundant: DUPLICATE_SUBSCRIPTION on draft-18, which allows one subscription per
/// track, and UNINTERESTED after.
#[kio::test]
async fn an_unasked_or_redundant_publish_is_refused() {
	for (version, duplicate) in [
		(Version::Draft18, 0x19),
		(Version::Draft22, 0x20),
		(Version::Draft23, 0x20),
	] {
		let mut h = harness(version);
		let _listing = h.establish().await;
		let (_, id, body) = h.offer(offered("other", "video", 1)).await;
		assert_eq!(refusal(id, &body, version), 0x3, "{version}: unsolicited");
		let _video = h.publish("video", 3).await;
		let (_, id, body) = h.offer(offered("bcast", "video", 5)).await;
		assert_eq!(refusal(id, &body, version), duplicate, "{version}: redundant");
	}
}

/// A PUBLISH over the listed-track limit is refused as EXCESSIVE_LOAD, which may pass once
/// the peer unlists a track, so it invites a retry (draft-18 section 10.6.2).
#[kio::test]
async fn an_over_limit_publish_invites_a_retry() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut h = harness(version);
		h.subscriber.tracks = crate::session::Slots::new(0);
		let _listing = h.establish().await;
		let (_, id, body) = h.offer(offered("bcast", "video", 1)).await;
		assert_eq!(id, ietf::RequestError::ID, "{version}: accepted");
		let refused: ietf::RequestError = body.message(version).unwrap();
		assert_eq!(refused.error_code, request::EXCESSIVE_LOAD, "{version}");
		assert_eq!(
			refused.retry_interval,
			crate::auth::RETRY_INITIAL.as_millis() as u64,
			"{version}"
		);
	}
}

/// Listed tracks draw on their own cap, not the session's announce cap: a peer that may
/// announce nothing more still lists tracks.
#[kio::test]
async fn a_full_announce_cap_still_lists_tracks() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut h = harness(version);
		h.subscriber.announces = crate::session::Slots::new(0);
		let _listing = h.establish().await;
		let _video = h.publish("video", 1).await;
	}
}

/// A PUBLISH_DONE with TRACK_ENDED unlists the track as finished, and the listing stands.
#[kio::test]
async fn a_track_ended_publish_finishes_the_track() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	assert_eq!(event(&mut h.tracks).as_deref(), Some("+video"));

	let done = ietf::PublishDone {
		status_code: ietf::PublishDoneStatus::TrackEnded.code(),
		stream_count: 0,
		reason_phrase: "".into(),
	};
	write(&mut video, ietf::PublishDone::ID, &done).await;
	assert_eq!(event(&mut h.tracks).as_deref(), Some("~video"));
	assert!(h.listening.poll_failed(&kio::Waiter::noop()).is_pending());
}

/// Any other PUBLISH_DONE, INTERNAL_ERROR included, fails the listing rather than hide a
/// track that may be live.
#[kio::test]
async fn another_publish_done_fails_the_listing() {
	let version = Version::Draft22;
	for (status, expected) in [
		(
			ietf::PublishDoneStatus::Unauthorized,
			Error::Stream(crate::StreamError::Unauthorized),
		),
		(ietf::PublishDoneStatus::InternalError, Error::Remote(0)),
	] {
		let mut h = harness(version);
		let _listing = h.establish().await;
		let mut video = h.publish("video", 1).await;
		assert_eq!(event(&mut h.tracks).as_deref(), Some("+video"));

		let done = ietf::PublishDone {
			status_code: status.code(),
			stream_count: 0,
			reason_phrase: "".into(),
		};
		write(&mut video, ietf::PublishDone::ID, &done).await;
		match h.listening.poll_failed(&kio::Waiter::noop()) {
			Poll::Ready(err) => assert_eq!(err.to_string(), expected.to_string(), "{status:?}"),
			Poll::Pending => panic!("{status:?}: the listing stood"),
		}
	}
}

/// A resumed listed track ending any way but TRACK_ENDED fails the listing, even a
/// clean SUBSCRIPTION_ENDED (draft 18), which says nothing of the track itself.
#[kio::test]
async fn a_resumed_track_ending_otherwise_fails_the_listing() {
	let version = Version::Draft18;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	assert_eq!(event(&mut h.tracks).as_deref(), Some("+video"));

	let (_track, _reader, _serving) = h.resume(&mut video).await;
	assert!(h.listening.poll_failed(&kio::Waiter::noop()).is_pending());

	// SUBSCRIPTION_ENDED, which draft 18 registers.
	let done = ietf::PublishDone {
		status_code: 0x3,
		stream_count: 0,
		reason_phrase: "".into(),
	};
	write(&mut video, ietf::PublishDone::ID, &done).await;
	// The subscription waits out its data streams before it ends.
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert!(h.listening.poll_failed(&kio::Waiter::noop()).is_ready());
}

/// A skipped track is listed through a paused SUBSCRIBE of ours, once it answers.
#[kio::test]
async fn a_skipped_track_lists_once_its_paused_subscribe_answers() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut h = harness(version);
		let mut listing = h.establish().await;
		let skipped = ietf::PublishSkipped {
			suffix: Path::from_static(""),
			track_name: "audio".into(),
		};
		write(&mut listing, ietf::PublishSkipped::ID, &skipped).await;
		assert_eq!(event(&mut h.tracks), None, "{version}: listed before it answered");

		let mut stream = kio::clock::timeout(
			TIMEOUT,
			Stream::accept(&mut crate::driver::Transport::new(h.peer.clone()), version),
		)
		.await
		.expect("no paused SUBSCRIBE")
		.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::Subscribe::ID, "{version}");
		let msg: ietf::Subscribe = body.message(version).unwrap();
		assert_eq!(msg.track_name, "audio", "{version}");
		assert_eq!(
			msg.group_order,
			crate::track::Order::default().into(),
			"{version}: the order a reader gets by default"
		);
		assert!(!msg.forward, "{version}: the SUBSCRIBE forwards");

		let ok = ietf::SubscribeOk {
			track_alias: 3,
			largest: None,
			properties: ietf::Properties {
				timescale: Some(crate::Timescale::MILLI),
				..Default::default()
			},
		};
		write(&mut stream, ietf::SubscribeOk::ID, &ok).await;
		assert_eq!(event(&mut h.tracks).as_deref(), Some("+audio"), "{version}");
	}
}

/// A refused paused SUBSCRIBE fails the listing.
#[kio::test]
async fn a_refused_paused_subscribe_fails_the_listing() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let mut listing = h.establish().await;
	let skipped = ietf::PublishSkipped {
		suffix: Path::from_static(""),
		track_name: "audio".into(),
	};
	write(&mut listing, ietf::PublishSkipped::ID, &skipped).await;
	let mut stream = kio::clock::timeout(
		TIMEOUT,
		Stream::accept(&mut crate::driver::Transport::new(h.peer.clone()), version),
	)
	.await
	.expect("no paused SUBSCRIBE")
	.unwrap();
	let _ = read(&mut stream).await;
	let refused = ietf::RequestError {
		error_code: 0x3,
		reason_phrase: "".into(),
		retry_interval: 0,
	};
	write(&mut stream, ietf::RequestError::ID, &refused).await;
	assert!(matches!(
		h.listening.poll_failed(&kio::Waiter::noop()),
		Poll::Ready(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// A listed PUBLISH whose properties we cannot take fails the listing: the peer sends
/// nothing else for that track, so a listing left standing would silently miss it.
#[kio::test]
async fn an_unsupported_publish_fails_the_listing() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let compressed = ietf::Publish {
		properties: ietf::Properties {
			compress: true,
			..Default::default()
		},
		..offered("bcast", "video", 1)
	};
	let (_, id, _) = h.offer(compressed).await;
	assert_eq!(id, ietf::RequestError::ID, "accepted");
	assert!(matches!(
		h.listening.poll_failed(&kio::Waiter::noop()),
		Poll::Ready(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// On draft-22 a PUBLISH that forwards contradicts the paused listing it answers, and
/// nothing we send can pause it: it is refused and the listing fails, rather than have its
/// objects refused unseen. On draft-18 our PUBLISH_OK pauses it.
#[kio::test]
async fn a_forwarding_publish_fails_the_listing_on_draft_22() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut h = harness(version);
		let _listing = h.establish().await;
		let forwarding = ietf::Publish {
			forward: true,
			..offered("bcast", "video", 1)
		};
		let (_, id, _) = h.offer(forwarding).await;
		let failed = h.listening.poll_failed(&kio::Waiter::noop());
		match version {
			Version::Draft18 => {
				assert_ne!(id, ietf::RequestError::ID, "{version}: refused");
				assert!(failed.is_pending(), "{version}: {failed:?}");
			}
			_ => {
				assert_eq!(id, ietf::RequestError::ID, "{version}: accepted");
				assert!(
					matches!(failed, Poll::Ready(Error::Stream(crate::StreamError::NotSupported))),
					"{version}: {failed:?}"
				);
			}
		}
	}
}

/// A copy that learned DYNAMIC_GROUPS keeps it through a draft-22 resume that opts out of
/// the properties, so once that subscription pauses as the listing's entry, the
/// REQUEST_UPDATE resuming it still carries the group a join asked for.
#[kio::test]
async fn a_paused_resume_that_opted_out_keeps_dynamic_groups() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let mut listing = h.establish().await;
	let accept = |peer: memory::Session| async move {
		let mut stream = kio::clock::timeout(TIMEOUT, Stream::accept(&mut Transport::new(peer), version))
			.await
			.expect("no SUBSCRIBE")
			.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::Subscribe::ID);
		let msg: ietf::Subscribe = body.message(version).unwrap();
		(stream, msg.properties_wanted, msg.new_group)
	};
	let subscribe_ok = |dynamic_groups| ietf::SubscribeOk {
		track_alias: 3,
		largest: Some(ietf::Location { group: 5, object: 0 }),
		properties: ietf::Properties {
			dynamic_groups,
			..Default::default()
		},
	};
	let answer = ietf::RequestOk {
		active: None,
		largest: None,
	};

	// The first answer declares DYNAMIC_GROUPS, and group 5 lands with a delta.
	let (track, first, _serving) = h.read_track("video").await;
	let (mut stream, wanted, _) = accept(h.peer.clone()).await;
	assert!(wanted);
	write(&mut stream, ietf::SubscribeOk::ID, &subscribe_ok(true)).await;
	let first = kio::clock::timeout(TIMEOUT, first)
		.await
		.expect("never accepted")
		.unwrap();
	let copy = h
		.subscriber
		.state
		.lock()
		.subscribes
		.values()
		.next()
		.unwrap()
		.producer
		.clone()
		.unwrap();
	let mut group = copy.create_empty(crate::model::group::Info { start: 5 }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), b"key".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), b"delta".as_slice()))
		.unwrap();

	// A join past the ratio asks for group 6, which stays outstanding.
	let join = track.subscribe(None).await.unwrap();
	settle().await;
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	assert_eq!(
		body.message::<ietf::SubscribeUpdate>(version).unwrap().new_group,
		Some(6)
	);
	write(&mut stream, ietf::RequestOk::ID, &answer).await;

	// Everyone leaves, and the copy lingers.
	drop((first, join));
	settle().await;

	// A returning reader resumes it, opting out of the properties: the answer has none.
	let reader = track.subscribe(None);
	let (mut stream, wanted, new_group) = accept(h.peer.clone()).await;
	assert!(!wanted, "the resume opts out");
	assert_eq!(new_group, Some(6));
	write(&mut stream, ietf::SubscribeOk::ID, &subscribe_ok(false)).await;
	let reader = kio::clock::timeout(TIMEOUT, reader)
		.await
		.expect("never accepted")
		.unwrap();

	// Skipped in the listing, so this subscription becomes the entry and pauses.
	let skipped = ietf::PublishSkipped {
		suffix: Path::from_static(""),
		track_name: "video".into(),
	};
	write(&mut listing, ietf::PublishSkipped::ID, &skipped).await;
	assert_eq!(event(&mut h.tracks).as_deref(), Some("+video"));
	drop(reader);
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID, "not paused");
	assert_eq!(
		body.message::<ietf::SubscribeUpdate>(version).unwrap().forward,
		Some(false)
	);
	write(&mut stream, ietf::RequestOk::ID, &answer).await;

	// The resume still asks for group 6, since the track declared DYNAMIC_GROUPS.
	let _reader = track.subscribe(None);
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID, "not resumed");
	let resume: ietf::SubscribeUpdate = body.message(version).unwrap();
	assert_eq!(resume.forward, Some(true));
	assert_eq!(resume.new_group, Some(6), "the pause forgot DYNAMIC_GROUPS");
}

/// A listed track that finishes before its resume is answered goes back to lingering, and
/// its waiting reader SUBSCRIBEs: the idle copy cannot place the end, which the SUBSCRIBE
/// learns, rather than abort a clean finish.
#[kio::test]
async fn a_track_ending_before_its_resume_resubscribes() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	let (track, _serving) = h.resume_and_pause(&mut video).await;

	let _reader = track.subscribe(None);
	let (id, body) = read(&mut video).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID, "not resumed");
	assert_eq!(
		body.message::<ietf::SubscribeUpdate>(version).unwrap().forward,
		Some(true)
	);
	let done = ietf::PublishDone {
		status_code: ietf::PublishDoneStatus::TrackEnded.code(),
		stream_count: 0,
		reason_phrase: "".into(),
	};
	write(&mut video, ietf::PublishDone::ID, &done).await;
	assert!(
		h.listening.poll_failed(&kio::Waiter::noop()).is_pending(),
		"TRACK_ENDED failed the listing"
	);

	let mut stream = kio::clock::timeout(
		TIMEOUT,
		Stream::accept(&mut crate::driver::Transport::new(h.peer.clone()), version),
	)
	.await
	.expect("the copy did not SUBSCRIBE")
	.unwrap();
	let (id, _) = read(&mut stream).await;
	assert_eq!(id, ietf::Subscribe::ID);
}

/// Resuming a held track sends a range, so once the peer refused one on any track, a reader
/// takes a new SUBSCRIBE instead: after the held subscription is cancelled, since draft-18
/// allows one per track.
#[kio::test]
async fn a_peer_refusing_range_updates_is_not_resumed() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut h = harness(version);
		let _listing = h.establish().await;
		let mut video = h.publish("video", 1).await;
		h.subscriber.state.lock().refuses_ranges = true;

		let (_track, reader, _serving) = h.read_track("video").await;
		assert!(
			!matches!(video.reader.varint_maybe().await, Ok(Some(_))),
			"{version}: the held subscription is cancelled, not resumed"
		);
		let accept = async {
			loop {
				let mut peer = crate::driver::Transport::new(h.peer.clone());
				let mut stream = Stream::accept(&mut peer, version).await.unwrap();
				if read(&mut stream).await.0 == ietf::Subscribe::ID {
					return stream;
				}
			}
		};
		let mut stream = kio::clock::timeout(TIMEOUT, accept).await.expect("no SUBSCRIBE");
		let ok = ietf::SubscribeOk {
			track_alias: 7,
			largest: None,
			properties: Default::default(),
		};
		write(&mut stream, ietf::SubscribeOk::ID, &ok).await;
		kio::clock::timeout(TIMEOUT, reader)
			.await
			.expect("never accepted")
			.unwrap();
	}
}

/// A paused track's upstream failing aborts the copy a reader left lingering, rather
/// than leave it open with nothing upstream.
#[kio::test]
async fn a_paused_track_failing_aborts_its_lingering_copy() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	let (track, serving) = h.resume_and_pause(&mut video).await;
	assert!(!serving.is_finished(), "the copy did not linger");

	let done = ietf::PublishDone {
		status_code: ietf::PublishDoneStatus::InternalError.code(),
		stream_count: 0,
		reason_phrase: "".into(),
	};
	write(&mut video, ietf::PublishDone::ID, &done).await;
	assert!(serving.is_finished(), "the copy outlived its upstream");
	drop(track);
}

/// The answer a pause owes is decoded like any other, so a malformed one closes the
/// session rather than count as an answer.
#[kio::test]
async fn a_malformed_pause_answer_closes_the_session() {
	let version = Version::Draft22;
	let mut h = harness(version);
	let _listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	let (_track, _serving) = h.resume_and_pause(&mut video).await;

	// A REQUEST_OK with no parameters, then a trailing byte.
	video.writer.varint(ietf::RequestOk::ID).await.unwrap();
	video
		.writer
		.write_all(&mut &[0x00, 0x02, 0x00, 0xff][..])
		.await
		.unwrap();
	let peer = h.peer.clone();
	let closed = kio::wait(move |waiter| crate::transport::poll::Session::poll_closed(&peer, waiter));
	kio::clock::timeout(TIMEOUT, closed)
		.await
		.expect("the session stayed up");
}

/// A peer that refuses SUBSCRIBE_TRACKS, resets it, or never answers it fails at most
/// that listing: a plain SUBSCRIBE still goes out and is accepted on the session.
#[kio::test]
async fn a_peer_not_answering_the_listing_still_serves_subscribe() {
	let version = Version::Draft22;
	for case in ["refused", "reset", "silent"] {
		let mut h = harness(version);
		let mut listing = kio::clock::timeout(
			TIMEOUT,
			Stream::accept(&mut crate::driver::Transport::new(h.peer.clone()), version),
		)
		.await
		.expect("no SUBSCRIBE_TRACKS")
		.unwrap();
		let (id, _) = read(&mut listing).await;
		assert_eq!(id, ietf::SubscribeTracks::ID);
		let _held = match case {
			"refused" => {
				let refused = ietf::RequestError {
					error_code: 0x3,
					reason_phrase: "".into(),
					retry_interval: 0,
				};
				write(&mut listing, ietf::RequestError::ID, &refused).await;
				None
			}
			"reset" => {
				let Stream { writer, reader } = listing;
				writer.abort(&Error::Stream(crate::StreamError::Cancel));
				settle().await;
				Some(reader)
			}
			_ => {
				settle().await;
				Some(listing.reader)
			}
		};
		let failed = h.listening.poll_failed(&kio::Waiter::noop());
		match case {
			"refused" => assert!(
				matches!(failed, Poll::Ready(Error::Stream(crate::StreamError::NotSupported))),
				"{case}: {failed:?}"
			),
			"reset" => assert!(failed.is_ready(), "{case}: the listing stood"),
			_ => assert!(failed.is_pending(), "{case}: the listing failed"),
		}

		let (_track, reader, _serving) = h.read_track("video").await;
		let mut stream = kio::clock::timeout(
			TIMEOUT,
			Stream::accept(&mut crate::driver::Transport::new(h.peer.clone()), version),
		)
		.await
		.expect("no SUBSCRIBE")
		.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::Subscribe::ID, "{case}");
		let msg: ietf::Subscribe = body.message(version).unwrap();
		assert!(msg.forward, "{case}: a paused SUBSCRIBE");
		let ok = ietf::SubscribeOk {
			track_alias: 7,
			largest: None,
			properties: ietf::Properties::default(),
		};
		write(&mut stream, ietf::SubscribeOk::ID, &ok).await;
		kio::clock::timeout(TIMEOUT, reader)
			.await
			.expect("never accepted")
			.unwrap_or_else(|err| panic!("{case}: {err}"));
	}
}

/// Dropping the listing cancels its SUBSCRIBE_TRACKS: FIN on draft-18, RESET_STREAM on
/// draft-22, where a FIN is no cancel. The held PUBLISHes are let go with it.
#[kio::test]
async fn dropping_the_listing_cancels_it() {
	let version = Version::Draft18;
	let mut h = harness(version);
	let mut listing = h.establish().await;
	let mut video = h.publish("video", 1).await;
	drop(h.listening);
	settle().await;
	let ended = kio::clock::timeout(TIMEOUT, listing.reader.varint_maybe())
		.await
		.expect("the listing stayed open");
	match version {
		Version::Draft18 => assert!(matches!(ended, Ok(None)), "{version}: {ended:?}"),
		_ => assert!(ended.is_err(), "{version}: {ended:?}"),
	}
	let ended = kio::clock::timeout(TIMEOUT, video.reader.varint_maybe())
		.await
		.expect("the PUBLISH stayed held");
	assert!(!matches!(ended, Ok(Some(_))), "{version}: {ended:?}");
}
