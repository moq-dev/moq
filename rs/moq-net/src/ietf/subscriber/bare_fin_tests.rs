use super::*;

async fn check_publish_fin(responses: Vec<u8>, clean: bool) {
	use crate::lite::test_transport::ScriptedSession;
	use crate::transport::poll::Session as _;
	let session = ScriptedSession::eof(responses);
	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), Version::Draft18);
	let mut messages = crate::ietf::request_stream::Messages::new(crate::driver::Transport::new(session.clone()));
	let mut done = ReadPublishDone::default();
	let result =
		kio::wait(|waiter| done.poll(waiter, &mut reader, Version::Draft18, &mut 0, &mut messages, |_| {})).await;
	if clean {
		assert_eq!(result.unwrap().stream_count, 0);
	} else {
		assert!(matches!(result, Err(Error::ProtocolViolation)));
	}
}

fn fin_responses(clean: bool) -> Vec<u8> {
	use crate::coding::Encode;
	let mut responses = Vec::new();
	if clean {
		crate::coding::Encoder::new(&mut responses, Version::Draft18.into())
			.varint(ietf::PublishDone::ID)
			.unwrap();
		ietf::PublishDone {
			status_code: ietf::PublishDoneStatus::TrackEnded.code(),
			stream_count: 0,
			reason_phrase: "done".into(),
		}
		.encode(
			&mut crate::coding::Encoder::new(&mut responses, Version::Draft18.into()),
			Version::Draft18,
		)
		.unwrap();
	}
	responses
}

#[kio::test]
async fn bare_fin_requires_publish_done() {
	for clean in [false, true] {
		check_publish_fin(fin_responses(clean), clean).await;
	}
}

#[kio::test]
#[ignore = "requires Bun; run by just test bare-fin in interop CI"]
async fn bare_fin_interop() {
	for clean in [false, true] {
		let responses = crate::test_interop::fin("moqt-18", false, clean, fin_responses(clean));
		check_publish_fin(responses, clean).await;
	}
}

/// Exercise the subscriber itself, keeping each request open at the peer until
/// its clean end arrives. Both FINs race the drop of the local writer.
async fn request_fins(session: Transport, mut peer: Transport) {
	use crate::model::ProduceTest;

	let version = Version::Draft22;
	let (tasks, _task_set) = TaskSet::new();
	let subscriber = Subscriber::new(SubscriberConfig::test(
		session,
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		version,
		tasks,
	));
	for status in [true, false] {
		let broadcast = crate::broadcast::Info::default().produce();
		let mut dynamic = broadcast.requests();
		let track = broadcast.consume().track("video").unwrap();
		let _info = status.then(|| track.info());
		let _live = (!status).then(|| track.subscribe(None));
		let request = dynamic.requested_track().await.unwrap();
		let mut subscriber = subscriber.clone();
		let serving = kio::clock::sim::spawn(async move {
			subscriber
				.run_subscribe(Path::from_static("room"), dynamic, None, request)
				.await;
		});
		let mut stream = Stream::accept(&mut peer, version).await.unwrap();
		let id = stream.reader.varint().await.unwrap();
		let _body = stream.reader.decode::<ietf::Body>().await.unwrap();
		if status {
			assert_eq!(id, ietf::TrackStatus::ID);
			stream.writer.varint(ietf::TrackStatusOk::ID).await.unwrap();
			stream
				.writer
				.encode(&ietf::TrackStatusOk {
					largest: None,
					properties: Default::default(),
				})
				.await
				.unwrap();
		} else {
			assert_eq!(id, ietf::Subscribe::ID);
			stream.writer.varint(ietf::SubscribeOk::ID).await.unwrap();
			stream
				.writer
				.encode(&ietf::SubscribeOk {
					track_alias: 7,
					largest: None,
					properties: Default::default(),
				})
				.await
				.unwrap();
			stream.writer.varint(ietf::PublishDone::ID).await.unwrap();
			stream
				.writer
				.encode(&ietf::PublishDone {
					status_code: ietf::PublishDoneStatus::TrackEnded.code(),
					stream_count: 0,
					reason_phrase: "done".into(),
				})
				.await
				.unwrap();
		}
		let _closing = stream.writer.closing().unwrap();
		kio::wait(|w| stream.reader.poll_closed(w)).await.unwrap();
		serving.abort();
	}
}

#[kio::test]
async fn memory_request_preserves_fin() {
	let mut config = crate::transport::memory::Config::default();
	config.latency = Duration::from_millis(1);
	let (local, peer) = crate::transport::memory::pair(config);
	request_fins(Transport::new(local), Transport::new(peer)).await;
}

/// QMux handles the handshake, stream state and framing. Only the link between
/// the two drivers is simulated, passing complete records on the kio executor.
struct Records {
	send: kio::Queue<bytes::Bytes>,
	recv: kio::Queue<bytes::Bytes>,
}

impl qmux::transport::Transport for Records {
	fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<bytes::Bytes, qmux::Error>> {
		self.recv.poll_pop(waiter).map(|record| Ok(record.unwrap()))
	}

	fn poll_ready(&mut self, _: &kio::Waiter) -> Poll<Result<(), qmux::Error>> {
		Poll::Ready(Ok(()))
	}

	fn send(&mut self, record: bytes::Bytes) -> Result<(), qmux::Error> {
		self.send.try_push(record).unwrap();
		Ok(())
	}

	fn poll_flush(&mut self, _: &kio::Waiter) -> Poll<Result<(), qmux::Error>> {
		Poll::Ready(Ok(()))
	}

	fn poll_close(&mut self, _: &kio::Waiter) -> Poll<Result<(), qmux::Error>> {
		Poll::Ready(Ok(()))
	}
}

#[kio::test]
async fn qmux_request_preserves_fin() {
	let send = kio::Queue::new();
	let recv = kio::Queue::new();
	let client = Records {
		send: send.clone(),
		recv: recv.clone(),
	};
	let server = Records { send: recv, recv: send };
	let (client, server) = futures_util::future::join(
		qmux::Session::connect(client, Default::default()),
		qmux::Session::accept(server, Default::default()),
	)
	.await;
	let (local, outgoing) = client.unwrap();
	let (peer, incoming) = server.unwrap();
	let outgoing = kio::clock::sim::spawn(outgoing);
	let incoming = kio::clock::sim::spawn(incoming);
	request_fins(Transport::new(local), Transport::new(peer)).await;
	outgoing.abort();
	incoming.abort();
}
