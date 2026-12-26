use kixel_net::auth::Grant;
use moq_net::link::push::{Error, RefuseCode};

use super::support::*;

fn refused(err: &Error, code: RefuseCode) {
	assert!(matches!(err, Error::Refused(got) if *got == code), "{err}");
}

/// `push` and `listen` stand alone: what a grant says of anything else opens none, and neither
/// implies the other.
#[test]
fn other_grants_carry_no_push() {
	run(async {
		let everything_else = Grant::all().with_push(prefixes(&[])).with_listen(prefixes(&[]));
		for (grant, pushes, listens) in [
			(everything_else, false, false),
			(Grant::moq(), false, false),
			(Grant::tunnel(), false, false),
			(Grant::default().with_push(prefixes(&[""])), true, false),
			(Grant::default().with_listen(prefixes(&[""])), false, true),
		] {
			let (edge, a) = (end(), relay(1));
			let (client, _entry) = connect(Side::client(&edge), Side::serving(&a).grant(grant)).await;
			let there = listen(&a, "there", "a");
			let here = listen(&edge, "here", "edge");
			settle().await;
			let source = track("t");

			// It is told of no listener it may not push to, and asking anyway does not help.
			let known = edge.publish(&offer("there", "t", "edge"), &source).await;
			assert_eq!(known.is_ok(), pushes);
			drop(known);
			let push = client.port.publish(offer("there", "t", "edge"), &source).unwrap();
			settle().await;
			let came = there.poll_accept(&kio::Waiter::noop()).is_ready();
			assert_eq!(came, pushes);
			if !pushes {
				refused(&push.closed().await.unwrap_err(), RefuseCode::UNAUTHORIZED);
			}

			// Its claim counts for nothing without the right to listen.
			let known = a.publish(&offer("here", "t", "a"), &source).await;
			assert_eq!(known.is_ok(), listens);
			settle().await;
			assert_eq!(here.poll_accept(&kio::Waiter::noop()).is_ready(), listens);
		}
	});
}

/// Each verb covers whole segments of its own paths, which start at the link's root.
#[test]
fn a_grant_covers_only_its_paths() {
	run(async {
		let (edge, a) = (end(), relay(1));
		let grant = Grant::default()
			.with_push(prefixes(&["logs/a"]))
			.with_listen(prefixes(&["mine"]));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a).root("app").grant(grant)).await;
		let all = listen(&a, "app/logs", "a");
		let mine = listen(&edge, "mine/x", "edge");
		let _other = listen(&edge, "other", "edge");
		settle().await;
		let source = track("t");

		let _push = publish(&edge, offer("logs/a/b", "t", "edge"), &source).await;
		assert_eq!(all.accept().await.offer().path, path("app/logs/a/b"));
		for at in ["logs", "logs/ab", "mine/x"] {
			let push = client.port.publish(offer(at, "t", "edge"), &source).unwrap();
			refused(&push.closed().await.unwrap_err(), RefuseCode::UNAUTHORIZED);
		}
		let _push = publish(&a, offer("app/mine/x", "t", "a"), &source).await;
		assert_eq!(mine.accept().await.offer().path, path("mine/x"));
		refused(
			&a.publish(&offer("app/other", "t", "a"), &source).await.unwrap_err(),
			RefuseCode::UNROUTABLE,
		);
	});
}

/// Narrowing a grant cuts what it no longer covers, whichever end it came from, and nothing else.
#[test]
fn a_narrowed_grant_cuts_what_it_covered() {
	run(async {
		let (producer, a, collector) = (end(), relay(1), end());
		let (_producer, inward) = connect(Side::client(&producer), Side::serving(&a)).await;
		let (_collector, outward) = connect(Side::client(&collector), Side::serving(&a)).await;
		let listeners = ["one", "two", "three"].map(|at| listen(&collector, at, at));
		settle().await;
		let source = track("t");
		let mut pushes = Vec::new();
		let mut takers = Vec::new();
		for (at, listener) in ["one", "two", "three"].iter().zip(&listeners) {
			pushes.push(publish(&producer, offer(at, "t", "agent"), &source).await);
			takers.push(listener.accept().await.accept(all()));
		}
		settle().await;
		inward.link.grant(Grant::all().with_push(prefixes(&["two", "three"])));
		let why = pushes[0].closed().await.unwrap_err();
		assert!(
			matches!(&why, Error::Reset(moq_net::StreamError::Unauthorized)),
			"{why}"
		);
		outward
			.link
			.grant(Grant::all().with_listen(prefixes(&["one", "three"])));
		let why = pushes[1].closed().await.unwrap_err();
		assert!(matches!(&why, Error::Reset(_)), "{why}");
		for taken in &mut takers[..2] {
			assert!(taken.recv_group().await.is_err());
		}
		append(&source, 0, "still");
		assert_eq!(next(&mut takers[2]).await, Some(group(0, "still")));
		refused(
			&producer
				.publish(&offer("one", "t", "agent"), &source)
				.await
				.unwrap_err(),
			RefuseCode::UNROUTABLE,
		);
	});
}
