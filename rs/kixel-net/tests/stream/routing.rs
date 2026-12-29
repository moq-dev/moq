use kio::clock::sim;
use kixel_net::{
	NodeId,
	auth::Grant,
	link::CloseCode,
	route::NodeName,
	stream::{Acceptor, Claim, Error, Metadata, Port, RefuseCode, Switch},
};

use crate::stream::support::*;

/// Accept every tunnel, and say to each which acceptor took it.
fn answer(name: &'static str, acceptor: Acceptor) -> sim::JoinHandle<()> {
	sim::spawn(async move {
		loop {
			let (mut send, _recv) = acceptor.accept().await.accept();
			write(&mut send, name).await;
			kixel_net::transport::poll::SendStream::finish(&mut send).unwrap();
		}
	})
}

fn named(switch: &Switch, prefix: &str, name: &'static str) -> sim::JoinHandle<()> {
	let claim = Claim::new(path(prefix)).with_identity(identity(name));
	answer(name, switch.accept(claim).unwrap())
}

/// Who took `dial`, or how it was refused.
async fn took(port: &Port, dial: kixel_net::stream::Dial) -> Result<String, Error> {
	let mut near = port.dial(dial).unwrap();
	let mut back = near.answer.accepted().await?;
	Ok(String::from_utf8(read_all(&mut back).await?).unwrap())
}

const UNROUTABLE: Result<String, Error> = Err(Error::Refused(RefuseCode::UNROUTABLE));

/// The longest claim that covers a path takes it, wherever it is and whatever it costs, and a
/// prefix ends where a segment does.
#[test]
fn the_longest_prefix_takes_a_dial() {
	sim::run(async {
		let (edge, a, b, far) = (end(), relay(1), relay(2), end());
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let _second = connect(Side::mesh(&a).cost(100), Side::mesh(&b).cost(100)).await;
		let _third = connect(Side::client(&far), Side::serving(&b, who("bob"))).await;
		let _near = named(&a, "app", "near");
		let deep = accept(&far, "app/db/1");
		let _mid = named(&b, "app/db", "mid");
		settle().await;

		let _deep = answer("deep", deep);
		for (at, by) in [
			("app", "near"),
			("app/web", "near"),
			("app/dbs", "near"),
			("app/db", "mid"),
			("app/db/2", "mid"),
			("app/db/11", "mid"),
			("app/db/1", "deep"),
			("app/db/1/x/y", "deep"),
		] {
			assert_eq!(took(&client.port, dial(at)).await.as_deref(), Ok(by), "{at}");
		}
		for at in ["", "ap", "other"] {
			assert_eq!(took(&client.port, dial(at)).await, UNROUTABLE, "{at}");
		}
	});
}

/// The empty prefix covers whatever no longer one does.
#[test]
fn a_claim_of_everything_is_the_last_resort() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, Metadata::default())).await;
		let _all = named(&a, "", "all");
		let _one = named(&a, "one", "one");
		for (at, by) in [("", "all"), ("two/three", "all"), ("one/two", "one")] {
			assert_eq!(took(&client.port, dial(at)).await.as_deref(), Ok(by), "{at}");
		}
	});
}

/// Of claims to the same prefix, the cheapest to reach takes a dial, and one that names an
/// Identity or a node gets that one or none.
#[test]
fn a_dial_takes_the_cheapest_claim_or_the_one_it_names() {
	sim::run(async {
		let (edge, a, b, c) = (end(), relay(1), relay(2), relay(3));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let (near, _second) = connect(Side::mesh(&a).cost(1), Side::mesh(&b).cost(1)).await;
		let _third = connect(Side::mesh(&a).cost(5), Side::mesh(&c).cost(5)).await;
		let _fourth = connect(Side::mesh(&b).cost(50), Side::mesh(&c).cost(50)).await;
		let _b = named(&b, "svc", "b");
		let _c = named(&c, "svc", "c");
		settle().await;

		let node = |id| NodeName::new(NodeId::new(id).unwrap());
		assert_eq!(took(&client.port, dial("svc")).await.as_deref(), Ok("b"));
		let to_c = dial("svc").with_identity(identity("c"));
		assert_eq!(took(&client.port, to_c.clone()).await.as_deref(), Ok("c"));
		let at_c = dial("svc").with_node(node(3));
		assert_eq!(took(&client.port, at_c.clone()).await.as_deref(), Ok("c"));
		assert_eq!(
			took(&client.port, to_c.clone().with_node(node(3))).await.as_deref(),
			Ok("c")
		);
		for nobody in [
			dial("svc").with_identity(identity("d")),
			dial("svc").with_node(node(4)),
			to_c.with_node(node(2)),
		] {
			assert_eq!(took(&client.port, nobody).await, UNROUTABLE);
		}

		// The next dial goes around a link that was lost.
		near.link.close(CloseCode::NO_ERROR, "");
		settle().await;
		assert_eq!(took(&client.port, dial("svc")).await.as_deref(), Ok("c"));
		let to_b = dial("svc").with_identity(identity("b"));
		assert_eq!(took(&client.port, to_b).await.as_deref(), Ok("b"), "through c");
	});
}

/// What a dial names narrows the claims before the longest prefix of them is chosen, so it reaches
/// the one it names behind a longer one of someone else's.
#[test]
fn a_named_claim_is_found_behind_a_longer_one() {
	sim::run(async {
		let (edge, a, b, c) = (end(), relay(1), relay(2), relay(3));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::mesh(&a), Side::mesh(&c)).await;
		let _broad = named(&b, "app", "broad");
		let _deep = named(&c, "app/db", "deep");
		settle().await;

		assert_eq!(took(&client.port, dial("app/db")).await.as_deref(), Ok("deep"));
		let identity = dial("app/db").with_identity(identity("broad"));
		assert_eq!(took(&client.port, identity).await.as_deref(), Ok("broad"));
		let node = dial("app/db").with_node(NodeName::new(NodeId::new(2).unwrap()));
		assert_eq!(took(&client.port, node).await.as_deref(), Ok("broad"));
	});
}

/// Each end sees the paths below its own root, and says nothing of the rest.
#[test]
fn each_end_sees_paths_below_its_root() {
	sim::run(async {
		let (edge, a, far) = (end(), relay(1), end());
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice")).root("acme")).await;
		let _second = connect(Side::client(&far), Side::serving(&a, who("bob")).root("acme/db")).await;
		let acceptor = accept(&far, "one");
		let _outside = named(&a, "one", "outside");
		settle().await;

		let _near = client.port.dial(dial("db/one/two")).unwrap();
		let incoming = acceptor.accept().await;
		assert_eq!(incoming.path(), &path("one/two"));
		assert_eq!(incoming.prefix(), &path("one"));
		assert_eq!(took(&client.port, dial("one")).await, UNROUTABLE);

		// The relay dials by its own paths.
		let _near = a.dial(&dial("acme/db/one")).await.unwrap();
		assert_eq!(acceptor.accept().await.path(), &path("one"));
	});
}

/// An end with two relays is no way between them: it neither tells one what the other claims nor
/// passes on what one dials.
#[test]
fn an_end_passes_nothing_on() {
	sim::run(async {
		let (edge, a, b) = (end(), relay(1), relay(2));
		let (_first, to_edge) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let _second = connect(Side::client(&edge), Side::serving(&b, who("alice"))).await;
		let _svc = named(&b, "svc", "b");
		settle().await;
		assert_eq!(
			a.dial(&dial("svc")).await.unwrap_err(),
			Error::Refused(RefuseCode::UNROUTABLE)
		);
		assert_eq!(took(&to_edge.port, dial("svc")).await, UNROUTABLE, "asked outright");
	});
}

/// A link between relays that covers part of the tree carries what is claimed there, both ways,
/// and nothing else.
#[test]
fn a_scoped_link_carries_its_part() {
	sim::run(async {
		let (edge, a, b) = (end(), relay(1), relay(2));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let scope = Grant::default()
			.with_dial(prefixes(&[]))
			.with_accept(prefixes(&["shared"]));
		let back = Grant::default().with_dial(prefixes(&["shared"]));
		let (_ours, _theirs) = connect(Side::mesh(&a).grant(scope), Side::mesh(&b).grant(back)).await;
		let acceptor = accept(&b, "shared");
		let _private = named(&b, "private", "private");
		let _ours_alone = named(&a, "shared/ours", "ours");
		settle().await;

		let _near = client.port.dial(dial("shared/x")).unwrap();
		assert_eq!(acceptor.accept().await.metadata(), &who("alice"));
		assert_eq!(took(&client.port, dial("private")).await, UNROUTABLE);
		drop(acceptor);
		assert_eq!(
			b.dial(&dial("shared/ours")).await.unwrap_err(),
			Error::Refused(RefuseCode::UNROUTABLE)
		);
	});
}
