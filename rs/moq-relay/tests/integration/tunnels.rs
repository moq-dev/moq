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
async fn within<T>(future: impl Future<Output = T>) -> T {
	kio::clock::timeout(TIMEOUT, future).await.expect("timed out")
}

/// Each admission, by the path it asked for.
type Admitted = Arc<Mutex<Vec<(moq_auth::Request, lease::Producer)>>>;

struct Running {
	urls: Vec<(Transport, Url)>,
	admitted: Admitted,
	tunnels: Option<moq_relay::kixel::Tunnels>,
	trigger: moq_relay::shutdown::Trigger,
	task: tokio::task::JoinHandle<()>,
	_dir: tempfile::TempDir,
}

/// A relay on every transport, whose auth server grants everything and calls each connection by
/// its path.
async fn spawn(set: impl FnOnce(&mut Config)) -> Running {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.cert = vec![cert];
	config.listen.tls.key = vec![key];
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.ws = true;
	config.kixel.enabled = true;
	set(&mut config);
	let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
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
	let tunnels = relay.cluster().tunnels().cloned();
	let ready = relay.ready();
	let task = tokio::spawn(async move { relay.run().await.expect("the relay failed") });
	ready.wait().await.expect("relay ready");
	Running {
		urls: urls.map(|(transport, url)| (transport, url.parse().unwrap())).into(),
		admitted,
		tunnels,
		trigger,
		task,
		_dir: dir,
	}
}

/// One end of a link to the relay.
pub(crate) struct End {
	link: moq_tokio::link::Link,
	pub(crate) switch: Switch,
	port: Port,
	flows: datagram::Switch,
	flow_port: datagram::Port,
	pushes: push::Switch,
	pusher: push::Port,
	/// What the relay says it runs.
	relay: Option<String>,
}

impl End {
	async fn new(url: &Url, path: &str) -> Self {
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
		let (pusher, driver) = pushes
			.attach(&link, Role::Client, push::Limits::default(), kio::clock::now())
			.unwrap();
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

	fn accept(&self, prefix: &str) -> Acceptor {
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

/// Make an open track suitable for a bridge to fill.
fn open_track() -> moq_net::track::Producer {
	moq_net::broadcast::Info::new()
		.produce()
		.create_track(
			"stderr",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap()
}

/// Make a finished track with one group.
pub(crate) fn one_group(payload: &'static [u8]) -> moq_net::track::Producer {
	let source = open_track();
	source
		.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, payload))
		.unwrap()
		.finish()
		.unwrap();
	let _ = source.clone().finish().unwrap();
	source
}

/// Push a finished track from a client and verify the listener sees its identity and epoch.
async fn push_with_identity(
	near: &End,
	at: &str,
	listener: &push::Listener,
	payload: &'static [u8],
	identity: moq_net::Identity,
	epoch: u64,
) {
	let source = one_group(payload);
	let offer = push::Offer::new(Path::new(at).unwrap(), source.name())
		.with_identity(identity.clone())
		.with_epoch(epoch);
	let here = async {
		loop {
			match near.pusher.publish(offer.clone(), &source).unwrap().closed().await {
				Err(push::Error::Refused(push::RefuseCode::UNROUTABLE)) => tokio::task::yield_now().await,
				ended => return ended.unwrap(),
			}
		}
	};
	let there = async {
		let incoming = listener.accept().await;
		assert_eq!(incoming.offer().identity, identity);
		assert_eq!(incoming.offer().epoch, epoch);
		let mut taken = incoming.accept(push::Tune::default());
		let mut group = taken.recv_group().await.unwrap().expect("a group");
		assert_eq!(group.read_frame().await.unwrap().expect("a frame").payload, payload);
		assert!(group.read_frame().await.unwrap().is_none());
		assert!(taken.recv_group().await.unwrap().is_none());
	};
	within(async { tokio::join!(here, there) }).await;
}

/// Push a finished track from the relay itself and verify the listener sees its identity and epoch.
async fn relay_push_with_identity(
	tunnels: &moq_relay::kixel::Tunnels,
	at: &str,
	listener: &push::Listener,
	payload: &'static [u8],
	identity: moq_net::Identity,
	epoch: u64,
	metadata: Metadata,
) {
	let source = one_group(payload);
	let expected_metadata = if metadata.is_empty() {
		Metadata::new([("service", "relay")]).unwrap()
	} else {
		metadata.clone()
	};
	let mut offer = push::Offer::new(Path::new(at).unwrap(), source.name())
		.with_identity(identity.clone())
		.with_epoch(epoch);
	offer.metadata = metadata;
	let here = async {
		loop {
			match tunnels.publish(&offer, &source).await {
				Ok(publish) => return publish.closed().await.unwrap(),
				Err(push::Error::Refused(push::RefuseCode::UNROUTABLE)) => tokio::task::yield_now().await,
				Err(err) => panic!("relay push failed: {err}"),
			}
		}
	};
	let there = async {
		let incoming = listener.accept().await;
		assert_eq!(incoming.offer().identity, identity);
		assert_eq!(incoming.offer().epoch, epoch);
		assert_eq!(incoming.offer().metadata, expected_metadata);
		let mut taken = incoming.accept(push::Tune::default());
		let mut group = taken.recv_group().await.unwrap().expect("a group");
		assert_eq!(group.read_frame().await.unwrap().expect("a frame").payload, payload);
		assert!(group.read_frame().await.unwrap().is_none());
		assert!(taken.recv_group().await.unwrap().is_none());
	};
	within(async { tokio::join!(here, there) }).await;
}

/// Publish from a client once the relay has learned the listener claim.
async fn client_publish(near: &End, offer: &push::Offer, track: &moq_net::track::Producer) -> push::Publish {
	within(async {
		loop {
			match near.pusher.publish(offer.clone(), track) {
				Ok(publish) => return publish,
				Err(push::Error::Refused(push::RefuseCode::UNROUTABLE)) => tokio::task::yield_now().await,
				Err(err) => panic!("client push failed: {err}"),
			}
		}
	})
	.await
}

/// Recover a pushed track's tune from the subscription a forwarded producer observes.
fn push_tune(subscription: &moq_net::track::Subscription) -> Option<push::Tune> {
	let range = subscription.ranges.first()?;
	let max_delay = match range.start {
		moq_net::track::Start::Live { max, .. } => max,
		moq_net::track::Start::Oldest | moq_net::track::Start::Time(_) => None,
		_ => None,
	};
	Some(
		push::Tune::default()
			.with_priority(range.priority)
			.with_order(range.order)
			.with_max_delay(max_delay),
	)
}

/// Forward one pushed track through an embedding program to an unlinked relay.
///
/// This is deliberately the small amount of glue an embedder owns. It rebuilds the track from the
/// incoming subscriber, carries the offer's identity and epoch, follows live tune changes, and
/// crosses refusals and closes in both directions.
async fn forward_push(incoming: push::Incoming, output: moq_relay::kixel::Tunnels) -> Result<(), push::Error> {
	let incoming_offer = incoming.offer();
	let mut offer = push::Offer::new(incoming_offer.path.clone(), incoming_offer.track.clone())
		.with_identity(incoming_offer.identity.clone())
		.with_epoch(incoming_offer.epoch);
	offer.metadata = incoming_offer.metadata.clone();
	let info = incoming.info().clone();
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track(offer.track.clone(), info)
		.expect("a fresh forwarded track");
	let publish = match output.publish(&offer, &track).await {
		Ok(publish) => publish,
		Err(push::Error::Refused(code)) => {
			incoming.refuse(code);
			return Err(push::Error::Refused(code));
		}
		Err(err) => {
			drop(incoming);
			return Err(err);
		}
	};
	let mut tune = publish.accepted().await?;
	let mut source = incoming.accept(tune);
	let mut demand = track.clone();

	loop {
		tokio::select! {
			changed = demand.subscription_changed() => match changed {
				Ok(Some(subscription)) => {
					if let Some(next) = push_tune(&subscription)
						&& next != tune
					{
						tune = next;
						source.update(next);
					}
				}
				Ok(None) | Err(_) => {
					drop(demand);
					drop(source);
					return publish.closed().await;
				}
			},
			ended = publish.closed() => {
				drop(demand);
				drop(source);
				return ended;
			}
			group = source.recv_group() => match group {
				Ok(Some(mut group)) => {
					let first = group.read_frame().await.unwrap().expect("a frame");
					let mut forwarded = track.append_group(first).unwrap();
					while let Some(frame) = group.read_frame().await.unwrap() {
						forwarded.write_frame(frame).unwrap();
					}
					forwarded.finish().unwrap();

				}
				Ok(None) => {
					drop(demand);
					let _finished = track.clone().finish().unwrap();
					return publish.closed().await;
				}
				Err(_) => {
					drop(demand);
					drop(track);
					return publish.closed().await;
				}
			},
		}
	}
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
	let relay = spawn(|config| {
		config.listen.implementation = Some("edge/1".to_owned());
		set(config);
	})
	.await;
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

#[tokio::test]
async fn an_embedded_relay_listens_and_publishes_pushes() {
	kio::clock::host_time(); // real sockets
	let relay = spawn(|config| {
		config.kixel.metadata.insert("service".to_owned(), "relay".to_owned());
	})
	.await;
	let url = relay
		.urls
		.iter()
		.find(|(transport, _)| *transport == Transport::Quic)
		.expect("QUIC listener")
		.1
		.clone();
	let publisher = End::new(&url, "/publisher").await;
	let listener = End::new(&url, "/listener").await;
	let tunnels = relay.tunnels.as_ref().expect("kixel tunnels");

	// The embedding program can wait for a remote listener without opening any groups first.
	let presence = listener
		.pushes
		.listen(push::Claim::new(Path::new("remote").unwrap()))
		.unwrap();
	let remote = Path::new("remote/x").unwrap();
	assert!(within(tunnels.listening(&remote, false)).await);
	drop(presence);
	assert!(!within(tunnels.listening(&remote, true)).await);

	// A client's longer prefix wins over the embedding program's broader claim. Wait until its
	// claim is known before adding the broader one, so the route choice cannot race the push.
	let client = listener
		.pushes
		.listen(push::Claim::new(Path::new("app/db").unwrap()))
		.unwrap();
	let longer = Path::new("app/db/item").unwrap();
	assert!(within(tunnels.listening(&longer, false)).await);
	let embedded = tunnels.listen(push::Claim::new(Path::new("app").unwrap())).unwrap();
	push_with_identity(
		&publisher,
		"app/other",
		&embedded,
		b"embedded",
		moq_net::Identity::random(),
		7,
	)
	.await;
	push_with_identity(
		&publisher,
		longer.as_str(),
		&client,
		b"longer",
		moq_net::Identity::random(),
		8,
	)
	.await;
	assert!(embedded.poll_accept(&kio::Waiter::noop()).is_pending());

	// The same listener also receives a push published by the embedding program, unchanged.
	relay_push_with_identity(
		tunnels,
		"app/db/relay",
		&client,
		b"relay",
		moq_net::Identity::random(),
		9,
		Metadata::default(),
	)
	.await;
	relay_push_with_identity(
		tunnels,
		"app/db/relay-override",
		&client,
		b"relay override",
		moq_net::Identity::random(),
		10,
		Metadata::new([("service", "caller")]).unwrap(),
	)
	.await;

	relay.trigger.start();
	within(relay.task).await.unwrap();
}

#[tokio::test]
async fn an_embedded_program_bridges_pushes_between_unlinked_relays() {
	kio::clock::host_time(); // real sockets
	let left = spawn(|_| {}).await;
	let right = spawn(|_| {}).await;
	let left_url = left
		.urls
		.iter()
		.find(|(transport, _)| *transport == Transport::Quic)
		.expect("left QUIC listener")
		.1
		.clone();
	let right_url = right
		.urls
		.iter()
		.find(|(transport, _)| *transport == Transport::Quic)
		.expect("right QUIC listener")
		.1
		.clone();
	let source = End::new(&left_url, "/source").await;
	let destination = End::new(&right_url, "/destination").await;
	let left_tunnels = left.tunnels.as_ref().expect("left kixel tunnels").clone();
	let right_tunnels = right.tunnels.as_ref().expect("right kixel tunnels").clone();
	// A refusal from the unlinked destination crosses the embedding program back to the source.
	let bridge = left_tunnels
		.listen(push::Claim::new(Path::new("bridge").unwrap()))
		.unwrap();
	let refused_bridge = {
		let output = right_tunnels.clone();
		tokio::spawn(async move { forward_push(bridge.accept().await, output).await })
	};
	let refused_source = one_group(b"refused");
	let refused_offer = push::Offer::new(Path::new("bridge/refused").unwrap(), refused_source.name());
	let refused = client_publish(&source, &refused_offer, &refused_source).await;
	let refused_result = within(refused_bridge).await.unwrap();
	assert!(matches!(
		refused_result,
		Err(push::Error::Refused(push::RefuseCode::UNROUTABLE))
	));
	assert!(matches!(
		within(refused.closed()).await,
		Err(push::Error::Refused(push::RefuseCode::UNROUTABLE))
	));

	let listener = destination
		.pushes
		.listen(push::Claim::new(Path::new("bridge").unwrap()))
		.unwrap();
	let reachable = Path::new("bridge/live").unwrap();
	assert!(within(right_tunnels.listening(&reachable, false)).await);

	// The bridge rebuilds the track, preserves the offer metadata, and sends retunes back to the
	// source after the destination changes priority.
	let bridge = left_tunnels
		.listen(push::Claim::new(Path::new("bridge").unwrap()))
		.unwrap();
	let mut source_track = open_track();
	let identity = moq_net::Identity::random();
	let offer = push::Offer::new(reachable.clone(), source_track.name())
		.with_identity(identity.clone())
		.with_epoch(11);
	let output = right_tunnels.clone();
	let bridge_task = tokio::spawn(async move { forward_push(bridge.accept().await, output).await });
	let source_publish = client_publish(&source, &offer, &source_track).await;
	let incoming = within(listener.accept()).await;
	assert_eq!(incoming.offer().identity, identity);
	assert_eq!(incoming.offer().epoch, 11);
	let low = push::Tune::default().with_priority(-3);
	let mut taken = incoming.accept(low);
	assert_eq!(source_publish.accepted().await.unwrap(), low);
	let initial = within(source_track.subscription_changed()).await.unwrap().unwrap();
	assert_eq!(push_tune(&initial), Some(low));

	source_track
		.append_group(moq_net::frame::Frame::new(
			moq_net::Timestamp::ZERO,
			b"first".as_slice(),
		))
		.unwrap()
		.finish()
		.unwrap();
	let mut group = taken.recv_group().await.unwrap().expect("first forwarded group");
	assert_eq!(
		group.read_frame().await.unwrap().expect("first frame").payload,
		b"first".as_slice()
	);
	assert!(group.read_frame().await.unwrap().is_none());

	let high = push::Tune::default().with_priority(9);
	taken.update(high);
	let changed = within(source_track.subscription_changed()).await.unwrap().unwrap();
	assert_eq!(push_tune(&changed), Some(high));
	source_track
		.append_group(moq_net::frame::Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"second".as_slice(),
		))
		.unwrap()
		.finish()
		.unwrap();
	let mut group = taken.recv_group().await.unwrap().expect("second forwarded group");
	assert_eq!(
		group.read_frame().await.unwrap().expect("second frame").payload,
		b"second".as_slice()
	);
	assert!(group.read_frame().await.unwrap().is_none());
	assert_eq!(source_publish.accepted().await.unwrap(), high);

	let _finished = source_track.clone().finish().unwrap();
	assert!(taken.recv_group().await.unwrap().is_none());
	assert!(source_publish.closed().await.is_ok());
	assert!(within(bridge_task).await.unwrap().is_ok());

	// Dropping the destination's accepted subscriber cuts the bridge and the source push.
	let bridge = left_tunnels
		.listen(push::Claim::new(Path::new("bridge").unwrap()))
		.unwrap();
	let destination_close = open_track();
	let destination_offer = push::Offer::new(Path::new("bridge/destination-close").unwrap(), destination_close.name());
	let output = right_tunnels.clone();
	let bridge_task = tokio::spawn(async move { forward_push(bridge.accept().await, output).await });
	let source_publish = client_publish(&source, &destination_offer, &destination_close).await;
	let incoming = listener.accept().await;
	let taken = incoming.accept(push::Tune::default());
	assert!(source_publish.accepted().await.is_ok());
	drop(taken);
	assert!(matches!(source_publish.closed().await, Err(push::Error::Reset(_))));
	assert!(matches!(within(bridge_task).await.unwrap(), Err(push::Error::Reset(_))));

	// Dropping the source producer cuts the other direction, so the destination subscriber sees it.
	let bridge = left_tunnels
		.listen(push::Claim::new(Path::new("bridge").unwrap()))
		.unwrap();
	let source_close = open_track();
	let source_offer = push::Offer::new(Path::new("bridge/source-close").unwrap(), source_close.name());
	let output = right_tunnels.clone();
	let bridge_task = tokio::spawn(async move { forward_push(bridge.accept().await, output).await });
	let source_publish = client_publish(&source, &source_offer, &source_close).await;
	let incoming = listener.accept().await;
	let mut taken = incoming.accept(push::Tune::default());
	assert!(source_publish.accepted().await.is_ok());
	drop(source_close);
	assert!(taken.recv_group().await.is_err());
	assert!(matches!(source_publish.closed().await, Err(push::Error::Reset(_))));
	assert!(matches!(within(bridge_task).await.unwrap(), Err(push::Error::Reset(_))));

	left.trigger.start();
	right.trigger.start();
	within(left.task).await.unwrap();
	within(right.task).await.unwrap();
}

#[tokio::test]
async fn dropping_an_embedded_listener_withdraws_waiting_pushes_but_not_accepted_ones() {
	kio::clock::host_time(); // real sockets
	let relay = spawn(|_| {}).await;
	let tunnels = relay.tunnels.as_ref().expect("kixel tunnels");

	let waiting_listener = tunnels.listen(push::Claim::new(Path::new("waiting").unwrap())).unwrap();
	let waiting_path = Path::new("waiting/track").unwrap();
	assert!(within(tunnels.listening(&waiting_path, false)).await);
	let waiting_track = open_track();
	let waiting_offer = push::Offer::new(waiting_path.clone(), waiting_track.name());
	let waiting = within(tunnels.publish(&waiting_offer, &waiting_track)).await.unwrap();
	drop(waiting_listener);
	assert!(!within(tunnels.listening(&waiting_path, true)).await);
	let waiting_closed = waiting.closed().await;
	assert!(
		matches!(waiting_closed, Err(push::Error::Refused(push::RefuseCode::REFUSED))),
		"waiting push ended as {waiting_closed:?}"
	);

	let listener = tunnels.listen(push::Claim::new(Path::new("live").unwrap())).unwrap();
	let live_path = Path::new("live/track").unwrap();
	assert!(within(tunnels.listening(&live_path, false)).await);
	let live_track = open_track();
	let live_offer = push::Offer::new(live_path, live_track.name());
	let live_push = within(tunnels.publish(&live_offer, &live_track)).await.unwrap();
	let incoming = listener.accept().await;
	let mut taken = incoming.accept(push::Tune::default());

	live_track
		.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"kept".as_slice()))
		.unwrap()
		.finish()
		.unwrap();
	let mut group = taken.recv_group().await.unwrap().expect("accepted group");
	assert_eq!(
		group.read_frame().await.unwrap().expect("accepted frame").payload,
		b"kept".as_slice()
	);
	assert!(group.read_frame().await.unwrap().is_none());

	drop(listener);
	assert!(!within(tunnels.listening(&Path::new("live/other").unwrap(), true)).await);
	live_track
		.append_group(moq_net::frame::Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"after-drop".as_slice(),
		))
		.unwrap()
		.finish()
		.unwrap();
	let mut group = taken.recv_group().await.unwrap().expect("group after listener drop");
	assert_eq!(
		group
			.read_frame()
			.await
			.unwrap()
			.expect("frame after listener drop")
			.payload,
		b"after-drop".as_slice()
	);
	assert!(group.read_frame().await.unwrap().is_none());
	let _finished = live_track.clone().finish().unwrap();
	assert!(taken.recv_group().await.unwrap().is_none());
	assert!(live_push.closed().await.is_ok());

	relay.trigger.start();
	within(relay.task).await.unwrap();
}

#[cfg(uring)]
fn io_uring(config: &mut Config) {
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = false;
	config.runtime.io_uring = true;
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
	let url = &relay
		.urls
		.iter()
		.find(|(at, _)| *at == Transport::WebTransport)
		.unwrap()
		.1;
	let mut tls = moq_tokio::tls::Connect::default();
	tls.insecure = Some(true);
	let mut tls = tls.build().unwrap();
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
