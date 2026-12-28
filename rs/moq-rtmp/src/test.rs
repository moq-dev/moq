//! Fixtures the server and dial tests share.

use tokio::io::DuplexStream;

use crate::dial::{Message, MessageKind};
use crate::flv;
use crate::server::{Play, Publish, Request, Stream};
use moq_mux::container::flv::Import as FlvImport;
use moq_net::origin;

/// The NAL unit of an AVC keyframe.
pub(crate) const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21, 0x00];

/// The broadcast every test publishes.
pub(crate) fn cam0() -> moq_net::Path {
	moq_net::Path::from_static("live/cam0")
}

/// Both ends of an in-memory connection.
pub(crate) fn pipe() -> (DuplexStream, DuplexStream) {
	tokio::io::duplex(64 * 1024)
}

/// Serve the connection on `stream` until its client asks to publish or play.
pub(crate) async fn request<S: Stream>(stream: S) -> Request<S> {
	let peer = "127.0.0.1:1935".parse().unwrap();
	Request::handshake(stream, peer).await.unwrap().expect("no request")
}

/// [`request`], for a client that publishes.
pub(crate) async fn publish_request<S: Stream>(stream: S) -> Publish<S> {
	match request(stream).await {
		Request::Publish(publish) => publish,
		Request::Play(_) => panic!("expected a publish request"),
	}
}

/// [`request`], for a client that plays.
pub(crate) async fn play_request<S: Stream>(stream: S) -> Play<S> {
	match request(stream).await {
		Request::Play(play) => play,
		Request::Publish(_) => panic!("expected a play request"),
	}
}

/// An `AVCDecoderConfigurationRecord` for H.264 baseline at `level`.
pub(crate) fn avcc(level: u8) -> Vec<u8> {
	let mut avcc = vec![0x01, 0x42, 0xc0, level, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, level];
	avcc.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
	avcc
}

/// A video tag body carrying the AVC sequence header.
pub(crate) fn avc_header() -> Vec<u8> {
	[&[0x17, 0, 0, 0, 0][..], &avcc(0x1f)].concat()
}

/// A video tag body carrying one AVC NAL unit, a keyframe when it is an IDR.
pub(crate) fn avc_frame(nalu: &[u8]) -> Vec<u8> {
	let frame = if nalu[0] == IDR[0] { 0x17 } else { 0x27 };
	[&[frame, 1, 0, 0, 0], &(nalu.len() as u32).to_be_bytes()[..], nalu].concat()
}

/// An AVC sequence header and keyframe.
pub(crate) fn one_keyframe() -> Vec<Message> {
	[avc_header(), avc_frame(IDR)]
		.map(|body| Message::new(MessageKind::Video, body.into(), 0))
		.into()
}

/// Publish `videos`, each a video tag body, as `live/cam0` under `identity`, returning the parts
/// that keep it live.
pub(crate) fn publish_flv(
	origin: &origin::Producer,
	identity: moq_net::Identity,
	videos: &[&[u8]],
) -> (origin::Route, FlvImport, moq_mux::catalog::Producer) {
	let options = origin::RouteOptions::default().with_identity(identity, 0);
	let route = origin.route(cam0(), options).unwrap();
	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());
	importer.decode(&flv::file_header()).unwrap();
	for video in videos {
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, video)).unwrap();
	}
	(route, importer, catalog)
}

/// Wait for a broadcast at `live/cam0`.
pub(crate) async fn available(origin: &origin::Consumer) -> moq_net::broadcast::Consumer {
	let mut following = origin.follow(cam0(), None).unwrap();
	following.available().await.unwrap().expect("no broadcast")
}

/// Subscribe to the track `name` of `broadcast`.
pub(crate) async fn subscribe(broadcast: &moq_net::broadcast::Consumer, name: &str) -> moq_net::track::Subscriber {
	broadcast.track(name).unwrap().subscribe(None).await.unwrap()
}

/// Check that `count` metadata drops were logged as one warning and one summary.
pub(crate) fn discarded_once(lines: &[&str], count: usize) -> Result<(), String> {
	let warnings = lines
		.iter()
		.filter(|line| line.contains("discarding RTMP stream metadata"))
		.count();
	let count = format!("count={count}");
	let summary = lines.iter().any(|line| {
		line.contains("RTMP metadata discard summary") && line.contains("path=live/cam0") && line.contains(&count)
	});
	match warnings == 1 && summary {
		true => Ok(()),
		false => Err(format!("warnings={warnings}, summary={summary}")),
	}
}
