//! cargo run -p moq-tokio --example server
//! Local development only. Accept unauthenticated readers on loopback.
//! Connect to tcp://127.0.0.1:4443 and read track `message` on broadcast `hello`.

use futures_util::stream::{FuturesUnordered, StreamExt};
use moq_net::origin;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:4443".parse()?);
	let server = config.init(Default::default())?;
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("hello", origin::RouteOptions::hidden())?;
	let track = route.broadcast().create_track("message", None).expect("new broadcast");
	track
		.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), "hello"))?
		.finish_at(1)?;
	let _finished = track.finish()?;
	route.announce()?;
	serve(server, origin.consume()).await
}

async fn serve(server: moq_tokio::Server, origin: origin::Consumer) -> anyhow::Result<()> {
	let mut listener = server.listen().await?;
	let mut sessions = FuturesUnordered::new();
	loop {
		tokio::select! {
			request = listener.accept() => {
				let request = request?.with_publisher(&origin);
				sessions.push(async move {
					// Dropping the session disconnects the reader. Keep accepting other readers meanwhile.
					match request.ok().await {
						Ok(session) => { session.closed().await; }
						Err(err) => eprintln!("handshake failed: {err}"),
					}
				});
			}
			Some(()) = sessions.next() => {}
		}
	}
}

#[cfg(test)]
#[test]
fn serves_a_track_over_simulated_quic() {
	use moq_tokio::quic::driver::sim::Network;
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let addr: std::net::SocketAddr = "10.0.0.1:443".parse().unwrap();
		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		config.listen.tls.generate = vec!["localhost".into()];
		config.sim = Some(network.host(addr.ip()));
		let server = config.init().unwrap();

		let mut config = moq_tokio::client::Config::default();
		config.connect.tls.fingerprint = server.certificates().fingerprints();
		let local: std::net::SocketAddr = "10.0.0.2:4433".parse().unwrap();
		config.connect.bind = Some(local);
		config.sim = Some(moq_tokio::client::Sim::Host(network.host(local.ip())));
		let origin = moq_tokio::origin::spawn();
		let route = origin.route("test", origin::RouteOptions::hidden()).unwrap();
		let track = route.broadcast().create_track("data", None).unwrap();
		route.announce().unwrap();

		let read = async {
			let sink = moq_tokio::origin::spawn();
			let client = config.init().unwrap().with_subscriber(sink.clone());
			let target = moq_tokio::connect::Addr::pinned("moqt://localhost/".parse().unwrap(), [addr]).unwrap();
			let connection = client.connect(target).await.unwrap();
			let mut follow = sink.consume().follow("test", None).unwrap();
			let broadcast = follow.available().await.unwrap().unwrap();
			let mut reader = broadcast.track("data").unwrap().subscribe(None).await.unwrap();
			track
				.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), "received"))
				.unwrap()
				.finish_at(1)
				.unwrap();
			let mut group = reader.recv_group().await.unwrap().unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload, "received");
			connection.close().await.unwrap();
		};
		tokio::select! {
			result = serve(server, origin.consume()) => panic!("listener exited: {result:?}"),
			() = read => {}
		}
	});
}
