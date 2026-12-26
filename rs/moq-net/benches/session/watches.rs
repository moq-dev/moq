//! Empty discovery snapshots, one claim per prefix, and a parent covering the burst.
//! Stream credit is unlimited. Every sample starts with a fresh session so a
//! previous sample's lingering watches cannot answer the next one.

use super::{CLIENT_CACHE, MockConnectOptions, MockPair, Running, connect_mock, fmt, make_origin, origin, runtime};
use moq_net::Prefixes;
use std::time::Duration;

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
	spacing: u64,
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
			"moq-lite-07/{shape}/prefixes={}/readers={}/spacing_ms={}",
			self.prefixes, self.readers, self.spacing
		)
	}
}

pub(crate) fn cases() -> Vec<Case> {
	let mut cases = Vec::new();
	for prefixes in [1, 64, 1024] {
		for shape in [Shape::Empty, Shape::Live, Shape::Parent] {
			for readers in [1, 8, 32] {
				for spacing in [0, 10, 60] {
					if spacing != 0 && (prefixes == 1024 || readers == 32) {
						continue;
					}
					cases.push(Case {
						prefixes,
						readers,
						shape,
						spacing,
					});
				}
			}
		}
	}
	cases
}

pub(crate) struct Watches {
	pair: MockPair,
	_claims: Vec<origin::Route>,
	scopes: Vec<origin::Consumer>,
	case: Case,
	watches: Vec<origin::Routes>,
	report: bool,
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
			pair,
			_claims: claims,
			scopes,
			case,
			watches: Vec::new(),
			report: std::env::var_os("MOQ_WATCH_REPORT").is_some(),
		}
	})
}

pub(crate) fn open(room: &mut Running<Watches>) {
	let (rt, room) = room.parts();
	rt.block_on(async {
		if room.case.spacing != 0 {
			tokio::time::pause();
			room.pair.client_transport.set_latency(Duration::from_millis(20));
			stagger(room).await;
			room.pair.client_transport.set_latency(Duration::ZERO);
			tokio::time::resume();
			return;
		}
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

/// Swole measures CPU and retained bytes. Set MOQ_WATCH_REPORT to emit the
/// simulated latencies and Announce Stream traffic separately on a single run.
async fn stagger(room: &mut Watches) {
	let case = room.case;
	let report = room.report;
	let groups = room.scopes.iter().enumerate().map(|(i, scope)| async move {
		if i != 0 {
			kio::clock::sleep(Duration::from_millis(i as u64 * case.spacing)).await;
		}
		let start = kio::clock::now();
		let elapsed = || kio::clock::now().duration_since(start).as_millis();
		let mut watches: Vec<_> = (0..case.readers).map(|_| scope.routes()).collect();
		let miss = async {
			if matches!(case.shape, Shape::Live) {
				return None;
			}
			assert!(scope.request("", None).await.is_err());
			Some(elapsed())
		};
		let readers = futures_util::future::join_all(watches.iter_mut().map(|watch| async {
			let claim = if matches!(case.shape, Shape::Live) {
				let event = kio::wait(|w| watch.poll_next(w)).await.unwrap();
				assert_eq!(event.kind, origin::RouteKind::Start);
				Some(elapsed())
			} else {
				None
			};
			kio::wait(|w| watch.poll_synced(w)).await;
			assert!(!watch.is_closed());
			(claim, elapsed())
		}));
		let (times, missing) = futures_util::future::join(readers, miss).await;
		if report {
			eprintln!("{case} index={i} claim_sync_ms={times:?} miss_ms={missing:?}");
		}
		// Close alternating scopes as they settle, retaining the rest for the heap sample.
		if i % 2 == 1 {
			watches.clear();
		}
		watches
	});
	room.watches = futures_util::future::join_all(groups)
		.await
		.into_iter()
		.flatten()
		.collect();
	if report {
		let streams: Vec<_> = [&room.pair.client_transport, &room.pair.server_transport]
			.into_iter()
			.flat_map(|side| side.uni_writes(3))
			.collect();
		let bytes: usize = streams.iter().map(|data| data.len() + 1).sum();
		eprintln!("{case} streams={} bytes={bytes}", streams.len());
	}
}
