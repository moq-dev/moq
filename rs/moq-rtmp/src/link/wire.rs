//! RTMP peers connected in memory, and raw messages a peer can send that no role here does.

use std::time::Duration;

use kodecs_rtmp::amf0::{Amf0Value, serialize};
use kodecs_rtmp::{Client, Io, Server, client, server};

/// One message as a single chunk with a full header stamped zero, on a chunk stream kodecs-rtmp
/// never sends on.
fn chunk(type_id: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
	let length = (payload.len() as u32).to_be_bytes();
	let mut chunk = vec![63, 0, 0, 0, length[1], length[2], length[3], type_id];
	chunk.extend_from_slice(&stream_id.to_le_bytes());
	chunk.extend_from_slice(payload);
	chunk
}

/// A ping request, which its receiver owes a reply.
pub(crate) fn ping() -> Vec<u8> {
	chunk(4, 0, &[0, 6, 0, 0, 0, 0])
}

pub(crate) fn command(name: &str, arguments: &[Amf0Value]) -> Vec<u8> {
	let mut values = vec![
		Amf0Value::Utf8String(name.into()),
		Amf0Value::Number(0.0),
		Amf0Value::Null,
	];
	values.extend_from_slice(arguments);
	chunk(20, 1, &serialize(&values).unwrap())
}

pub(crate) fn delete_stream() -> Vec<u8> {
	command("deleteStream", &[Amf0Value::Number(1.0)])
}

pub(crate) fn status(level: &str, code: &str) -> Vec<u8> {
	let fields = [("level", level), ("code", code)];
	let fields = fields.map(|(name, value)| (name.to_string(), Amf0Value::Utf8String(value.into())));
	command("onStatus", &[Amf0Value::Object(fields.into())])
}

/// A script data message on the stream.
pub(crate) fn data(values: &[u8]) -> Vec<u8> {
	chunk(18, 1, values)
}

/// `onMetaData` stating `rates`.
pub(crate) fn metadata(rates: &[(&str, f64)]) -> Vec<u8> {
	let rates = rates
		.iter()
		.map(|(name, rate)| (name.to_string(), Amf0Value::Number(*rate)));
	serialize(&vec![
		Amf0Value::Utf8String("onMetaData".into()),
		Amf0Value::Object(rates.collect()),
	])
	.unwrap()
}

/// An `onCuePoint` message, as an encoder serializes it.
pub(crate) fn cue_point() -> Vec<u8> {
	let point = [("name".to_string(), Amf0Value::Utf8String("ad".into()))];
	let values = vec![
		Amf0Value::Utf8String("onCuePoint".into()),
		Amf0Value::Object(point.into()),
	];
	data(&serialize(&values).unwrap())
}

/// Hand `to` everything `from` owes it.
pub(crate) fn carry(from: &mut Io, to: &mut Io) {
	let bytes = from.outgoing().to_vec();
	from.sent(bytes.len());
	to.read(&bytes).unwrap();
}

const NOW: Duration = Duration::ZERO;

/// Drive `client` until the server is asked for something.
fn request<R: client::Role>(mut client: Client<R>) -> (Client<R>, server::Request) {
	let mut server = Server::new(server::Config::default(), [0; 32]);
	loop {
		client = match client.poll_ready(NOW) {
			client::Step::Pending(client) => client,
			_ => panic!("the server answered nothing yet"),
		};
		carry(client.io(), server.io());
		server = match server.poll_request(NOW) {
			server::Step::Pending(server) => server,
			server::Step::Request(request) => return (client, request),
			server::Step::Failed { error, .. } => panic!("{error}"),
		};
		carry(server.io(), client.io());
	}
}

/// Drive `client` with the server's acceptance.
fn ready<R: client::Role>(mut client: Client<R>, server: &mut Io) -> R {
	carry(server, client.io());
	match client.poll_ready(NOW) {
		client::Step::Ready(role) => role,
		_ => panic!("the client was not accepted"),
	}
}

/// A client publishing `live/cam0`, and the server it publishes to.
pub(crate) fn publish() -> (client::Publisher, server::Publisher) {
	let (client, request) = request(Client::publish(client::Config::default(), "live", "cam0", [1; 32]));
	let server::Request::Publish(publish) = request else {
		panic!("expected a publish request");
	};
	let mut server = publish.accept(NOW).unwrap();
	assert_eq!(server.poll_message(NOW).unwrap(), None);
	let mut client = ready(client, server.io());
	assert_eq!(client.poll_status(NOW).unwrap(), None);
	(client, server)
}

/// A client asking to play `live/cam0`, and the request it made.
pub(crate) fn play_request() -> (Client<client::Player>, server::Play) {
	let (client, request) = request(Client::play(client::Config::default(), "live", "cam0", [1; 32]));
	let server::Request::Play(mut play) = request else {
		panic!("expected a play request");
	};
	assert!(!play.poll_closed(NOW).unwrap());
	(client, play)
}

/// A server playing `live/cam0`, and the client it plays to.
pub(crate) fn play() -> (server::Player, client::Player) {
	let (client, play) = play_request();
	let mut server = play.accept(NOW).unwrap();
	assert!(!server.poll_closed(NOW).unwrap());
	let mut client = ready(client, server.io());
	while client.poll_message(NOW).unwrap().is_some() {}
	(server, client)
}
