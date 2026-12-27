//! Who the relays say a push is from.

use std::sync::{Arc, Mutex};

use kixel_net::{
	stream::{Metadata, Role},
	transport::poll::{RecvStream as _, SendStream as _, Session as _},
};
use moq_net::link::push::{Error, RefuseCode};

use super::support::*;

async fn refused(push: moq_net::link::push::Publish, code: RefuseCode) {
	let err = push.closed().await.unwrap_err();
	assert!(matches!(&err, Error::Refused(got) if *got == code), "{err}");
}

/// The first relay says who publishes and those past it repeat that, nobody known included. Two that
/// use one Identity stay two.
#[test]
fn a_listener_hears_what_the_first_relay_said() {
	run(async {
		let (a, b, collector) = (relay(1), relay(2), end());
		let _mesh = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _exit = connect(Side::client(&collector), Side::naming(&b, who("collector"))).await;
		let listener = listen(&collector, "logs", "c");
		settle().await;
		let source = track("t");
		for relay in [&a, &b] {
			let mut held = Vec::new();
			for said in [who("alice"), who("bob"), Metadata::default()] {
				let edge = end();
				let link = connect(Side::client(&edge), Side::naming(relay, said.clone())).await;
				settle().await;
				let push = publish(&edge, offer("logs", "t", "same"), &source).await;
				let taken = listener.accept().await.accept(all());
				assert_eq!(taken.offer().identity, identity("same"));
				assert_eq!(taken.offer().metadata, said);
				held.push((link, push, taken));
			}
		}
	});
}

/// It is looked up by path, in the client's own paths, for each push anew. A relay with nothing to say
/// refuses, rather than say it is nobody.
#[test]
fn a_push_is_named_by_its_path() {
	run(async {
		let (edge, a) = (end(), relay(1));
		let said = Arc::new(Mutex::new(Some("alice")));
		let says = said.clone();
		let role = Role::Relay(Arc::new(move |path| {
			(*says.lock().unwrap()).map(|user| who(&format!("{user} at {path}")))
		}));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a).role(role).root("acme")).await;
		let listener = listen(&a, "acme/logs", "a");
		let source = track("t");
		let push = |at| client.port.publish(offer(at, "t", "edge"), &source).unwrap();

		let first = push("logs/1");
		let taken = listener.accept().await.accept(all());
		assert_eq!(taken.offer().metadata, who("alice at logs/1"));
		*said.lock().unwrap() = Some("alicia");
		let _second = push("logs/2");
		assert_eq!(listener.accept().await.offer().metadata, who("alicia at logs/2"));
		*said.lock().unwrap() = None;
		refused(push("logs/3"), RefuseCode::UNAUTHORIZED).await;
		assert!(first.poll_closed(&kio::Waiter::noop()).is_pending());
		assert_eq!(taken.offer().metadata, who("alice at logs/1"));
	});
}

/// Only a relay says who publishes. An end that does so without being one is turned away, and an
/// honest client is told at once.
#[test]
fn a_client_that_says_who_publishes_is_refused() {
	run(async {
		let (pretender, honest, a) = (end(), end(), relay(1));
		let (claiming, _entry) = connect(
			Side::client(&pretender).role(Role::Mesh),
			Side::naming(&a, who("alice")),
		)
		.await;
		let (client, _entry) = connect(Side::client(&honest), Side::naming(&a, who("alice"))).await;
		let listener = listen(&a, "logs", "a");
		settle().await;
		let source = track("t");
		for metadata in [who("root"), Metadata::default()] {
			let mut offer = offer("logs", "t", "edge");
			offer.metadata = metadata;
			let push = claiming.port.publish(offer, &source).unwrap();
			refused(push, RefuseCode::UNAUTHORIZED).await;
		}
		let mut offer = offer("logs", "t", "edge");
		offer.metadata = who("root");
		let direct = client.port.publish(offer.clone(), &source);
		assert!(matches!(direct, Err(Error::Invalid(_))));
		let routed = honest.publish(&offer, &source).await;
		assert!(matches!(routed, Err(Error::Invalid(_))));
		assert!(listener.poll_accept(&kio::Waiter::noop()).is_pending());
	});
}

/// A relay that is another's client passes on nobody else's tracks, which would all pass for its own.
#[test]
fn a_client_passes_on_only_its_own() {
	run(async {
		let (edge, site, hub) = (end(), relay(1), relay(2));
		let (client, _entry) = connect(Side::client(&edge), Side::naming(&site, who("alice"))).await;
		let _uplink = connect(Side::mesh(&site).role(Role::Client), Side::naming(&hub, who("site"))).await;
		let listener = listen(&hub, "logs", "hub");
		settle().await;
		let source = track("t");
		let push = client.port.publish(offer("logs", "t", "edge"), &source).unwrap();
		refused(push, RefuseCode::UNROUTABLE).await;
		let _push = publish(&site, offer("logs", "t", "site"), &source).await;
		assert_eq!(listener.accept().await.offer().metadata, who("site"));
	});
}

/// Metadata that breaks a rule spoils its own push, on a link that goes on carrying others.
#[test]
fn bad_metadata_refuses_one_push() {
	run(async {
		let (a, b) = (relay(1), relay(2));
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let listener = listen(&b, "logs", "b");
		settle().await;
		let source = track("t");
		let _before = near.port.publish(offer("logs", "t", "a"), &source).unwrap();
		listener.accept().await.accept(all());
		// A PUBLISH of path `logs`, track `t`, Identity `a`, and Publish ID 99.
		let head = b"\x04logs\x01t\x01a\x00\x00\x00\x00\x00\x80\x00\x00\x63";
		// The same key twice.
		let entries = [3, 1, b'k', 0, 1, b'k', 0];
		let length = (head.len() + entries.len()) as u8;
		let message = [&[0x32, length][..], head, &entries].concat();
		let (mut send, mut recv) = near.link.session().open_bi(Default::default()).await.unwrap();
		let mut rest = &message[..];
		while !rest.is_empty() {
			send.write_buf(&mut rest).await.unwrap();
		}
		let mut answer = Vec::new();
		while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
			answer.extend_from_slice(&chunk);
		}
		assert_eq!(answer, [1, 1, 6]);
		let _after = near.port.publish(offer("logs", "t", "a"), &source).unwrap();
		listener.accept().await.accept(all());
	});
}
