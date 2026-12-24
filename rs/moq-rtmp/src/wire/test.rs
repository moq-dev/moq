//! RTMP peers for this crate's tests: kodecs-rtmp's roles on a [`Wire`], and the raw messages those
//! roles have no call for.

use std::collections::HashMap;

use kodecs_rtmp::amf0::{Amf0Value, serialize};
use kodecs_rtmp::{client, server};

use super::*;

/// RTMP message types.
const WINDOW: u8 = 5;
const USER_CONTROL: u8 = 4;
const DATA: u8 = 18;
const COMMAND: u8 = 20;

/// One RTMP message as a single chunk with a full header, so the reader's chunk state needs nothing
/// from the peer's serializer. It takes the last one-byte chunk stream ID, which no session uses.
fn message(type_id: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
	assert!(payload.len() <= 128, "longer than the default chunk size");
	let mut chunk = vec![63, 0, 0, 0, 0, 0, payload.len() as u8, type_id];
	chunk.extend_from_slice(&stream_id.to_le_bytes());
	chunk.extend_from_slice(payload);
	chunk
}

fn string(value: &str) -> Amf0Value {
	Amf0Value::Utf8String(value.into())
}

/// Set the reader's acknowledgement window to one byte, so it owes one for every read.
pub(crate) fn window() -> Vec<u8> {
	message(WINDOW, 0, &1u32.to_be_bytes())
}

/// Ask the reader for a pong.
pub(crate) fn ping() -> Vec<u8> {
	message(USER_CONTROL, 0, &[0, 6, 0, 0, 0, 9])
}

/// Close the connection's one stream.
pub(crate) fn delete_stream() -> Vec<u8> {
	let values = vec![
		string("deleteStream"),
		Amf0Value::Number(0.0),
		Amf0Value::Null,
		Amf0Value::Number(1.0),
	];
	message(COMMAND, 0, &serialize(&values).unwrap())
}

/// A status about the connection's one stream.
pub(crate) fn status(level: &str, code: &str) -> Vec<u8> {
	let properties = HashMap::from([("level".to_string(), string(level)), ("code".to_string(), string(code))]);
	let values = vec![
		string("onStatus"),
		Amf0Value::Number(0.0),
		Amf0Value::Null,
		Amf0Value::Object(properties),
	];
	message(COMMAND, 1, &serialize(&values).unwrap())
}

/// Script data on the connection's one stream.
pub(crate) fn data(payload: &[u8]) -> Vec<u8> {
	message(DATA, 1, payload)
}

/// An `onCuePoint`, script data that describes no stream.
pub(crate) fn cue_point() -> Vec<u8> {
	let properties = HashMap::from([("name".to_string(), string("ad"))]);
	serialize(&vec![string("onCuePoint"), Amf0Value::Object(properties)]).unwrap()
}

/// An `onMetaData` stating `framerate`.
pub(crate) fn described(framerate: f64) -> Vec<u8> {
	let properties = HashMap::from([("framerate".to_string(), Amf0Value::Number(framerate))]);
	serialize(&vec![string("onMetaData"), Amf0Value::Object(properties)]).unwrap()
}

/// Drive a dialing `client` until the server answers: its role, or the code it was refused with.
/// `None` once the server hangs up.
pub(crate) async fn dial<S: Stream, R: client::Role>(
	wire: &mut Wire<S>,
	mut client: kodecs_rtmp::Client<R>,
) -> Option<std::result::Result<R, String>> {
	loop {
		client = match client.poll_ready(wire.elapsed()) {
			client::Step::Pending(client) => client,
			client::Step::Ready(role) => return Some(Ok(role)),
			client::Step::Refused { refusal, .. } => return Some(Err(refusal.code)),
			client::Step::Failed { error, .. } => panic!("the server broke RTMP: {error}"),
		};
		match wire.exchange(client.io()).await {
			Ok(true) => {}
			Ok(false) | Err(_) => return None,
		}
	}
}

/// Serve the connection on `stream` until its client asks to publish or play.
pub(crate) async fn serve<S: Stream>(stream: S) -> (Wire<S>, server::Request) {
	let mut wire = Wire::new(stream);
	let mut server = kodecs_rtmp::Server::new(server::Config::default(), [1; 32]);
	loop {
		server = match server.poll_request(wire.elapsed()) {
			server::Step::Pending(server) => server,
			server::Step::Request(request) => return (wire, request),
			server::Step::Failed { error, .. } => panic!("the client broke RTMP: {error}"),
		};
		assert!(wire.exchange(server.io()).await.unwrap(), "the client left");
	}
}

/// Fill the pipe `stream` writes to, so its next write blocks until the peer reads.
pub(crate) fn fill(stream: &mut tokio::io::DuplexStream) -> usize {
	use tokio::io::AsyncWrite;
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	let mut filled = 0;
	while let std::task::Poll::Ready(n) = std::pin::Pin::new(&mut *stream).poll_write(&mut cx, &[0; 1024]) {
		filled += n.unwrap();
	}
	filled
}

/// A connection is timed on kio's monotonic clock from its own creation, so a wall-clock step (an
/// NTP correction) leaves its stamps alone.
#[kio::test]
async fn a_connection_is_stamped_with_kio_time() {
	let (client, server) = tokio::io::duplex(64 * 1024);
	kio::clock::sleep(Duration::from_secs(5)).await;
	let mut wire = Wire::new(client);
	let publish = kodecs_rtmp::Client::publish(client::Config::default(), "live", "cam0", [0; 32]);
	let (_role, ()) = tokio::join!(dial(&mut wire, publish), async {
		let (mut wire, server::Request::Publish(publish)) = serve(server).await else {
			panic!("expected a publish request");
		};
		kio::clock::sleep(Duration::from_millis(12_345)).await;
		kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH);
		assert_eq!(wire.elapsed(), Duration::from_millis(12_345));
		let mut role = publish.accept(wire.elapsed()).unwrap();
		// The acceptance opens with a full or relative header whose stamp follows the format byte.
		assert_eq!(role.io().outgoing()[1..4], 12_345u32.to_be_bytes()[1..]);
		wire.flush(role.io()).await.unwrap();
	});
}
