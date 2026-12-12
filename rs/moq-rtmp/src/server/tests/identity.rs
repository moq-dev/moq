use super::*;

/// Publish an AVC broadcast at `live/cam0` under `identity`, starting with a keyframe carrying
/// `idr`, and return its route and its importer for more tags.
fn publish_avc(
	origin: &origin::Producer,
	identity: moq_net::Identity,
	idr: &[u8],
) -> (moq_net::origin::Route, FlvImport, moq_mux::catalog::Producer) {
	let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
	vseq.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
	vseq.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
	let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, idr.len() as u8];
	vframe.extend_from_slice(idr);

	let route = origin
		.route(
			"live/cam0",
			moq_net::origin::RouteOptions::default().with_identity(identity, 0),
		)
		.unwrap();
	let catalog =
		moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default()).unwrap();
	let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());
	importer.decode(&flv::file_header()).unwrap();
	importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vseq)).unwrap();
	importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vframe)).unwrap();
	(route, importer, catalog)
}

/// A play stays on the identity it resolved: a publisher taking over the path never reaches
/// it, so the session never splices in another timeline or codec state, and the play fails
/// once its identity's route dies.
#[tokio::test(start_paused = true)]
async fn a_play_stays_on_its_identity_until_the_route_dies() {
	const OLD_DELTA: &[u8] = &[0x41, 0x9a, 0x02, 0x03];
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (old_route, mut old, old_catalog) =
		publish_avc(&origin, moq_net::Identity::random(), &[0x65, 0x88, 0x84, 0x21, 0x00]);

	let (viewer, server) = tokio::io::duplex(64 * 1024);
	let play_origin = consumer.clone();
	let played = tokio::spawn(async move {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Play(play)) = Request::handshake(server, peer).await.unwrap() else {
			panic!("expected a play request");
		};
		play.accept(Export::new(&play_origin, moq_net::Path::from_static("live/cam0")))
			.await
	});
	let (tx, mut media) = tokio::sync::mpsc::unbounded_channel();
	let client = tokio::spawn(play_client(viewer, 0, &[], tx));
	let mut next = async || {
		media
			.recv()
			.await
			.expect("RTMP session closed before the expected media")
	};
	// The sequence header, then the keyframe.
	assert_eq!(next().await.1[..2], [0x17, 0x00]);
	assert_eq!(next().await.1[..2], [0x17, 0x01]);

	let identity = moq_net::Identity::random();
	let mut identities = consumer.follow("live/cam0", identity.clone()).unwrap();
	let (_new_route, _new, _new_catalog) = publish_avc(&origin, identity, &[0x65, 0x99, 0x99, 0x99, 0x99]);
	identities.available().await.unwrap().expect("the new publisher serves");

	let mut delta = vec![0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, OLD_DELTA.len() as u8];
	delta.extend_from_slice(OLD_DELTA);
	old.decode(&flv::tag(flv::TAG_VIDEO, 40, &delta)).unwrap();
	let (video, body) = next().await;
	assert!(video && body.starts_with(&[0x27, 0x01]), "{body:?}");
	assert!(body.ends_with(OLD_DELTA), "the play left its identity: {body:?}");

	drop(old);
	drop(old_catalog);
	drop(old_route);
	let played = played.await.unwrap();
	assert!(played.is_err(), "the play ended cleanly");
	client.await.unwrap();
}
