use super::*;
use crate::{Timestamp, broadcast, frame::Frame};
use futures::FutureExt;

/// A logical track switching between two copies with disjoint skip histories.
pub struct SkipSwitch {
	routes: Producer,
	_logical: track::RouteProducer,
	_outgoing: track::Producer,
	incoming: track::Producer,
	readers: Vec<track::Subscriber>,
	last: u64,
}

impl SkipSwitch {
	/// Each reader asks for one skip, so the work to report results is independent of history.
	pub fn new(readers: usize, runs: u64) -> Self {
		let routes = Producer::new();
		let info = Arc::new(broadcast::Info::default());
		let logical = track::RouteRequest::new(info.clone(), "video", routes.consume()).accept(track::Info::timed());
		let boundary = 4 * runs;
		let copy = |start| {
			let track = track::Producer::new(info.clone(), "video", track::Info::timed());
			track.received();
			track.anchored();
			for i in start..start + runs {
				track.skip_groups(2 * i + 1..2 * i + 2);
			}
			let mut group = track.create_empty(group::Info { start: boundary }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(boundary).unwrap(), b"x".as_ref()))
				.unwrap();
			group.finish().unwrap();
			track
		};
		let outgoing = copy(0);
		let incoming = copy(runs);
		routes.serve(outgoing.consume());
		let last = boundary - 1;
		let readers = (0..readers)
			.map(|_| {
				let mut reader = logical
					.consume()
					.subscribe(Subscription::default().with_ranges([track::Range::ALL]))
					.now_or_never()
					.unwrap()
					.unwrap()
					.with_range(last..);
				assert!(matches!(
					reader.poll_recv_group(&kio::Waiter::noop()),
					Poll::Ready(Ok(Some(_)))
				));
				// A live relay is already polling for drops when its upstream switches.
				assert!(reader.poll_drop(&kio::Waiter::noop()).is_pending());
				reader
			})
			.collect();
		Self {
			routes,
			_logical: logical,
			_outgoing: outgoing,
			incoming,
			readers,
			last,
		}
	}

	/// Switch, poll the below-floor skip on every reader, then release their replaced copies.
	pub fn switch(self) {
		self.routes.serve(self.incoming.consume());
		for mut reader in self.readers {
			#[expect(clippy::panic, reason = "the benchmark injects a skip before reading it")]
			let Poll::Ready((run, track::Hole::Skip)) = reader.poll_drop(&kio::Waiter::noop()) else {
				panic!("expected the incoming skip")
			};
			assert_eq!(run, self.last..self.last + 1);
		}
	}
}
