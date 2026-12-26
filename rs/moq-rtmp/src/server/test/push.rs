//! What a push selects for the ingest it dials, which these tests serve with this crate's server.

use super::*;

// AV1 on track zero and H.264 on track one.
const VIDEO: &[&[u8]] = &[
	b"\x90av01\x81\x08\x0c\x00",
	b"\x96\x00avc1\x01\x01\x42\xc0\x1f\xff\xe1\x00\x04\x67\x42\xc0\x1f\x01\x00\x04\x68\xce\x3c\x80",
	b"\x93av01\x12\x00\x34\x56",
	b"\x96\x01avc1\x01\x00\x00\x00\x00\x00\x00\x05\x65\x88\x84\x21\x00",
];

/// Push `videos` to an ingest advertising the enhanced codec `advertised`, returning how the push
/// ended and what the ingest received.
async fn push(videos: &[&[u8]], advertised: Option<&str>) -> (Result<()>, Vec<bytes::Bytes>) {
	let origin = moq_tokio::origin::spawn();
	let (_route, importer, mut catalog) = publish_flv(&origin, moq_net::Identity::random(), videos);
	let _finished = importer.finish().unwrap();
	catalog.finish().unwrap();
	let consumer = origin.consume();
	let broadcast = consumer.request("live/cam0", None).await.unwrap();
	let source = moq_mux::Source::new(consumer, broadcast);
	let (client, server) = pipe();
	let send = async {
		let url = "rtmp://localhost/live".parse().unwrap();
		let client = crate::Client::with_stream(client, &url).await.unwrap();
		client.publish(crate::Push::new("cam", source)).await
	};
	let receive = async {
		let properties = advertised.map(|codec| {
			let map = HashMap::from([(codec.to_string(), Amf0Value::Number(FOURCC_CAN_FORWARD))]);
			("videoFourCcInfoMap".to_string(), Amf0Value::Object(map))
		});
		let peer = "127.0.0.1:1935".parse().unwrap();
		let request = accept_until_request(server, peer, properties.into_iter().collect()).await;
		let Some(Request::Publish(request)) = request.unwrap() else {
			panic!("expected publish");
		};
		let mut stream = request.open().await.unwrap();
		let mut messages = Vec::new();
		while let Some(message) = stream.next().await.unwrap() {
			messages.push(message.data);
		}
		messages
	};
	tokio::join!(send, receive)
}

/// A push sends the ingest the best codec it takes: H.264 to one advertising none, and nothing at
/// all when none fits or the broadcast ended before its media.
#[tokio::test(start_paused = true)]
async fn a_push_sends_what_the_ingest_takes() {
	let classic: &[&[u8]] = &[&[0x17, 0], &[0x17, 1]];
	let av1: &[&[u8]] = &[b"\x90av01", b"\x91av01"];
	for (videos, advertised, supported, expected) in [
		(VIDEO, None, true, classic),
		(VIDEO, Some("av01"), true, av1),
		(VIDEO, Some("vp09"), false, &[]),
		(&[], None, true, &[]),
	] {
		let (result, messages) = push(videos, advertised).await;
		match supported {
			true => result.unwrap(),
			false => assert!(matches!(result, Err(crate::Error::Unsupported(_))), "{result:?}"),
		}
		assert_eq!(messages.len(), expected.len(), "{advertised:?}: {messages:?}");
		for (message, prefix) in messages.iter().zip(expected) {
			assert!(message.starts_with(prefix), "{advertised:?}: {message:?}");
		}
	}
}
