use super::*;

// AV1 on track zero and H.264 on track one.
const VIDEO: &[&[u8]] = &[
	b"\x90av01\x81\x08\x0c\x00",
	b"\x95\x00avc1\x01\x01\x42\xc0\x1f\xff\xe1\x00\x04\x67\x42\xc0\x1f\x01\x00\x04\x68\xce\x3c\x80",
	b"\x93av01\x12\x00\x34\x56",
	b"\x95\x01avc1\x01\x00\x00\x00\x00\x00\x00\x05\x65\x88\x84\x21\x00",
];

async fn push(tags: &[&[u8]], video: Option<&str>) -> (Result<()>, Vec<bytes::Bytes>) {
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("cam", Default::default()).unwrap();
	let mut catalog =
		moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default()).unwrap();
	let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());
	importer.decode(&flv::file_header()).unwrap();
	for body in tags {
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, body)).unwrap();
	}
	let _finished = importer.finish().unwrap();
	catalog.finish().unwrap();
	let consumer = origin.consume();
	let broadcast = consumer.request("cam", None).await.unwrap();
	let source = moq_mux::Source::new(consumer, broadcast);
	let (client, server) = tokio::io::duplex(64 * 1024);
	let send = async {
		let url = "rtmp://localhost/live".parse().unwrap();
		let client = crate::Client::with_stream(client, &url).await.unwrap();
		client.publish(crate::Push::new("cam", source)).await
	};
	let receive = async {
		let properties = match video {
			Some(codec) => {
				let map = HashMap::from([(codec.to_string(), Amf0Value::Number(FOURCC_CAN_FORWARD))]);
				HashMap::from([("videoFourCcInfoMap".into(), Amf0Value::Object(map))])
			}
			None => HashMap::new(),
		};
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(request)) = accept_until_request(server, peer, properties).await.unwrap() else {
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

#[tokio::test(start_paused = true)]
async fn classic_ingest_gets_h264() {
	let (result, messages) = push(VIDEO, None).await;
	result.unwrap();
	assert!(messages[0].starts_with(&[0x17, 0]));
	assert!(messages[1].starts_with(&[0x17, 1]));
}

#[tokio::test(start_paused = true)]
async fn enhanced_ingest_gets_av1() {
	let (result, messages) = push(VIDEO, Some("av01")).await;
	result.unwrap();
	assert!(messages[0].starts_with(b"\x90av01"));
	assert_eq!(&messages[1][1..5], b"av01");
}

#[tokio::test(start_paused = true)]
async fn incompatible_ingest_fails_before_sending_media() {
	let (result, messages) = push(VIDEO, Some("vp09")).await;
	assert!(matches!(result, Err(crate::Error::Unsupported(_))), "{result:?}");
	assert!(messages.is_empty());
}

#[tokio::test(start_paused = true)]
async fn clean_end_before_media() {
	let (result, messages) = push(&[], None).await;
	result.unwrap();
	assert!(messages.is_empty());
}
