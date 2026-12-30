//! 1:1 tunnels, datagram flows, and pushed tracks through a whole relay, on every listener that
//! takes MoQ sessions.
//!
//! What a relay does with them is `cluster::links_test`'s to check, on simulated hosts. This
//! is that each real transport, io_uring workers included, takes a link beside its MoQ sessions,
//! under the same admission, revocation, and drain.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use kixel_net::{
	Path, datagram,
	link::{Attach, CloseCode, Config as LinkConfig, Credential, Service},
	stream::{self, Acceptor, Claim, Dial, Dialed, Metadata, Port, Role, Switch},
	transport::poll::{RecvStream as _, SendStream as _},
};
use moq_auth::{Transport, lease};
use moq_net::link::push;
use moq_relay::{Config, Relay};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Fail rather than hang.
pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
	kio::clock::timeout(TIMEOUT, future).await.expect("timed out")
}

/// Each admission, by the path it asked for.
type Admitted = Arc<Mutex<Vec<(moq_auth::Request, lease::Producer)>>>;

pub(crate) struct Running {
	urls: Vec<(Transport, Url)>,
	pub(crate) admitted: Admitted,
	pub(crate) trigger: moq_relay::shutdown::Trigger,
	pub(crate) task: tokio::task::JoinHandle<()>,
	/// Holds the certificate, as `cert.pem`.
	pub(crate) dir: tempfile::TempDir,
}

impl Running {
	pub(crate) fn url(&self, transport: Transport) -> &Url {
		&self.urls.iter().find(|(at, _)| *at == transport).unwrap().1
	}
}

/// A relay on every transport, whose auth server grants everything and calls each connection by
/// its path, though it refuses `/denied`.
pub(crate) async fn spawn(set: impl FnOnce(&mut Config)) -> Running {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.cert = vec![cert];
	config.listen.config.tls.key = vec![key];
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tcp.tls = Some(false);
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.ws = Some(true);
	config.kixel.enabled = Some(true);
	set(&mut config);
	let relay = Relay::builder(config).with_implementation("edge/1");
	let mut relay = relay.load().await.expect("load relay").with_signals(false);
	let quic = relay.quic_addr().expect("QUIC is configured").port();
	let tcp = relay.tcp_addr().expect("TCP is configured").port();
	let web = relay.web_addrs().http.expect("HTTP is configured").port();
	let urls = [
		(Transport::Quic, format!("moqt://127.0.0.1:{quic}")),
		(Transport::WebTransport, format!("https://127.0.0.1:{quic}")),
		(Transport::Tcp, format!("tcp://127.0.0.1:{tcp}")),
		(Transport::WebSocket, format!("ws://127.0.0.1:{web}")),
	];

	let admitted = Admitted::default();
	let record = admitted.clone();
	let mut admissions = relay.admissions().expect("embedded auth");
	tokio::spawn(async move {
		while let Some(admission) = admissions.next().await {
			if admission.request.path == "/denied" {
				admission.refuse(moq_relay::auth::Error::Refused(moq_auth::Refusal::default()));
				continue;
			}
			let all = moq_auth::Prefixes::all();
			let mut grant = moq_auth::Grant::new(all.clone(), all.clone());
			(grant.dial, grant.accept) = (all.clone(), all.clone());
			(grant.push, grant.listen) = (all.clone(), all);
			grant.root = Some(String::new());
			(grant.metadata).insert("path".to_owned(), admission.request.path.clone());
			let (producer, consumer) = lease::Producer::new(grant);
			record.lock().unwrap().push((admission.request.clone(), producer));
			admission.grant(consumer);
		}
	});
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let task = tokio::spawn(async move { relay.run().await.expect("the relay failed") });
	ready.wait().await.expect("relay ready");
	Running {
		urls: urls.map(|(transport, url)| (transport, url.parse().unwrap())).into(),
		admitted,
		trigger,
		task,
		dir,
	}
}

/// One end of a link to the relay.
pub(crate) struct End {
	link: moq_tokio::link::Link,
	pub(crate) switch: Switch,
	pub(crate) port: Port,
	flows: datagram::Switch,
	pub(crate) flow_port: datagram::Port,
	pushes: push::Switch,
	pusher: push::Port,
	/// What the relay says it runs.
	relay: Option<String>,
}

impl End {
	pub(crate) async fn new(url: &Url, path: &str) -> Self {
		let mut url = url.clone();
		url.set_path(path);
		Self::link(&crate::client(), url).await
	}

	pub(crate) async fn link(client: &moq_tokio::Client, url: Url) -> Self {
		let dialed = within(client.link(url.clone(), Default::default())).await;
		let dialed = dialed.unwrap_or_else(|err| panic!("{url}: {err}"));
		let (switch, timers) = Switch::new(None, kio::clock::now());
		tokio::spawn(timers.run());
		let (flows, timers) = datagram::Switch::new(None, kio::clock::now());
		tokio::spawn(timers.run());
		let (pushes, timers) = push::Switch::new(None, kio::clock::now());
		tokio::spawn(timers.run());
		let config = LinkConfig::new()
			.with_grant(kixel_net::auth::Grant::all())
			.with_credential(Credential::new("a token").unwrap())
			.with_implementation("app/1 lib/2")
			.with_service(Service::Stream, Attach::new(switch.node().clone()))
			.with_service(Service::Datagram, Attach::new(flows.node().clone()))
			.with_service(Service::MoqPush, Attach::new(pushes.node().clone()));
		let link = dialed.start(config).unwrap();
		let service = link.service(Service::Stream).unwrap();
		let config = stream::Config::new(Role::Client);
		let (port, driver) = switch.attach(&service, config, kio::clock::now()).unwrap();
		tokio::spawn(driver.run());
		let service = link.service(Service::Datagram).unwrap();
		let (flow_port, driver) = flows.attach(&service, datagram::Config::new(Role::Client)).unwrap();
		tokio::spawn(driver.run());
		let (pusher, driver) = pushes.attach(&link, Role::Client, push::Limits::default()).unwrap();
		tokio::spawn(driver.run());
		let peer = within(link.peer()).await.unwrap_or_else(|err| panic!("{url}: {err}"));
		Self {
			link,
			switch,
			port,
			flows,
			flow_port,
			pushes,
			pusher,
			relay: peer.implementation,
		}
	}

	pub(crate) fn accept(&self, prefix: &str) -> Acceptor {
		self.switch.accept(Claim::new(Path::new(prefix).unwrap())).unwrap()
	}
}

/// Send `text` from `near` to whoever accepts there, and hear it back.
async fn echo(near: &End, accepts: &Acceptor, text: &'static [u8]) -> Metadata {
	let there = async {
		let incoming = accepts.accept().await;
		let said = incoming.metadata().clone();
		let (mut send, mut recv) = incoming.accept();
		while let Some(mut chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
			while !chunk.is_empty() {
				send.write_buf(&mut chunk).await.unwrap();
			}
		}
		send.finish().unwrap();
		said
	};
	let here = async {
		let dial = Dial::new(accepts.claim().prefix.clone()).with_protocol("echo");
		let Dialed {
			mut send, mut answer, ..
		} = near.port.dial(dial).unwrap();
		let mut sending = Bytes::from_static(text);
		while !sending.is_empty() {
			send.write_buf(&mut sending).await.unwrap();
		}
		send.finish().unwrap();
		let mut recv = answer.accepted().await.unwrap();
		let mut heard = Vec::new();
		while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
			heard.extend_from_slice(&chunk);
		}
		assert_eq!(heard, text);
	};
	within(async { tokio::join!(there, here) }).await.0
}

/// Open a flow from `near` to whoever accepts there, and pass a datagram each way.
async fn exchange(near: &End, accepts: &datagram::Acceptor) {
	let path = accepts.claim().prefix.clone();
	within(async {
		let (near, far) = loop {
			let mut dialing = near.flow_port.dial(Dial::new(path.clone())).unwrap();
			// As in `reached`, the claim may have yet to.
			tokio::select! {
				incoming = accepts.accept() => {
					let far = incoming.accept();
					break (dialing.accepted().await.unwrap(), far);
				}
				Err(_) = dialing.accepted() => tokio::task::yield_now().await,
			}
		};
		for (from, to) in [(&near, &far), (&far, &near)] {
			let payload = vec![7; from.max_datagram_size().min(1000)];
			// Any one may be lost.
			let mut again = kio::clock::interval(Duration::from_millis(50));
			loop {
				tokio::select! {
					heard = to.recv() => {
						assert_eq!(heard.unwrap().unwrap(), payload);
						break;
					}
					_ = again.tick() => from.send(payload.clone()).unwrap(),
				}
			}
		}
	})
	.await;
}

/// Push a track of one group from `near` to whoever listens there, and see it end whole. Returns who
/// the relay said it is from.
async fn push(near: &End, at: &str, listener: &push::Listener, payload: &'static [u8]) -> Metadata {
	let source = moq_net::broadcast::Info::new()
		.produce()
		.create_track(
			"stderr",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let frame = moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, payload);
	source.append_group(frame).unwrap().finish().unwrap();
	let _finished = source.clone().finish().unwrap();
	let here = async {
		loop {
			let offer = push::Offer::new(Path::new(at).unwrap(), source.name());
			match near.pusher.publish(offer, &source).unwrap().closed().await {
				// The claim has yet to reach the relay, as for `reached`.
				Err(push::Error::Refused(push::RefuseCode::UNROUTABLE)) => tokio::task::yield_now().await,
				ended => return ended.unwrap(),
			}
		}
	};
	let there = async {
		let mut taken = listener.accept().await.accept(push::Tune::default());
		let mut group = taken.recv_group().await.unwrap().expect("a group");
		assert_eq!(group.read_frame().await.unwrap().expect("a frame").payload, payload);
		assert!(group.read_frame().await.unwrap().is_none());
		assert!(taken.recv_group().await.unwrap().is_none(), "more than was pushed");
		taken.offer().metadata.clone()
	};
	within(async { tokio::join!(here, there) }).await.1
}

/// A claim reaches the relay a moment after the end that made it returns, and nothing says when.
async fn reached(near: &End, accepts: &Acceptor) {
	let path = accepts.claim().prefix.clone();
	within(async {
		loop {
			let mut dialed = near.port.dial(Dial::new(path.clone()).with_protocol("probe")).unwrap();
			tokio::select! {
				incoming = accepts.accept() => return drop(incoming),
				Err(_) = dialed.answer.accepted() => tokio::task::yield_now().await,
			}
		}
	})
	.await;
}

async fn every_transport(set: impl FnOnce(&mut Config)) {
	let relay = spawn(set).await;
	let mut ends = Vec::new();
	for (transport, url) in &relay.urls {
		let end = End::new(url, &format!("/{transport}")).await;
		let request = {
			let admitted = relay.admitted.lock().unwrap();
			admitted.last().unwrap().0.clone()
		};
		assert_eq!(request.transport, *transport);
		assert_eq!(request.path, format!("/{transport}"));
		let token = request.token.unwrap().value;
		assert_eq!(token.to_vec(), b"a token", "{transport}");
		assert_eq!(request.implementation.as_deref(), Some("app/1 lib/2"), "{transport}");
		assert_eq!(end.relay.as_deref(), Some("edge/1"), "{transport}");
		assert!(request.remote.is_some(), "{transport}");
		// Plain TCP negotiates none.
		assert!(request.alpn.is_none_or(|alpn| alpn.contains("kixel")), "{transport}");

		// A MoQ session shares the listener.
		let session = within(
			crate::client()
				.with_subscriber(moq_tokio::origin::spawn())
				.connect(url.clone())
				.into_future(),
		)
		.await;
		drop(session.unwrap_or_else(|err| panic!("{transport}: {err}")));
		ends.push((*transport, end));
	}

	const BULK: &[u8] = &[7; 300 << 10];
	for (to, far) in &ends {
		let accepts = far.accept(&to.to_string());
		let flows = Claim::new(Path::new(&to.to_string()).unwrap());
		let flows = far.flows.accept(flows).unwrap();
		let claim = push::Claim::new(Path::new(&to.to_string()).unwrap());
		let listener = far.pushes.listen(claim).unwrap();
		for (from, near) in &ends {
			if from == to {
				continue;
			}
			reached(near, &accepts).await;
			let said = echo(near, &accepts, BULK).await;
			assert_eq!(said.get("path"), Some(format!("/{from}").as_str()));
			exchange(near, &flows).await;
			let said = push(near, &format!("{to}/{from}"), &listener, BULK).await;
			assert_eq!(said.get("path"), Some(format!("/{from}").as_str()));
		}
	}

	// A revoked lease closes the link, and a drain asks the rest to leave.
	let revoked = ends.remove(0).1;
	let taken = {
		let mut admitted = relay.admitted.lock().unwrap();
		let at = admitted
			.iter()
			.position(|(request, _)| request.path == format!("/{}", Transport::Quic));
		admitted.remove(at.unwrap()).1
	};
	taken.revoke(lease::Reason::Expired);
	assert_eq!(
		within(revoked.link.closed()).await.code(),
		CloseCode::EXPIRED_CREDENTIAL
	);

	relay.trigger.start();
	for (transport, end) in &ends {
		let goaway = end.link.draining();
		let heard = within(kio::wait(|waiter| goaway.poll(waiter))).await;
		assert!(heard.is_ok(), "{transport}");
		end.link.close(CloseCode::NO_ERROR, "leaving");
	}
	within(relay.task).await.unwrap();
}

#[tokio::test]
async fn tunnels_and_pushes_cross_every_transport() {
	kio::clock::host_time(); // real sockets
	every_transport(|_| {}).await;
}

#[cfg(uring)]
fn io_uring(config: &mut Config) {
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = Some(false);
	config.runtime.io_uring = Some(true);
}

#[cfg(uring)]
#[tokio::test]
async fn tunnels_and_pushes_cross_io_uring_workers() {
	kio::clock::host_time(); // real sockets
	if !crate::runtime_uring::supported() {
		return;
	}
	every_transport(io_uring).await;
}

/// A WebTransport client that offers both protocols gets a link, which carries its MoQ session, even
/// one that lists links last.
async fn links_outrank_moq(set: impl FnOnce(&mut Config)) {
	use moq_tokio::quic::{driver, web};
	let relay = spawn(set).await;
	let url = relay.url(Transport::WebTransport);
	let mut tls = crate::insecure_tls();
	tls.alpn_protocols = vec![b"h3".to_vec()];
	let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let endpoint = driver::endpoint::Endpoint::new(Default::default(), socket).unwrap();
	let to = ([127, 0, 0, 1], url.port().unwrap()).into();
	for (offer, picked) in [
		(&["moq-lite-07", "kixel-00-wip"][..], "kixel-00-wip"),
		(&["unknown", "moq-lite-07"], "moq-lite-07"),
	] {
		let config = driver::client::Config::new(Arc::new(tls.clone()));
		let conn = within(endpoint.connect(&config, to, "localhost").unwrap())
			.await
			.unwrap();
		let request = (offer.iter()).fold(web::ConnectRequest::new(url.clone()), |request, protocol| {
			request.with_protocol(*protocol)
		});
		let session = within(web::Session::connect(conn, request)).await.unwrap();
		assert_eq!(session.protocol(), Some(picked), "{offer:?}");
	}
	relay.trigger.start();
	within(relay.task).await.unwrap();
}

#[tokio::test]
async fn links_outrank_moq_over_webtransport() {
	kio::clock::host_time(); // real sockets
	links_outrank_moq(|_| {}).await;
}

#[cfg(uring)]
#[tokio::test]
async fn links_outrank_moq_on_io_uring_workers() {
	kio::clock::host_time(); // real sockets
	if !crate::runtime_uring::supported() {
		return;
	}
	links_outrank_moq(io_uring).await;
}

/// A relay takes no link unless it is told to.
#[tokio::test]
async fn links_are_off_by_default() {
	kio::clock::host_time(); // real sockets
	let relay = spawn(|config| config.kixel = Default::default()).await;
	for (transport, url) in &relay.urls {
		let refused = within(crate::client().link(url.clone(), Default::default())).await;
		assert!(refused.is_err(), "{transport}");
	}
	relay.trigger.start();
	within(relay.task).await.unwrap();
}
