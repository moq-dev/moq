#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use super::*;
use crate::{Timestamp, broadcast, frame::Frame};
use futures_util::FutureExt;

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

/// Readers caught up on an open group of a logical track, as its route switches.
pub struct HeadSwitch {
	routes: Producer,
	_logical: track::RouteProducer,
	_outgoing: track::Producer,
	group: group::Producer,
	incoming: track::Producer,
	readers: Vec<(track::Subscriber, group::Consumer)>,
}

impl HeadSwitch {
	/// Each of `readers` read all `frames` the outgoing route delivered of the group.
	pub fn new(readers: usize, frames: usize) -> Self {
		let routes = Producer::new();
		let info = Arc::new(broadcast::Info::default());
		let logical = track::RouteRequest::new(info.clone(), "video", routes.consume()).accept(track::Info::timed());
		let copy = || track::Producer::new(info.clone(), "video", track::Info::timed());
		let (outgoing, incoming) = (copy(), copy());
		let mut group = outgoing.create_empty(group::Info { start: 0 }).unwrap();
		for i in 0..frames as u64 {
			group
				.write_frame(Frame::new(Timestamp::from_millis(i).unwrap(), b"x".as_ref()))
				.unwrap();
		}
		routes.serve(outgoing.consume());
		let waiter = kio::Waiter::noop();
		let readers = (0..readers)
			.map(|_| {
				let mut reader = logical
					.consume()
					.subscribe(Subscription::default().with_ranges([track::Range::ALL]))
					.now_or_never()
					.unwrap()
					.unwrap();
				#[expect(clippy::panic, reason = "the benchmark holds the group before subscribing")]
				let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&waiter) else {
					panic!("expected the held group")
				};
				for _ in 0..frames {
					assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
				}
				assert!(group.poll_read_frame(&waiter).is_pending());
				(reader, group)
			})
			.collect();
		Self {
			routes,
			_logical: logical,
			_outgoing: outgoing,
			group,
			incoming,
			readers,
		}
	}

	/// Switch routes, resuming every reader on the incoming one past the frames held.
	pub fn switch(mut self) -> Self {
		self.routes.serve(self.incoming.consume());
		for (reader, _) in &mut self.readers {
			assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
		}
		self
	}

	/// [`Self::switch`], onto a copy of the group that starts well past the `frames` held, so it
	/// can neither adopt them nor continue a reader.
	pub fn gapped(self, frames: usize) -> (Self, group::Producer) {
		let this = self.switch();
		let start = 2 * frames as u64 + Self::ROUNDS as u64;
		#[expect(clippy::panic, reason = "nothing else holds the group")]
		let Ok(track::Received::Group(mut rest)) = this.incoming.create_group_at(group::Info { start: 0 }, start, 0..0)
		else {
			panic!("expected the rest of the group")
		};
		rest.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_ref()))
			.unwrap();
		(this, rest)
	}

	/// Frames [`Self::poll`] has the outgoing route still deliver.
	pub const ROUNDS: usize = 16;

	/// Deliver each frame on the outgoing route: every reader reads it, then checks whether the
	/// incoming copy continues the group and waits again.
	pub fn poll(mut self) -> Self {
		let waiter = kio::Waiter::noop();
		for _ in 0..Self::ROUNDS {
			let at = Timestamp::from_millis(self.group.frame_count() as u64).unwrap();
			self.group.write_frame(Frame::new(at, b"x".as_ref())).unwrap();
			for (_, group) in &mut self.readers {
				assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
				assert!(group.poll_read_frame(&waiter).is_pending());
			}
		}
		self
	}
}
