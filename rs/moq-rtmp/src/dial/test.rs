use super::*;

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn ignored_events_trace_only_the_kind() {
	let command = || {
		ClientSessionResult::RaisedEvent(ClientSessionEvent::UnhandleableAmf0Command {
			command_name: "private-command-marker".into(),
			transaction_id: 1.0,
		})
	};
	let (stream, _peer) = tokio::io::duplex(1024);
	let mut client = Client {
		capabilities: Capabilities::default(),
		stream,
		session: ClientSession::new(ClientSessionConfig::new()),
		work: VecDeque::new(),
		app: "live".into(),
		metadata: crate::metadata::Dropped::new("trace"),
	};
	let origin = moq_tokio::origin::spawn();
	let mut publisher = Publisher::new(&origin, "trace", Default::default()).unwrap();
	let stop = moq_mux::Stop::default();
	client.pull_results([command()], &mut publisher, &stop).await.unwrap();

	let video = ClientSessionResult::RaisedEvent(ClientSessionEvent::VideoDataReceived {
		timestamp: RtmpTimestamp::new(0),
		data: Bytes::from_static(b"private-media-marker"),
	});
	let mut forward = Forward {
		stream: client.stream,
		session: client.session,
		work: [command(), video].into(),
		buffer: Box::default(),
		failed: false,
	};
	forward.flush().await.unwrap();

	assert!(!logs_contain("private-command-marker"));
	assert!(!logs_contain("private-media-marker"));
	assert!(logs_contain("during pull kind=\"UnhandleableAmf0Command\""));
	assert!(logs_contain("during forward kind=\"UnhandleableAmf0Command\""));
	assert!(logs_contain("during forward kind=\"VideoDataReceived\""));
}

/// Of the descriptions ahead of the acceptance, the last one stating a rate is read, and every other
/// counts as discarded.
#[tokio::test(start_paused = true)]
async fn the_last_usable_description_is_kept() {
	let described = |framerate| {
		let mut metadata = kodecs_rtmp::sessions::StreamMetadata::new();
		metadata.video_frame_rate = Some(framerate);
		ClientSessionResult::RaisedEvent(ClientSessionEvent::StreamMetadataReceived { metadata })
	};
	let accepted = ClientSessionResult::RaisedEvent(ClientSessionEvent::PlaybackRequestAccepted);
	let (stream, _peer) = tokio::io::duplex(1024);
	let mut client = Client {
		capabilities: Capabilities::default(),
		stream,
		session: ClientSession::new(ClientSessionConfig::new()),
		work: [described(25.0), described(30.0), described(0.0), accepted].into(),
		app: "live".into(),
		metadata: crate::metadata::Dropped::new("described"),
	};
	client.await_event(Direction::Play).await.unwrap();
	assert_eq!(client.work, [described(30.0)]);
	assert_eq!(client.metadata.count, 2);
}
