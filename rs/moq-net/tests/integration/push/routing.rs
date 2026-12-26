use std::collections::BTreeMap;

use kio::clock::sim;
use kixel_net::{goaway::Goaway, link::CloseCode, route::NodeName};
use moq_net::link::push::{Error, Listener, RefuseCode, Subscriber, Switch};

use super::support::*;

/// Who takes a track pushed at `at`, telling by the prefix and Identity it is listened at under.
async fn taken(from: &Switch, at: &str, listeners: &[(&str, &Listener)]) -> Option<String> {
	let source = track("t");
	let push = match from.publish(&offer(at, "t", "agent"), &source).await {
		Ok(push) => push,
		Err(Error::Refused(RefuseCode::UNROUTABLE)) => return None,
		Err(err) => panic!("{err}"),
	};
	settle().await;
	let mut names = Vec::new();
	for (name, listener) in listeners {
		while let std::task::Poll::Ready(incoming) = listener.poll_accept(&kio::Waiter::noop()) {
			assert_eq!(incoming.offer().path, path(at));
			names.push(*name);
			incoming.refuse(RefuseCode::UNINTERESTED);
		}
	}
	let refused = push.closed().await.unwrap_err();
	match names[..] {
		[name] => Some(name.to_owned()),
		[] => {
			assert!(matches!(refused, Error::Refused(RefuseCode::UNROUTABLE)), "{refused}");
			None
		}
		_ => panic!("{at} went to {names:?}"),
	}
}

/// The longest prefix takes a track wherever it is listened at, and a prefix ends where a segment
/// does.
#[test]
fn the_longest_prefix_takes_a_track() {
	run(async {
		let (producer, a, b, far) = (end(), relay(1), relay(2), end());
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a).cost(100), Side::mesh(&b).cost(100)).await;
		let _third = connect(Side::client(&far), Side::serving(&b)).await;
		let near = listen(&a, "app", "near");
		let mid = listen(&b, "app/db", "mid");
		let deep = listen(&far, "app/db/1", "deep");
		settle().await;
		let listeners = [("near", &near), ("mid", &mid), ("deep", &deep)];
		for (at, by) in [
			("app", Some("near")),
			("app/dbs", Some("near")),
			("app/db", Some("mid")),
			("app/db/11", Some("mid")),
			("app/db/1", Some("deep")),
			("app/db/1/x", Some("deep")),
			("ap", None),
			("other", None),
		] {
			assert_eq!(taken(&producer, at, &listeners).await.as_deref(), by, "{at}");
		}
	});
}

/// Of several that listen at one prefix the closest takes a track, and the next once that one
/// leaves, however it does: by dropping its claim, losing its link, or being drained.
#[test]
fn the_closest_listener_takes_it_until_it_leaves() {
	run(async {
		let (producer, a, b, c) = (end(), relay(1), relay(2), relay(3));
		let (one, two, three, four) = (end(), end(), end(), end());
		let _entry = connect(Side::client(&producer), Side::serving(&a)).await;
		let _ab = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _bc = connect(Side::mesh(&b), Side::mesh(&c)).await;
		let _ac = connect(Side::mesh(&a).cost(5), Side::mesh(&c).cost(5)).await;
		let _first = connect(Side::client(&one), Side::serving(&a)).await;
		let (lost, _second) = connect(Side::client(&two).cost(2), Side::serving(&a).cost(2)).await;
		let (_three, drained) = connect(Side::client(&three), Side::serving(&b)).await;
		let _fourth = connect(Side::client(&four), Side::serving(&c)).await;
		let [l1, l2, l3, l4] =
			[(&one, "1"), (&two, "2"), (&three, "3"), (&four, "4")].map(|(at, name)| listen(at, "pool", name));
		settle().await;

		assert_eq!(
			taken(&producer, "pool/x", &[("1", &l1), ("2", &l2), ("3", &l3), ("4", &l4)])
				.await
				.as_deref(),
			Some("1")
		);
		drop(l1);
		settle().await;
		assert_eq!(
			taken(&producer, "pool/x", &[("2", &l2), ("3", &l3), ("4", &l4)])
				.await
				.as_deref(),
			Some("2")
		);
		lost.link.close(CloseCode::NO_ERROR, "");
		settle().await;
		assert_eq!(
			taken(&producer, "pool/x", &[("3", &l3), ("4", &l4)]).await.as_deref(),
			Some("3")
		);
		drained.link.goaway(Goaway::new()).unwrap();
		settle().await;
		assert_eq!(
			taken(&producer, "pool/x", &[("3", &l3), ("4", &l4)]).await.as_deref(),
			Some("4")
		);
	});
}

/// A pinned track reaches the claim it names or none.
#[test]
fn a_pin_reaches_its_claim_alone() {
	run(async {
		let (producer, a, b) = (end(), relay(1), relay(2));
		let (entry, _first) = connect(Side::client(&producer), Side::serving(&a)).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _near = listen(&a, "", "near");
		let far = listen(&b, "", "far");
		settle().await;
		let source = track("t");
		let _push = publish(
			&producer,
			offer("x", "t", "agent").with_listener(identity("far")),
			&source,
		)
		.await;
		far.accept().await.refuse(RefuseCode::REFUSED);
		let node: NodeName = b.node().me();
		// Only a relay knows which node announces a claim.
		let _push = entry
			.port
			.publish(offer("x", "t", "agent").with_node(node), &source)
			.unwrap();
		far.accept().await.refuse(RefuseCode::REFUSED);
		let nobody = offer("x", "t", "agent").with_listener(identity("nobody"));
		let refused = producer.publish(&nobody, &source).await.unwrap_err();
		assert!(matches!(refused, Error::Refused(RefuseCode::UNROUTABLE)), "{refused}");
	});
}

/// An end that forwards nothing passes on nobody else's track, and a track never goes back over
/// the link it came by.
#[test]
fn nothing_is_echoed() {
	run(async {
		let (producer, a, b) = (end(), relay(1), relay(2));
		let _first = connect(Side::client(&producer), Side::serving(&a)).await;
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let listener = listen(&a, "", "a");
		settle().await;
		// The only claim b knows is a's own, back over the link.
		let source = track("t");
		let push = near.port.publish(offer("x", "t", "agent"), &source).unwrap();
		let refused = push.closed().await.unwrap_err();
		assert!(matches!(refused, Error::Refused(RefuseCode::UNROUTABLE)), "{refused}");
		assert!(listener.poll_accept(&kio::Waiter::noop()).is_pending());
	});
}

/// `producers` ephemeral tracks into `entries`, taken by whichever of `pool` they reach: how many
/// each one got, with every group exactly once.
async fn fan_in(entries: &[Switch], pool: &[(&str, Listener)], producers: usize) -> BTreeMap<String, usize> {
	let mut kept = Vec::new();
	for index in 0..producers {
		let producer = end();
		let link = connect(Side::client(&producer), Side::serving(&entries[index % entries.len()])).await;
		kept.push((producer, link, format!("agent-{index}")));
	}
	settle().await;
	let mut pushes = Vec::new();
	for (producer, _, name) in &kept {
		let source = track("stderr");
		for at in 0..3 {
			append(&source, at, name);
		}
		let push = publish(producer, offer("logs/x", "stderr", name), &source).await;
		pushes.push((push, source.finish().unwrap()));
	}
	settle().await;
	let mut counts = BTreeMap::new();
	let mut seen = std::collections::BTreeSet::new();
	let mut takers = Vec::new();
	for (name, listener) in pool {
		while let std::task::Poll::Ready(incoming) = listener.poll_accept(&kio::Waiter::noop()) {
			*counts.entry((*name).to_owned()).or_default() += 1;
			let who = incoming.offer().identity.to_string();
			assert!(seen.insert(who.clone()), "{who} came twice");
			takers.push((who, incoming.accept(all())));
		}
	}
	assert_eq!(seen.len(), producers);
	for (who, mut taken) in takers {
		check(&who, &mut taken).await;
	}
	for (push, _) in &pushes {
		push.closed().await.unwrap();
	}
	counts
}

async fn check(who: &str, taken: &mut Subscriber) {
	// Each comes on a stream of its own, so in any order.
	let mut came = rest(taken).await;
	came.sort();
	assert_eq!(came, [group(0, who), group(1, who), group(2, who)]);
}

/// More than a hundred producers in a triangle and in a diamond of relays each reach the closest
/// collector once, and the claims never move for it.
#[test]
fn a_crowd_reaches_the_closest_collector_once() {
	run(async {
		let relays = [1, 2, 3].map(relay);
		let [a, b, c] = &relays;
		let _ab = connect(Side::mesh(a), Side::mesh(b)).await;
		let _bc = connect(Side::mesh(b), Side::mesh(c)).await;
		let _ca = connect(Side::mesh(c), Side::mesh(a)).await;
		let (east, west) = (end(), end());
		let _east = connect(Side::client(&east), Side::serving(a)).await;
		let _west = connect(Side::client(&west), Side::serving(b)).await;
		let pool = [
			("east", listen(&east, "logs", "east")),
			("west", listen(&west, "logs", "west")),
		];
		settle().await;
		let counts = fan_in(&relays[..2], &pool, 120).await;
		assert_eq!(
			counts,
			[("east", 60), ("west", 60)].map(|(at, n)| (at.to_owned(), n)).into()
		);
	});
	run(async {
		// 1 reaches 4 through 2 or 3, and nobody listens before 4.
		let relays = [1, 2, 3, 4].map(relay);
		let [a, b, c, d] = &relays;
		let _ab = connect(Side::mesh(a), Side::mesh(b)).await;
		let _ac = connect(Side::mesh(a), Side::mesh(c)).await;
		let _bd = connect(Side::mesh(b), Side::mesh(d)).await;
		let _cd = connect(Side::mesh(c), Side::mesh(d)).await;
		let collector = end();
		let _out = connect(Side::client(&collector), Side::serving(d)).await;
		let pool = [("only", listen(&collector, "logs", "only"))];
		settle().await;
		assert_eq!(
			fan_in(&relays[..1], &pool, 120).await,
			[("only".to_owned(), 120)].into()
		);
	});
}

/// A collector that goes, by drain or by disconnecting, costs its producers a push each, and the
/// next one reaches whoever is left.
#[test]
fn producers_fail_over() {
	for drains in [true, false] {
		run(async move {
			let (producer, a, b) = (end(), relay(1), relay(2));
			let (one, two) = (end(), end());
			let _entry = connect(Side::client(&producer), Side::serving(&a)).await;
			let _mesh = connect(Side::mesh(&a), Side::mesh(&b)).await;
			let (near, served) = connect(Side::client(&one), Side::serving(&a)).await;
			let _far = connect(Side::client(&two), Side::serving(&b)).await;
			let (first, second) = (listen(&one, "logs", "one"), listen(&two, "logs", "two"));
			settle().await;
			let source = track("t");
			append(&source, 0, "a");
			let push = publish(&producer, offer("logs/x", "t", "agent"), &source).await;
			let mut taken = first.accept().await.accept(all());
			assert_eq!(next(&mut taken).await, Some(group(0, "a")));
			match drains {
				true => {
					served.link.goaway(Goaway::new()).unwrap();
					settle().await;
					// What it already takes goes on until it hangs up.
					append(&source, 10, "b");
					assert_eq!(next(&mut taken).await, Some(group(10, "b")));
					drop(taken);
				}
				false => near.link.close(CloseCode::NO_ERROR, ""),
			}
			assert!(matches!(push.closed().await, Err(Error::Reset(_))));
			settle().await;
			let _push = publish(&producer, offer("logs/x", "t", "agent"), &source).await;
			let mut taken = second.accept().await.accept(all());
			assert_eq!(next(&mut taken).await.unwrap().0, 0);
		});
	}
}

/// A publisher may wait for somewhere to push to, and hear once there no longer is.
#[test]
fn a_publisher_waits_for_a_listener() {
	run(async {
		let (producer, a) = (end(), relay(1));
		let _entry = connect(Side::client(&producer), Side::serving(&a)).await;
		settle().await;
		let waiting = {
			let producer = producer.clone();
			sim::spawn(async move { producer.listening(&path("logs/x"), false).await })
		};
		settle().await;
		assert_eq!(taken(&producer, "logs/x", &[]).await, None);
		let listener = listen(&a, "logs", "a");
		assert!(waiting.await.unwrap());
		assert_eq!(
			taken(&producer, "logs/x", &[("a", &listener)]).await.as_deref(),
			Some("a")
		);
		drop(listener);
		assert!(!producer.listening(&path("logs/x"), true).await);
	});
}
