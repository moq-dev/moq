use super::*;

/// A bounded lite-07 subscription's run loop still waiting on SUBSCRIBE_START, for the
/// `publisher` bench: a wake that finds nothing new ends in the coverage check, and a drop
/// gives up one more of its ranges.
#[cfg(any(test, feature = "_fuzz"))]
pub struct CoverageBench {
	pub(super) run: TrackRun,
	pub(super) writer: Writer<crate::transport::boxed::SendStream, Version>,
	pub(super) track: track::Producer,
	/// The drops not given up yet, the next one last.
	drops: Vec<(Range<u64>, Hole)>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "_fuzz"))]
impl CoverageBench {
	/// Subscribe to `ranges` one-group ranges, then give up the first `skipped` of them, one
	/// wake each. A range is left open, so the start never resolves and nothing is covered.
	pub fn new(ranges: u64, skipped: u64) -> Self {
		assert!(skipped < ranges, "a range must stay open");
		let mut this = Self::spread(ranges, skipped);
		this.give_up(skipped);
		this.check(skipped);
		this
	}

	/// Subscribe to `ranges` one-group ranges, ready to give up the first `drops` of them
	/// with [`Self::give_up`].
	///
	/// Each range starts at a time no group held places, so it may reach back to the group
	/// before it: giving a range up gives that group up too, which starts the range.
	pub fn spread(ranges: u64, drops: u64) -> Self {
		// Every other group, so no two ranges merge into one run.
		let wire = (0..ranges).map(|range| 2 * range..2 * range + 1);
		// Alternating drops and skips keep adjacent ones separate entries in the skipped record.
		let drops = (0..drops.min(ranges))
			.map(|range| {
				let hole = match range % 2 {
					0 => Hole::Drop,
					_ => Hole::Skip,
				};
				((2 * range).saturating_sub(1)..2 * range + 1, hole)
			})
			.collect();
		Self::build(wire, drops)
	}

	/// Give up the next `count` drops, each followed by every wake it causes.
	pub fn give_up(&mut self, count: u64) {
		for _ in 0..count {
			let (groups, hole) = self.drops.pop().expect("a drop left to give up");
			self.track.give_up(groups, hole);
			while self.step().is_ready() {}
		}
	}

	/// Subscribe to one range of `skipped + 1` groups, then give up all but the last, one
	/// wake each. Alternating drops and skips keep each group its own entry in the skipped
	/// record.
	pub fn adjacent(skipped: u64) -> Self {
		let drops = (0..skipped)
			.map(|group| {
				let hole = match group % 2 {
					0 => Hole::Drop,
					_ => Hole::Skip,
				};
				(group..group + 1, hole)
			})
			.collect();
		let mut this = Self::build(std::iter::once(0..skipped + 1), drops);
		this.give_up(skipped);
		this.check(skipped);
		this
	}

	fn build(wire: impl Iterator<Item = Range<u64>>, drops: Vec<(Range<u64>, Hole)>) -> Self {
		let version = Version::Lite07;
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark opens an in-memory stream synchronously")]
		let Poll::Ready(Ok(stream)) =
			session.poll_open_uni(&mut Default::default(), &kio::Waiter::noop(), SendOptions::default())
		else {
			panic!("a memory stream opens at once");
		};
		let group = |group| Some(lite::Anchor::Absolute(track::Position::group(group)));
		let wire: Vec<_> = wire
			.map(|range| lite::Range {
				start: group(range.start),
				end: group(range.end),
				..lite::Range::OPEN
			})
			.collect();
		let bounds = Bounds::new(&wire, None);
		let mut track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"bench",
			track::Info::default(),
		);
		// Keep the feed start pending so partial coverage still exercises held drops.
		track.request_start(Some(0)).unwrap();
		let subscriber = track.subscribe(bounds.groups());
		let steer = kio::Producer::new(Steer::default());
		let ctx = Subscription {
			session,
			id: 0,
			track_name: "bench".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version,
			stamp: None,
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let mut drops = drops;
		drops.reverse();
		let mut this = Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, (steer, Steerings::default())),
			writer: Writer::new(stream, version),
			track,
			drops,
			_peer: peer,
		};
		while this.step().is_ready() {}
		this
	}

	/// Each of the `skipped` drops is held as its own entry, and no start resolved.
	fn check(&self, skipped: u64) {
		assert!(self.run.answer.resolved().is_none(), "no group resolves a start");
		assert_eq!(
			self.run.answer.skipped().expect("unresolved").iter().count() as u64,
			skipped,
			"each drop is its own entry"
		);
	}

	/// One wake with nothing new to serve.
	pub fn wake(&mut self) {
		assert!(self.step().is_pending(), "the open range keeps the subscription parked");
	}

	fn step(&mut self) -> Poll<()> {
		match self.run.poll_step(&mut self.writer, &kio::Waiter::noop()) {
			Poll::Ready(Ok(ControlFlow::Continue(()))) => Poll::Ready(()),
			#[expect(clippy::panic, reason = "the benchmark keeps a subscription range open")]
			Poll::Ready(res) => panic!("the subscription ended: {res:?}"),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// A lite-07 subscription's run loop taking a stream of SUBSCRIBE_UPDATEs, for the
/// `publisher` bench: each edit retires the oldest ranges and adds as many new ones, so the
/// live set keeps its size and an update's cost shows up as a slope over it.
#[cfg(any(test, feature = "_fuzz"))]
pub struct UpdateBench {
	run: TrackRun,
	live: lite::LiveRanges,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	/// The oldest live Range ID.
	oldest: u64,
	priority: u8,
	/// The next Range ID [`Self::retune`] moves.
	retuning: u64,
	track: track::Producer,
	/// Groups left open, so their streams stay in flight.
	_inflight: Vec<crate::group::Producer>,
	routed: Option<track::Routed>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "_fuzz"))]
#[expect(
	deprecated,
	reason = "benches end groups without a declared end until 0.23 removes the call"
)]
impl UpdateBench {
	/// Subscribe to `ranges` one-group time ranges on a track whose groups start at their keys,
	/// so every range resolves without a group held and nothing is served.
	pub fn new(ranges: u64) -> Self {
		Self::with(ranges, false, false)
	}

	/// [`Self::new`] on a relay's front: the subscription reads a logical track straight from
	/// one route's copy, so each update reaches the copy too.
	pub fn routed(ranges: u64) -> Self {
		Self::with(ranges, true, false)
	}

	/// Stream groups across disjoint one-group ranges or ranges all covering every group.
	pub fn inflight(ranges: u64, groups: u64, overlap: bool) -> Self {
		let mut this = Self::with(ranges, false, overlap);
		for id in 0..groups {
			let key = crate::Timestamp::from_millis(2 * id).expect("a small time");
			let group = (this.track)
				.append_group(crate::frame::Frame::new(key, bytes::Bytes::from_static(b"x")))
				.expect("a new group");
			this._inflight.push(group);
		}
		this.settle();
		assert_eq!(this.run.children.len() as u64, groups, "every group streams");
		this
	}

	/// [`Self::routed`] with a history range and a live join the route's copy waits on its
	/// upstream to place, which never answers: the join stays unplaced while groups arrive.
	pub fn unplaced() -> Self {
		let history = lite::Range {
			start: Some(lite::Anchor::Time(0)),
			priority: 2,
			..lite::Range::OPEN
		};
		let join = lite::Range {
			start: Some(lite::Anchor::live(Some(Duration::from_secs(10)))),
			priority: 7,
			..lite::Range::OPEN
		};
		let mut this = Self::with_wire(vec![history, join], true, |copy| {
			copy.received();
			copy.anchored();
			copy.await_edge();
		});
		this.arrive();
		assert!(!this.run.unplaced.is_empty(), "the join waits on its upstream");
		this
	}

	/// A group arriving on the route's copy, served whole.
	pub fn arrive(&mut self) {
		let copy = &mut self.routed.as_mut().expect("a routed bench").copy;
		let key = copy.latest_key().map_or(0, |key| key + 1);
		let millis = crate::Timestamp::from_millis(key).expect("a small time");
		let group = copy
			.append_group(crate::frame::Frame::new(millis, bytes::Bytes::from_static(b"x")))
			.expect("a new group");
		group.finish().expect("an open group");
		self.settle();
	}

	fn with(ranges: u64, routed: bool, overlap: bool) -> Self {
		let wire: Vec<_> = (0..ranges)
			.map(|id| {
				if overlap {
					lite::Range {
						start: Some(lite::Anchor::Time(0)),
						..lite::Range::OPEN
					}
				} else {
					Self::range(id)
				}
			})
			.collect();
		Self::with_wire(wire, routed, |copy| copy.starts_at_keys())
	}

	/// A subscription to `wire`, on a relay's front whose route's copy `copy` prepares when
	/// `routed`.
	fn with_wire(wire: Vec<lite::Range>, routed: bool, copy: impl FnOnce(&track::Producer)) -> Self {
		let version = Version::Lite07;
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark opens an in-memory stream synchronously")]
		let Poll::Ready(Ok(stream)) =
			session.poll_open_uni(&mut Default::default(), &kio::Waiter::noop(), SendOptions::default())
		else {
			panic!("a memory stream opens at once");
		};
		let bounds = Bounds::new(&wire, None);
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"bench",
			track::Info::default()
				.with_timescale(crate::Timescale::MILLI)
				.with_max_age(None),
		);
		track.starts_at_keys();
		let routed = routed.then(|| {
			let routed = track::Routed::new("bench", track.info().clone());
			copy(&routed.copy);
			routed
		});
		let subscriber = match &routed {
			Some(routed) => {
				let pending = routed.logical.consume().subscribe(bounds.groups());
				#[expect(clippy::panic, reason = "the benchmark has already accepted this logical track")]
				let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop()) else {
					panic!("an accepted logical track answers at once");
				};
				subscriber
			}
			None => track.subscribe(bounds.groups()),
		};
		// Each range ranks its groups by its own policy, as a lite-07 SUBSCRIBE sets it.
		let steerings = Steerings::new(version, &wire);
		let steer = steerings.steer(0, Order::default());
		let steer_tx = kio::Producer::new(steer.clone());
		let ctx = Subscription {
			session,
			id: 0,
			track_name: "bench".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer_tx.consume(),
			steer_seen: steer,
			version,
			stamp: None,
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let mut this = Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, (steer_tx, steerings)),
			live: lite::LiveRanges::new(version, &wire),
			writer: Writer::new(stream, version),
			oldest: 0,
			priority: 0,
			retuning: 0,
			track,
			_inflight: Vec::new(),
			routed,
			_peer: peer,
		};
		this.settle();
		this
	}

	/// The one-group range Range ID `id` asks for, each a group of its own while the live
	/// set stays under 8K ranges, small enough that 8K of them fit one SUBSCRIBE.
	fn range(id: u64) -> lite::Range {
		let time = Some(lite::Anchor::Time(2 * id % (1 << 14)));
		lite::Range {
			start: time,
			end: time,
			..lite::Range::OPEN
		}
	}

	/// Retire the `edited` oldest ranges and add as many new ones, then serve until parked.
	pub fn edit(&mut self, edited: u64) {
		let remove = (self.oldest..self.oldest + edited).collect();
		self.oldest += edited;
		let next = self.live.next();
		let add = (next..next + edited).map(Self::range).collect();
		self.apply(
			lite::RangeEdit::Edit {
				remove,
				add,
				retune: Vec::new(),
			},
			0,
		);
	}

	/// Give one live range, the next in turn, a new priority.
	pub fn retune(&mut self) {
		let id = self.oldest + self.retuning;
		self.retuning = (self.retuning + 1) % (self.live.next() - self.oldest);
		self.priority ^= 1;
		let retune = lite::Retune {
			policy: lite::Policy {
				priority: self.priority as i8,
				order: Order::Ascending,
			},
			max: None,
		};
		self.apply(
			lite::RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: vec![(id, retune)],
			},
			0,
		);
	}

	/// Move only the priority, leaving every range live.
	pub fn steer(&mut self) {
		self.priority ^= 1;
		self.apply(self.live.unchanged(), self.priority);
	}

	fn apply(&mut self, ranges: lite::RangeEdit, priority: u8) {
		let update = lite::SubscribeUpdate {
			wanted_group: None,
			priority: priority as i8,
			max_delay: Some(Duration::from_secs(3600)),
			ranges,
			order: Order::Ascending,
		};
		let update = <lite::SubscribeUpdate as Resolve<lite::Subscribe<'static>>>::resolve(update, &mut self.live)
			.expect("a valid edit");
		self.run.update(update);
		self.settle();
	}

	pub(super) fn settle(&mut self) {
		loop {
			match self.run.poll_step(&mut self.writer, &kio::Waiter::noop()) {
				Poll::Ready(Ok(ControlFlow::Continue(()))) => continue,
				#[expect(clippy::panic, reason = "the benchmark edits a live subscription")]
				Poll::Ready(res) => panic!("the subscription ended: {res:?}"),
				Poll::Pending => return,
			}
		}
	}
}
