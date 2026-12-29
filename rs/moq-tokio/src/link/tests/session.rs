//! MoQ sessions run over links, beside tunnels and datagram flows.

use super::*;
use crate::link::{Datagrams, Services, Tunnels};
use kixel_net::datagram;

/// What one end routes beside MoQ.
struct Switches {
	tunnels: Switch,
	flows: datagram::Switch,
}

impl Switches {
	fn new() -> Self {
		let (tunnels, timers) = Switch::new(None, kio::clock::now());
		crate::runtime::spawn(timers.run());
		let (flows, timers) = datagram::Switch::new(None, kio::clock::now());
		crate::runtime::spawn(timers.run());
		Self { tunnels, flows }
	}
}

/// A client whose sessions run over links, with tunnels and flows of its own beside them.
fn linking(switches: &Switches) -> Client {
	let Grant { dial, accept, .. } = Grant::tunnel();
	let tunnels = Tunnels::new(switches.tunnels.clone(), stream::Config::new(Role::Client))
		.with_accept(accept.clone())
		.with_dial(dial.clone());
	let datagrams = Datagrams::new(switches.flows.clone(), datagram::Config::new(Role::Client))
		.with_accept(accept)
		.with_dial(dial);
	// Older versions have the URL carry the token too.
	let mut config = crate::connect::Config {
		version: vec!["moq-lite-07".parse().unwrap()],
		..Default::default()
	};
	config.tls.insecure = Some(true);
	let client = config.init(Default::default()).unwrap().with_reconnect(false);
	client.with_link(Services::default().with_tunnels(tunnels).with_datagrams(datagrams))
}

/// Take a client's link, running MoQ into `origin` and the rest through `switches` over it.
fn admit(request: super::super::Request, origin: moq_net::origin::Producer, switches: &Switches) -> moq_net::Session {
	let service = moq_net::link::Service::new().with_subscriber(origin);
	let role = Role::Relay(Arc::new(|_| Some(Metadata::default())));
	let tunnels = Tunnels::new(switches.tunnels.clone(), stream::Config::new(role.clone()));
	let datagrams = Datagrams::new(switches.flows.clone(), datagram::Config::new(role));
	let config = datagrams
		.attach(tunnels.attach(service.config().unwrap()))
		.with_grant(Grant::all());
	let link = request.ok(config).unwrap();
	let now = kio::clock::now();
	crate::runtime::spawn(tunnels.start(&link, now).unwrap().run());
	crate::runtime::spawn(datagrams.start(&link).unwrap().run());
	let (session, driver) = service.start(&link, now).unwrap();
	crate::client::drive(driver);
	session
}

/// One dial brings up a link that carries the broadcasts of one end and the tunnels and flows of
/// both, on every transport, with what the server is told to admit it by.
#[tokio::test]
async fn a_session_shares_its_link_with_tunnels_and_flows() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(Some(Config::default())).await;
	let mut peers = serve(server.listener);
	let (tls, tls_url) = over_tls(Some(Config::default())).await;
	let mut tls_peers = serve(tls);
	for (transport, url) in server.urls.into_iter().chain([(Transport::Tls, tls_url)]) {
		let (published, heard) = (crate::origin::spawn(), crate::origin::spawn());
		let _broadcast = published.route("cam", Default::default()).unwrap();
		let (near, far) = (Switches::new(), Switches::new());
		let claim = Claim::new(Path::new("svc").unwrap());
		let accepts = near.tunnels.accept(claim.clone()).unwrap();
		let flows = near.flows.accept(claim).unwrap();
		let client = linking(&near)
			.with_publisher(&published)
			.with_credentials(vec!["secret".parse().unwrap()]);

		let connecting = client.connect(url);
		let peers = match transport {
			Transport::Tls => &mut tls_peers,
			_ => &mut peers,
		};
		let request = accept_link(peers).await;
		assert_eq!(request.transport(), transport);
		assert_eq!(
			(request.path(), request.query()),
			("/room", Some("key=1")),
			"{transport}"
		);
		let credential = request.peer().credential.as_ref().map(|token| token.as_bytes().clone());
		assert_eq!(credential, Some(Bytes::from_static(b"secret")), "{transport}");
		let mut announced = heard.consume().announced();
		let session = admit(request, heard, &far);
		assert!(session.link().is_some());

		let connection = within(connecting.into_future()).await.unwrap();
		assert_eq!(connection.live().unwrap().transport, transport);
		let event = within(announced.next()).await.unwrap();
		assert!(
			matches!(&event, moq_net::announce::Event::Present(update) if update.prefix.as_str() == "cam"),
			"{transport}: {event:?}"
		);
		// The server finds its way to what the client accepts, over the same link.
		let mut dialed = within(far.tunnels.dial(&dial("svc/echo"))).await.unwrap();
		let (_send, _recv) = within(accepts.accept()).await.accept();
		within(dialed.answer.accepted()).await.unwrap();
		let mut dialed = within(far.flows.dial(&dial("svc/echo"))).await.unwrap();
		let flow = within(flows.accept()).await.accept();
		assert!(
			within(dialed.accepted()).await.unwrap().max_datagram_size() > 0,
			"{transport}"
		);
		assert!(flow.max_datagram_size() > 0, "{transport}");

		drop(connection);
		within(session.closed()).await;
	}
}

/// A client that would rather have a link takes a session from a server without them, and one that
/// takes no tunnels still gets its session.
#[tokio::test]
async fn a_peer_without_links_gets_the_session_alone() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(None).await;
	let mut peers = serve(server.listener);
	for (transport, url) in server.urls {
		let (published, heard) = (crate::origin::spawn(), crate::origin::spawn());
		let _broadcast = published.route("cam", Default::default()).unwrap();
		let mut announced = heard.consume().announced();
		let connecting = linking(&Switches::new()).with_publisher(&published).connect(url);
		let server::Peer::Moq(request) = within(peers.recv()).await.unwrap() else {
			panic!("{transport}: a link");
		};
		let session = within(request.with_subscriber(heard).ok()).await.unwrap();
		assert!(session.link().is_none());
		let connection = within(connecting.into_future()).await.unwrap();
		assert_eq!(connection.live().unwrap().version, session.version(), "{transport}");
		within(announced.next()).await.unwrap();
	}
}

/// A client left at its defaults never offers a link, whatever the server takes.
#[tokio::test]
async fn a_client_offers_no_links_by_default() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(Some(Config::default())).await;
	let mut peers = serve(server.listener);
	for (transport, url) in server.urls {
		let connecting = client().connect(url);
		let server::Peer::Moq(request) = within(peers.recv()).await.unwrap() else {
			panic!("{transport}: a link");
		};
		let _session = within(request.ok()).await.unwrap();
		let connection = within(connecting.into_future()).await.unwrap();
		assert_eq!(connection.live().unwrap().transport, transport);
	}
}

/// One grant covers tunnels and flows alike, so a link that would give each its own is refused.
#[tokio::test]
async fn tunnels_and_flows_share_their_rights() {
	let switches = Switches::new();
	let dial = Grant::tunnel().dial;
	let tunnels = Tunnels::new(switches.tunnels.clone(), stream::Config::new(Role::Client)).with_dial(dial.clone());
	let datagrams = Datagrams::new(switches.flows.clone(), datagram::Config::new(Role::Client));
	let both = Services::default()
		.with_tunnels(tunnels)
		.with_datagrams(datagrams.clone());
	assert!(matches!(both.rights(), Err(stream::Error::Invalid(_))));
	let both = both.with_datagrams(datagrams.with_dial(dial.clone()));
	assert_eq!(both.rights().unwrap(), Some((&dial, &Default::default())));
	assert_eq!(Services::default().rights().unwrap(), None);
}
