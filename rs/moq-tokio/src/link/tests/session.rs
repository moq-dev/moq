//! MoQ sessions run over links, beside tunnels.

use super::*;
use crate::link::{Services, Tunnels};

/// A client whose sessions run over links, with tunnels of its own beside them.
fn linking(switch: &Switch) -> Client {
	let tunnels = Tunnels::new(switch.clone(), stream::Config::new(Role::Client))
		.with_accept(Grant::tunnel().accept)
		.with_dial(Grant::tunnel().dial);
	// Older versions have the URL carry the token too.
	let mut config = crate::connect::Config {
		version: vec!["moq-lite-07".parse().unwrap()],
		..Default::default()
	};
	config.tls.insecure = Some(true);
	let client = config.init(Default::default()).unwrap().with_reconnect(false);
	client.with_link(Services::default().with_tunnels(tunnels))
}

fn switch() -> Switch {
	let (switch, timers) = Switch::new(None, kio::clock::now());
	crate::runtime::spawn(timers.run());
	switch
}

/// Take a client's link, running MoQ into `origin` and tunnels through `switch` over it.
fn admit(request: super::super::Request, origin: moq_net::origin::Producer, switch: &Switch) -> moq_net::Session {
	let service = moq_net::link::Service::new().with_subscriber(origin);
	let role = Role::Relay(Arc::new(|_| Some(Metadata::default())));
	let tunnels = Tunnels::new(switch.clone(), stream::Config::new(role));
	let config = tunnels.attach(service.config().unwrap()).with_grant(Grant::all());
	let link = request.ok(config).unwrap();
	let now = kio::clock::now();
	crate::runtime::spawn(tunnels.start(&link, now).unwrap().run());
	let (session, driver) = service.start(&link, now).unwrap();
	crate::client::drive(driver);
	session
}

/// One dial brings up a link that carries the broadcasts of one end and the tunnels of both, on
/// every transport, with what the server is told to admit it by.
#[tokio::test]
async fn a_session_shares_its_link_with_tunnels() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(Some(Config::default())).await;
	let mut peers = serve(server.listener);
	let (tls, tls_url) = over_tls(Some(Config::default())).await;
	let mut tls_peers = serve(tls);
	for (transport, url) in server.urls.into_iter().chain([(Transport::Tls, tls_url)]) {
		let (published, heard) = (crate::origin::spawn(), crate::origin::spawn());
		let _broadcast = published.route("cam", Default::default()).unwrap();
		let (near, far) = (switch(), switch());
		let accepts = near.accept(Claim::new(Path::new("svc").unwrap())).unwrap();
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
		assert_eq!(connection.transport(), Some(transport));
		let event = within(announced.next()).await.unwrap();
		assert!(
			matches!(&event, moq_net::announce::Event::Present(update) if update.prefix.as_str() == "cam"),
			"{transport}: {event:?}"
		);
		// The server finds its way to what the client accepts, over the same link.
		let mut dialed = within(far.dial(&dial("svc/echo"))).await.unwrap();
		let (_send, _recv) = within(accepts.accept()).await.accept();
		within(dialed.answer.accepted()).await.unwrap();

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
		let connecting = linking(&switch()).with_publisher(&published).connect(url);
		let server::Peer::Moq(request) = within(peers.recv()).await.unwrap() else {
			panic!("{transport}: a link");
		};
		let session = within(request.with_subscriber(heard).ok()).await.unwrap();
		assert!(session.link().is_none());
		let connection = within(connecting.into_future()).await.unwrap();
		assert_eq!(connection.version(), Some(session.version()), "{transport}");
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
		assert_eq!(connection.transport(), Some(transport));
	}
}
