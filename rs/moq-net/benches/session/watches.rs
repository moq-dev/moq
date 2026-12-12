//! Empty discovery snapshots, one claim per watch, and a parent covering the burst.
//! Stream credit is unlimited. Every sample starts with a fresh session so a
//! previous sample's lingering watches cannot answer the next one.

use super::{CLIENT_CACHE, MockConnectOptions, MockPair, Running, connect_mock, fmt, make_origin, origin, runtime};
use moq_net::Prefixes;

#[derive(Clone, Copy)]
enum Shape {
	Empty,
	Live,
	Parent,
}

#[derive(Clone, Copy)]
pub(crate) struct Case {
	prefixes: usize,
	readers: usize,
	shape: Shape,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let shape = match self.shape {
			Shape::Empty => "empty",
			Shape::Live => "live",
			Shape::Parent => "parent",
		};
		write!(
			f,
			"moq-lite-07/{shape}/prefixes={}/readers={}",
			self.prefixes, self.readers
		)
	}
}

pub(crate) fn cases() -> Vec<Case> {
	let mut cases = Vec::new();
	for prefixes in [1, 64, 1024] {
		for readers in [1, 8, 32] {
			cases.push(Case {
				prefixes,
				readers,
				shape: Shape::Empty,
			});
		}
		for shape in [Shape::Live, Shape::Parent] {
			cases.push(Case {
				prefixes,
				readers: 1,
				shape,
			});
		}
	}
	cases
}

pub(crate) struct Watches {
	_pair: MockPair,
	_claims: Vec<origin::Route>,
	scopes: Vec<origin::Consumer>,
	case: Case,
	watches: Vec<origin::Routes>,
}

pub(crate) fn connect(case: Case) -> Running<Watches> {
	Running::retired(runtime(), async move {
		let (publisher, _) = make_origin(1, Some(CLIENT_CACHE), false);
		let (subscriber, _) = make_origin(2, Some(CLIENT_CACHE), false);
		let mut claims = Vec::new();
		let mut scopes = Vec::new();
		for i in 0..case.prefixes {
			let path = match case.shape {
				Shape::Parent if i == 0 => "room".to_owned(),
				_ => format!("room/{i}"),
			};
			if matches!(case.shape, Shape::Live) {
				let claim = publisher.route(path.as_str(), origin::RouteOptions::hidden()).unwrap();
				claim.announce().unwrap();
				claims.push(claim);
			}
			scopes.push(subscriber.consume().scope(path.as_str(), &Prefixes::all()).unwrap());
		}
		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.client_discovers_all = false;
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber);
		let pair = connect_mock(options).await;
		Watches {
			_pair: pair,
			_claims: claims,
			scopes,
			case,
			watches: Vec::new(),
		}
	})
}

pub(crate) fn open(room: &mut Running<Watches>) {
	let (rt, room) = room.parts();
	rt.block_on(async {
		for scope in &room.scopes {
			room.watches.extend((0..room.case.readers).map(|_| scope.routes()));
		}
		for watch in &mut room.watches {
			if matches!(room.case.shape, Shape::Live) {
				let event = kio::wait(|w| watch.poll_next(w)).await.unwrap();
				assert_eq!(event.kind, origin::RouteKind::Start);
				assert!(event.announce.prefix.is_empty());
			}
			kio::wait(|w| watch.poll_synced(w)).await;
			assert!(!watch.is_closed());
		}
	});
}
