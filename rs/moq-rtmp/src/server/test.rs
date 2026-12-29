use kodecs_rtmp::client;
use tokio::io::{AsyncWriteExt, DuplexStream};

use super::*;
use crate::test::*;
use crate::wire::test as peer;

mod burst;
mod forward;
mod ingest;
mod play;
mod published;
mod push;

/// The handshake seed of the test clients.
const SEED: [u8; 32] = [0; 32];

/// What FFmpeg sends for `rtmp://host/live//cam0`; requests report the app as `live`.
const APP: &str = "live/";

/// How [`publish_messages`] leaves once its media is sent.
#[derive(Clone, Copy)]
enum Leave {
	/// `deleteStream`, then wait for the server to hang up.
	Unpublish,
	/// Keep publishing nothing until the server hangs up or ends the publish.
	Stay,
	/// Close the connection without unpublishing.
	Hangup,
}

/// Publish `messages` as `live/cam0` over `stream`, then leave. Generic over the transport so the
/// same client exercises both plaintext RTMP and RTMPS.
async fn publish_messages<S: Stream>(stream: S, messages: Vec<Message>, leave: Leave) {
	let mut wire = Wire::new(stream);
	let ask = kodecs_rtmp::Client::publish(client::Config::default(), APP, "cam0", SEED);
	let Some(Ok(mut publisher)) = peer::dial(&mut wire, ask).await else {
		return;
	};
	for Message { kind, data, timestamp } in messages {
		let timestamp = RtmpTimestamp::new(timestamp);
		match kind {
			MessageKind::Audio => publisher.send_audio(data, timestamp),
			MessageKind::Video => publisher.send_video(data, timestamp),
			MessageKind::Data => publisher.send_data(data, timestamp),
		}
		.unwrap();
	}
	wire.flush(publisher.io()).await.unwrap();
	match leave {
		Leave::Unpublish => {
			let mut io = publisher.finish(wire.elapsed()).unwrap();
			wire.flush(&mut io).await.unwrap();
			// The server hangs up once it saw the unpublish.
			let _ = wire.stream.read_to_end(&mut Vec::new()).await;
		}
		Leave::Stay => loop {
			while let Ok(Some(_)) = publisher.poll_status(wire.elapsed()) {}
			if wire.flush(publisher.io()).await.is_err() || !matches!(wire.read(publisher.io()).await, Ok(true)) {
				return;
			}
		},
		Leave::Hangup => {}
	}
}

/// Play `live/cam0` over `stream` as a client advertising `config`, sending each video message to
/// `media` until the server completes the playback or hangs up. Returns the code it was refused with.
async fn play_video<S: Stream>(
	stream: S,
	config: client::Config,
	media: tokio::sync::mpsc::UnboundedSender<bytes::Bytes>,
) -> Option<String> {
	let mut wire = Wire::new(stream);
	let ask = kodecs_rtmp::Client::<client::Player>::play(config, APP, "cam0", SEED);
	let mut player = match peer::dial(&mut wire, ask).await? {
		Ok(player) => player,
		Err(code) => return Some(code),
	};
	loop {
		while let Some(message) = player.poll_message(wire.elapsed()).unwrap() {
			match message {
				client::Message::Video { data, .. } => drop(media.send(data)),
				client::Message::Audio { .. } => panic!("no test publishes audio to play"),
				client::Message::End => return None,
				_ => {}
			}
		}
		if wire.flush(player.io()).await.is_err() || !matches!(wire.read(player.io()).await, Ok(true)) {
			return None;
		}
	}
}

/// A client that advertises `caps_ex` and `fourccs` when it connects.
fn capable(caps_ex: u32, fourccs: &[&str]) -> client::Config {
	let fourccs = fourccs.iter().map(|fourcc| Amf0Value::Utf8String(fourcc.to_string()));
	let mut config = client::Config::default();
	config.connect_properties.extend([
		("capsEx".to_string(), Amf0Value::Number(caps_ex.into())),
		("fourCcList".to_string(), Amf0Value::StrictArray(fourccs.collect())),
	]);
	config
}

/// An import into `origin` at `live/cam0` that ends without lingering.
fn import(origin: &origin::Producer) -> Import<'_> {
	let mut import = Import::new(origin, cam0());
	import.ingest.linger = Duration::ZERO;
	import
}

/// A client's pending publish and the client's end of its connection.
async fn pending() -> (Publish<DuplexStream>, DuplexStream) {
	let (mut client, server) = pipe();
	let publish = tokio::select! {
		publish = publish_request(server) => publish,
		() = publish_messages(&mut client, Vec::new(), Leave::Stay) => panic!("the client left"),
	};
	(publish, client)
}

/// A client that never speaks is dropped at the handshake deadline.
#[tokio::test(start_paused = true)]
async fn a_silent_peer_cannot_hold_a_handshake() {
	let (_client, server) = pipe();
	let start = kio::clock::Instant::now();
	let result = Request::handshake(server, "127.0.0.1:1935".parse().unwrap()).await;
	assert!(result.is_err());
	assert_eq!(start.elapsed(), HANDSHAKE_TIMEOUT);
}

/// The connect `_result` advertises the enhanced-RTMP codecs we ingest plus our `capsEx`
/// (multitrack), so an enhanced encoder knows what it may send.
#[tokio::test(start_paused = true)]
async fn connect_result_advertises_capabilities() {
	let (client, server) = pipe();
	let mut wire = Wire::new(client);
	let ask = kodecs_rtmp::Client::<client::Publisher>::publish(capable(CAPS_EX_MULTITRACK, &[]), APP, "cam0", SEED);
	let (publisher, _published) = tokio::join!(peer::dial(&mut wire, ask), async {
		publish_request(server).await.open().await.unwrap()
	});
	let publisher = publisher.unwrap().unwrap();
	let connected = publisher.connected();
	let video = &connected.video_fourccs.as_ref().unwrap().fourccs;
	assert!(video.contains(b"hvc1") && video.contains(b"av01"), "{video:?}");
	let audio = &connected.audio_fourccs.as_ref().unwrap().fourccs;
	assert!(audio.contains(b"Opus"), "{audio:?}");
	assert_eq!(connected.caps_ex, CAPS_EX_MULTITRACK);
}

/// Idle sockets from as many sources as it takes to fill the pending table don't lock out a publisher.
#[tokio::test]
async fn a_full_table_of_idle_sockets_still_admits_a_publisher() {
	kio::clock::host_time(); // real RTMP over TCP
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config::default())
		.await
		.unwrap();
	for index in 0..128 {
		let source = std::net::Ipv4Addr::new(10, 0, 0, index % 8);
		server.pending.push(source.into(), std::future::pending());
	}
	accept_one(&mut server, None, true).await;
}

#[tokio::test]
async fn dual_stack_listener_accepts_an_ipv4_publisher() {
	kio::clock::host_time();
	let mut server = Server::bind("[::]:0".parse().unwrap(), Config::default())
		.await
		.unwrap();
	accept_one(&mut server, None, true).await;
}

/// A custom listener gets the same TCP settings and direction-specific rejection as Server.
#[tokio::test]
async fn handshake_tcp_configures_and_rejects_both_directions() {
	kio::clock::host_time();

	async fn refused<R: client::Role>(ask: kodecs_rtmp::Client<R>) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
		let (stream, addr) = listener.accept().await.unwrap();
		let mut wire = Wire::new(client);
		let (reply, ()) = tokio::join!(peer::dial(&mut wire, ask), async {
			let request = Request::handshake_tcp(stream, addr).await.unwrap().unwrap();
			assert_eq!(request.peer(), addr);
			assert_eq!((request.app(), request.stream_key()), ("live", "cam0"));
			let socket = match &request {
				Request::Publish(publish) => &publish.wire.stream,
				Request::Play(play) => &play.wire.stream,
			};
			assert!(socket.nodelay().unwrap());
			assert!(SockRef::from(socket).keepalive().unwrap());
			request.reject("access denied").await.unwrap();
		});
		reply.expect("server hung up").err().expect("request was accepted")
	}

	let publish = kodecs_rtmp::Client::publish(client::Config::default(), APP, "cam0", SEED);
	let play = kodecs_rtmp::Client::play(client::Config::default(), APP, "cam0", SEED);
	assert_eq!(refused(publish).await, "NetStream.Publish.Denied");
	assert_eq!(refused(play).await, "NetStream.Play.Failed");
}

/// Dial `server` over IPv4 loopback, and TLS when given a connector, and check the request it yields.
async fn accept_one(server: &mut Server, tls: Option<&tokio_rustls::TlsConnector>, publish: bool) {
	async fn client<S: Stream>(stream: S, publish: bool) {
		match publish {
			true => publish_messages(stream, Vec::new(), Leave::Stay).await,
			false => {
				let (media, _) = tokio::sync::mpsc::unbounded_channel();
				play_video(stream, client::Config::default(), media).await;
			}
		}
	}

	let addr = (std::net::Ipv4Addr::LOCALHOST, server.local_addr().unwrap().port());
	let dial = async {
		let stream = TcpStream::connect(addr).await.unwrap();
		match tls {
			Some(tls) => {
				client(
					tls.connect("localhost".try_into().unwrap(), stream).await.unwrap(),
					publish,
				)
				.await
			}
			None => client(stream, publish).await,
		}
	};
	let request = tokio::select! {
		request = kio::clock::timeout(Duration::from_secs(5), server.accept()) => request.expect("accept timed out"),
		() = dial => panic!("the client left"),
	};
	assert_eq!((request.app(), request.stream_key()), ("live", "cam0"));
	assert_eq!(matches!(request, Request::Publish(_)), publish);
}

/// A throwaway server config for `localhost` plus a client connector that trusts it.
fn tls_fixture() -> (std::sync::Arc<rustls::ServerConfig>, tokio_rustls::TlsConnector) {
	let identity = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
	let mut connect = moq_tokio::tls::Connect::default();
	connect.trust = moq_tokio::tls::Trust::fingerprints([identity.fingerprint()]).unwrap();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.identity = Some(identity);
	let connector = std::sync::Arc::new(connect.build().unwrap()).into();
	(listen.server_config(vec![]).unwrap(), connector)
}

/// A server yields each publish and play over plain TCP. With TLS it also terminates RTMPS on the
/// same port.
#[tokio::test]
async fn a_server_yields_each_request() {
	kio::clock::host_time(); // real RTMP over TCP
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config::default())
		.await
		.unwrap();
	for publish in [true, false] {
		accept_one(&mut server, None, publish).await;
	}
	let (tls, connector) = tls_fixture();
	let config = Config {
		tls: Tls::Optional(tls),
	};
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
	accept_one(&mut server, Some(&connector), true).await;
	accept_one(&mut server, None, false).await;
}

/// With plaintext turned off, a server refuses a plaintext client at its first byte,
/// without waiting for the request timeout, and keeps serving RTMPS afterwards.
#[tokio::test]
async fn rtmps_required_refuses_plaintext() {
	kio::clock::host_time(); // real RTMP over TCP
	let (tls, connector) = tls_fixture();
	let config = Config {
		tls: Tls::Required(tls),
	};
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
	let addr = server.local_addr().unwrap();

	// The connection is handled inside `accept`, so drive it while the plaintext client
	// opens with an RTMP C0.
	let plain = async {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		stream.write_all(&[0x03]).await.unwrap();
		// A refusal closes the socket: EOF, or a reset when unread bytes were pending.
		// A served client would instead be sent the handshake S0/S1.
		matches!(stream.read(&mut [0; 1]).await, Ok(0) | Err(_))
	};
	// The refusal comes well inside REQUEST_TIMEOUT, so a client that stayed open
	// (a bug) fails the outer timeout rather than passing quietly.
	let refused = tokio::select! {
		refused = kio::clock::timeout(Duration::from_secs(5), plain) => refused,
		request = server.accept() => panic!("plaintext client yielded a request from {}", request.peer()),
	};
	assert!(refused.expect("plaintext client was not refused"));

	accept_one(&mut server, Some(&connector), true).await;
}
