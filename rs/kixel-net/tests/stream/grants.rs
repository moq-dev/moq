use kio::clock::sim;
use kixel_net::{
	auth::Grant,
	link::ResetCode,
	stream::{Error, Metadata, RefuseCode, Role},
	transport::poll::RecvStream as _,
};

use crate::stream::support::*;

fn refused(code: RefuseCode) -> Error {
	Error::Refused(code)
}

/// `dial` and `accept` stand alone: what a grant says of MoQ opens no tunnel.
#[test]
fn a_media_grant_carries_no_tunnel() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice")).grant(Grant::moq())).await;
		let _acceptor = accept(&a, "svc");
		let _claimed = accept(&edge, "mine");
		settle().await;

		let mut near = client.port.dial(dial("svc")).unwrap();
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			refused(RefuseCode::UNAUTHORIZED)
		);
		assert_eq!(
			a.dial(&dial("mine")).await.unwrap_err(),
			refused(RefuseCode::UNROUTABLE),
			"the claim is not taken either"
		);
	});
}

/// Each verb covers whole segments of its own paths.
#[test]
fn a_grant_covers_only_its_paths() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let grant = Grant::default()
			.with_dial(prefixes(&["svc/a"]))
			.with_accept(prefixes(&["mine"]));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice")).grant(grant)).await;
		let _echo = echo(accept(&a, "svc"));
		let _mine = echo(accept(&edge, "mine/x"));
		let _other = echo(accept(&edge, "other"));
		settle().await;

		let mut near = client.port.dial(dial("svc/a/b")).unwrap();
		near.answer.accepted().await.unwrap();
		for path in ["svc", "svc/ab", "mine/x"] {
			let mut near = client.port.dial(dial(path)).unwrap();
			assert_eq!(
				near.answer.accepted().await.unwrap_err(),
				refused(RefuseCode::UNAUTHORIZED),
				"{path}"
			);
		}
		let mut near = a.dial(&dial("mine/x/y")).await.unwrap();
		near.answer.accepted().await.unwrap();
		assert_eq!(
			a.dial(&dial("other")).await.unwrap_err(),
			refused(RefuseCode::UNROUTABLE)
		);
	});
}

/// Only a relay says who dials. An end that does so without being one is turned away, rather than
/// believed or quietly corrected.
#[test]
fn a_client_that_says_who_dials_is_refused() {
	sim::run(async {
		let (pretender, a) = (end(), relay(1));
		let (client, _entry) = connect(
			Side::client(&pretender).role(Role::Mesh),
			Side::serving(&a, who("alice")),
		)
		.await;
		let _acceptor = accept(&a, "svc");

		for metadata in [who("root"), Metadata::default()] {
			let mut near = client.port.dial(dial("svc").with_metadata(metadata)).unwrap();
			assert_eq!(
				near.answer.accepted().await.unwrap_err(),
				refused(RefuseCode::UNAUTHORIZED),
				"even one that says nobody"
			);
		}

		// An honest client is told at once.
		let honest = end();
		let (client, _entry) = connect(Side::client(&honest), Side::serving(&a, who("alice"))).await;
		let said = client.port.dial(dial("svc").with_metadata(who("root")));
		assert!(matches!(said, Err(Error::Invalid(_))));
	});
}

/// Only a cluster peer carries tunnels for others. A client granted everything that names a node of
/// its own draws none toward the relays behind it, and is told of none.
#[test]
fn a_client_never_routes() {
	sim::run(async {
		for peer in [true, false] {
			let (a, near, far) = (relay(1), relay(2), relay(3));
			let side = match peer {
				true => Side::mesh(&a),
				false => Side::serving(&a, who("mallory")),
			};
			let _entry = connect(Side::mesh(&near), side).await;
			let _behind = connect(Side::mesh(&near), Side::mesh(&far)).await;
			let (_theirs, _ours) = (echo(accept(&far, "theirs")), echo(accept(&a, "ours")));
			settle().await;

			for (from, at, node) in [(&a, "theirs", 3), (&far, "ours", 1)] {
				let node = kixel_net::route::NodeName::new(kixel_net::NodeId::new(node).unwrap());
				let dialed = from.dial(&dial(at).with_node(node)).await;
				assert_eq!(dialed.is_ok(), peer, "{at}: {dialed:?}");
			}
		}
	});
}

/// Nobody known stays nobody known, however many relays pass it on.
#[test]
fn empty_metadata_crosses_as_it_is() {
	sim::run(async {
		let (edge, a, b, far) = (end(), relay(1), relay(2), end());
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, Metadata::default())).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&far), Side::serving(&b, who("bob"))).await;
		let acceptor = accept(&far, "svc");
		settle().await;

		let _near = client.port.dial(dial("svc")).unwrap();
		assert!(acceptor.accept().await.metadata().is_empty());
	});
}

/// The metadata is looked up by path, in the client's own paths, for each dial anew.
#[test]
fn metadata_is_what_the_grant_says_of_the_path() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let said = std::sync::Arc::new(std::sync::Mutex::new("alice"));
		let says = said.clone();
		let lookup = move |path: &kixel_net::Path| Some(who(&format!("{} at {path}", *says.lock().unwrap())));
		let (client, _entry) = connect(
			Side::client(&edge),
			Side::mesh(&a)
				.role(Role::Relay(std::sync::Arc::new(lookup)))
				.root("acme"),
		)
		.await;
		let acceptor = accept(&a, "acme/svc");

		let mut near = client.port.dial(dial("svc/1")).unwrap();
		let incoming = acceptor.accept().await;
		assert_eq!(incoming.metadata(), &who("alice at svc/1"));
		let (_send, mut recv) = incoming.accept();
		near.answer.accepted().await.unwrap();

		*said.lock().unwrap() = "alicia";
		let _next = client.port.dial(dial("svc/2")).unwrap();
		assert_eq!(acceptor.accept().await.metadata(), &who("alicia at svc/2"));
		write(&mut near.send, "still open").await;
		assert_eq!(read(&mut recv, 10).await, "still open");
	});
}

/// A relay that can say nothing of who dials refuses the dial, rather than say nobody does.
#[test]
fn a_dial_nothing_is_known_of_is_refused() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let nobody = Role::Relay(std::sync::Arc::new(|_| None));
		let (client, _entry) = connect(Side::client(&edge), Side::mesh(&a).role(nobody)).await;
		let _acceptor = accept(&a, "svc");

		let mut near = client.port.dial(dial("svc")).unwrap();
		let answer = near.answer.accepted().await;
		assert!(matches!(answer, Err(Error::Refused(RefuseCode::UNAUTHORIZED))));
	});
}

/// A grant that no longer covers a tunnel cuts it, on whichever side the grant was, and leaves
/// the rest alone.
#[test]
fn narrowing_a_grant_cuts_what_it_no_longer_covers() {
	sim::run(async {
		let (edge, a, far) = (end(), relay(1), end());
		let (client, entry) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let (_acceptor, exit) = connect(Side::client(&far), Side::serving(&a, who("bob"))).await;
		let (red, blue) = (accept(&far, "red"), accept(&far, "blue"));
		settle().await;

		let mut tunnels = Vec::new();
		for (path, acceptor) in [("red", &red), ("blue", &blue)] {
			let mut near = client.port.dial(dial(path)).unwrap();
			let far = acceptor.accept().await.accept();
			let back = near.answer.accepted().await.unwrap();
			tunnels.push((near.send, back, far));
		}
		let (blue_tunnel, red_tunnel) = (tunnels.pop().unwrap(), tunnels.pop().unwrap());
		let cut = Error::Reset(ResetCode::UNAUTHORIZED);

		// Renewed to cover as much, nothing changes.
		entry
			.link
			.grant(Grant::tunnel().with_expires(kio::clock::Wall::from_unix_secs(1 << 32)));
		settle().await;
		entry.link.grant(Grant::tunnel().with_dial(prefixes(&["blue"])));
		let (_send, mut back, (_far_send, mut far_recv)) = red_tunnel;
		assert_eq!(back.read_chunk(1).await.unwrap_err(), cut);
		assert_eq!(far_recv.read_chunk(1).await.unwrap_err(), cut);
		let mut near = client.port.dial(dial("red")).unwrap();
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			refused(RefuseCode::UNAUTHORIZED)
		);

		let (mut send, mut back, (_far_send, mut far_recv)) = blue_tunnel;
		write(&mut send, "fine").await;
		assert_eq!(read(&mut far_recv, 4).await, "fine");
		exit.link.grant(Grant::tunnel().with_accept(prefixes(&["red"])));
		assert_eq!(back.read_chunk(1).await.unwrap_err(), cut);
		assert_eq!(far_recv.read_chunk(1).await.unwrap_err(), cut);
		let mut near = client.port.dial(dial("blue")).unwrap();
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			refused(RefuseCode::UNROUTABLE)
		);
	});
}

/// A tunnel stays while any credential covers it, so a token can be replaced under it.
#[test]
fn a_tunnel_outlives_the_credential_it_opened_under() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let (client, entry) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let acceptor = accept(&a, "svc");
		let mut near = client.port.dial(dial("svc")).unwrap();
		let (_send, mut recv) = acceptor.accept().await.accept();
		let mut back = near.answer.accepted().await.unwrap();

		let _renewed = client
			.link
			.present(kixel_net::link::Credential::new("renewed").unwrap());
		let auth = entry.link.auth().await.unwrap();
		let issued = auth.grant(Grant::tunnel().with_dial(prefixes(&["svc"])));
		settle().await;
		entry.link.grant(Grant::default());
		settle().await;
		write(&mut near.send, "still open").await;
		assert_eq!(read(&mut recv, 10).await, "still open");

		drop(issued);
		assert_eq!(
			back.read_chunk(1).await.unwrap_err(),
			Error::Reset(ResetCode::UNAUTHORIZED)
		);
	});
}
