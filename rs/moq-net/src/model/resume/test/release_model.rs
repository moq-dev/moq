//! A group its cache lets go of at the publisher's max age, unlike one it evicts, fails nobody.
//!
//! Every order, up to a bound, of a route's feed landing group 0, time passing its max age, an
//! attached reader taking it, new readers fetching or subscribing to it through the front, the
//! route's answers to what they ask, and a switch to another route. Each history replays on the
//! real tracks and fills, where the first lookup past the max age has `TrackState::let_go` take
//! the group out of the cache.
//!
//! A reader holding the group reads it whole whenever it does (`HeldReadsOn`). A new reader gets
//! a fresh group from the cache without asking (`FreshIsHit`) and never an expired one
//! (`ExpiredIsMiss`): it waits on a request to the serving route (`NoStrandedRead`), one however
//! many wait (`OneAsk`), and reads or ends as that route answers (`AnswerSettles`). No reader is
//! handed the group twice (`OnceEach`).
//!
//! Left out: live feeds past the group, which judge it instead of its age, a group still open,
//! and more than one group. `reader_model` lets go of groups a replaced copy was left to drain.

use super::*;
use klaw::{Disabled, History};
use std::result::Result;

const MAX_AGE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	/// The first route's feed delivers the group whole.
	Land,
	/// The max age passes on every route.
	Age,
	/// The attached reader takes the group, and holds it unread.
	Take,
	/// A new reader fetches the group.
	Fetch,
	/// A new reader subscribes to the group alone.
	Range,
	/// The serving route answers its request.
	Answer(Answer),
	/// The second route serves.
	Switch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
	Group,
	/// Too old, by the publisher's max age.
	Old,
}

/// What a reader got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Got {
	Waiting,
	Group,
	Nothing,
	Failed,
}

#[derive(Debug, Default)]
struct Seen {
	landed: bool,
	aged: bool,
	switched: bool,
	taken: bool,
	/// The group left the first route's cache.
	released: bool,
	/// The new readers, in the order they came.
	fetch: Option<Got>,
	range: Option<Got>,
	/// Whether the serving route has an unanswered request.
	asked: bool,
	answered: Option<Answer>,
	broken: Option<&'static str>,
}

struct Route {
	track: track::Producer,
	requests: track::Requests,
	pending: Option<track::GroupFill>,
}

impl Route {
	/// A route whose bounded subscription feeds it the group, or that nothing feeds.
	fn new(fed: bool) -> Self {
		let info = crate::track::Info::timed().with_max_age(MAX_AGE);
		let track = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
		track.received();
		track.anchored();
		track.set_fed(track::Fed::Groups(fed.then_some(0..1).into_iter().collect()));
		Self {
			requests: track.requests(),
			track,
			pending: None,
		}
	}
}

struct World {
	front: Producer,
	logical: track::RouteProducer,
	routes: [Route; 2],
	attached: track::Subscriber,
	held: Option<group::Consumer>,
	fetch: Option<kio::Pending<track::Fetching>>,
	range: Option<track::Subscriber>,
	seen: Seen,
}

/// A reader of group 0 alone.
fn only(logical: &track::RouteProducer) -> track::Subscriber {
	let first = track::Range {
		start: track::Start::Oldest,
		end: Some(0),
		..Default::default()
	};
	let subscription = Subscription::default().with_ranges([first]);
	logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
}

/// Write `group` whole, to the end it declares: without one, a reader waits for a later route
/// to hold more.
fn deliver(mut group: group::Producer) {
	group.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	group.finish_at(1).unwrap();
}

/// Whether `group` reads whole.
fn whole(mut group: group::Consumer) -> bool {
	matches!(group.poll_read_frame(&fresh()), Poll::Ready(Ok(Some(_))))
		&& matches!(group.poll_read_frame(&fresh()), Poll::Ready(Ok(None)))
}

impl World {
	fn new() -> Self {
		let front = Producer::new();
		let logical = track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", front.consume())
			.accept(crate::track::Info::timed().with_max_age(MAX_AGE));
		let routes = [Route::new(true), Route::new(false)];
		front.serve(routes[0].track.consume());
		let attached = only(&logical);
		Self {
			front,
			logical,
			routes,
			attached,
			held: None,
			fetch: None,
			range: None,
			seen: Seen::default(),
		}
	}

	fn fail(&mut self, rule: &'static str) {
		self.seen.broken = self.seen.broken.or(Some(rule));
	}

	fn serving(&mut self) -> &mut Route {
		&mut self.routes[usize::from(self.seen.switched)]
	}

	fn apply(&mut self, op: Op) -> Result<(), Disabled> {
		match op {
			Op::Land => {
				deliver(self.routes[0].track.create_empty(group::Info { start: 0 }).unwrap());
				// The bounded subscription it came on is over.
				self.routes[0].track.set_fed(track::Fed::Groups(RangeSet::new()));
				self.seen.landed = true;
			}
			Op::Age => {
				for route in &self.routes {
					elapse(&route.track, MAX_AGE * 2);
				}
				self.seen.aged = true;
			}
			Op::Take => {
				let Poll::Ready(Ok(Some(group))) = self.attached.poll_recv_group(&fresh()) else {
					return Err(Disabled);
				};
				self.held = Some(group);
				self.seen.taken = true;
			}
			Op::Fetch => {
				self.fetch = Some(self.logical.consume().fetch_group(0, None));
				self.seen.fetch = Some(Got::Waiting);
			}
			Op::Range => {
				self.range = Some(only(&self.logical));
				self.seen.range = Some(Got::Waiting);
			}
			Op::Answer(answer) => {
				let request = self.serving().pending.take().ok_or(Disabled)?;
				match answer {
					Answer::Group => {
						deliver(request.accept(None).unwrap().ok_or(Disabled)?);
					}
					Answer::Old => request.reject_old(MAX_AGE),
				}
				self.seen.answered = Some(answer);
			}
			Op::Switch => {
				self.front.serve(self.routes[1].track.consume());
				self.seen.switched = true;
			}
		}
		Ok(())
	}

	/// Poll the new readers, and take what they ask.
	fn poll(&mut self) {
		if self.seen.fetch == Some(Got::Waiting)
			&& let Some(fetch) = &mut self.fetch
		{
			let got = match kio::Task::poll(&mut **fetch, &fresh()) {
				Poll::Pending => Got::Waiting,
				Poll::Ready(Ok(group)) => match whole(group) {
					true => Got::Group,
					false => Got::Failed,
				},
				Poll::Ready(Err(_)) => Got::Nothing,
			};
			self.seen.fetch = Some(got);
		}
		if let Some(range) = &mut self.range {
			let was = self.seen.range;
			let got = match range.poll_recv_group(&fresh()) {
				Poll::Pending => was,
				Poll::Ready(Ok(Some(group))) => match whole(group) {
					_ if was == Some(Got::Group) => return self.fail("OnceEach"),
					true => Some(Got::Group),
					false => Some(Got::Failed),
				},
				Poll::Ready(_) if was == Some(Got::Waiting) => Some(Got::Nothing),
				Poll::Ready(_) => was,
			};
			self.seen.range = got;
		}
		for at in 0..2 {
			let route = &mut self.routes[at];
			// A session drops a request nobody waits on any more.
			route.pending.take_if(|request| !request.is_wanted());
			while let Poll::Ready(request) = route.requests.poll_requested_fill_group(&fresh()) {
				if route.pending.replace(request.unwrap()).is_some() {
					self.seen.broken = self.seen.broken.or(Some("OneAsk"));
				}
			}
		}
		self.seen.asked = self.serving().pending.is_some();
		self.seen.released = self.seen.landed && self.routes[0].track.consume().peek_group(0).is_none();
	}

	fn judge(&mut self, op: Op) {
		let seen = &self.seen;
		let new = match op {
			Op::Fetch => seen.fetch,
			Op::Range => seen.range,
			_ => None,
		};
		let cached = seen.landed && !seen.switched && seen.answered.is_none();
		// The next route never had the group, so its own subscription brings a range that.
		let ranged = seen.range.filter(|_| !seen.switched);
		let waits = [seen.fetch, ranged].contains(&Some(Got::Waiting));
		let settled = matches!(op, Op::Answer(_)) && waits;
		let stranded = waits && !seen.asked && seen.landed;
		match new {
			Some(got) if cached && !seen.aged && got != Got::Group => self.fail("FreshIsHit"),
			Some(got) if cached && seen.aged && got != Got::Waiting => self.fail("ExpiredIsMiss"),
			_ if settled => self.fail("AnswerSettles"),
			_ if stranded => self.fail("NoStrandedRead"),
			_ => {}
		}
	}

	fn finish(mut self) -> Seen {
		if let Some(group) = self.held.take()
			&& !whole(group)
		{
			self.fail("HeldReadsOn");
		}
		if self.seen.taken && matches!(self.attached.poll_recv_group(&fresh()), Poll::Ready(Ok(Some(_)))) {
			self.fail("OnceEach");
		}
		self.seen
	}
}

struct Release {
	/// Whether the cache fails the group past its max age, as it once did, for a rule to catch.
	aborts: bool,
}

impl History for Release {
	type Event = Op;
	type Observation = Seen;

	fn events(&self, _: &[Op], seen: &Seen, out: &mut Vec<Op>) {
		if !seen.landed {
			out.push(Op::Land);
			return;
		}
		if !seen.aged {
			out.push(Op::Age);
		}
		if !seen.taken {
			out.push(Op::Take);
		}
		if seen.fetch.is_none() {
			out.push(Op::Fetch);
		}
		if seen.range.is_none() {
			out.push(Op::Range);
		}
		if seen.asked {
			out.extend([Op::Answer(Answer::Group), Op::Answer(Answer::Old)]);
		}
		if !seen.switched {
			out.push(Op::Switch);
		}
	}

	fn replay(&self, history: &[Op], _: &mut klaw::ReplayCx) -> Result<Seen, Disabled> {
		let mut world = World::new();
		for &op in history {
			world.apply(op)?;
			if self.aborts && op == Op::Age {
				world.routes[0].track.evict_expired_group(0);
			}
			world.poll();
			world.judge(op);
		}
		Ok(world.finish())
	}

	fn invariant(&self, seen: &Seen) -> Result<(), &'static str> {
		seen.broken.map_or(Ok(()), Err)
	}

	fn quiet(&self, _: &Seen) -> Result<(), &'static str> {
		Ok(())
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays release histories")]
fn a_released_group_fails_nobody() {
	klaw::history(Release { aborts: false })
		.up_to(8)
		.cover("a held group is let go", |_, seen| seen.taken && seen.released)
		.cover("asked again", |_, seen| {
			seen.released && seen.fetch == Some(Got::Waiting) && seen.asked
		})
		.cover("fetched again", |_, seen| {
			seen.taken && seen.aged && seen.answered == Some(Answer::Group) && seen.fetch == Some(Got::Group)
		})
		.cover("too old", |_, seen| {
			seen.released && seen.answered == Some(Answer::Old) && seen.fetch == Some(Got::Nothing)
		})
		.cover("a range reads it again", |_, seen| {
			seen.aged && seen.answered == Some(Answer::Group) && seen.range == Some(Got::Group)
		})
		.cover("asked of the next route", |_, seen| {
			seen.released && seen.switched && seen.asked
		})
		.check()
		.unwrap_or_else(|err| panic!("{err}"));
}

#[test]
#[cfg_attr(miri, ignore = "replays release histories")]
fn an_aborted_group_fails_its_reader() {
	let broken = klaw::history(Release { aborts: true }).up_to(8).check();
	assert_eq!(broken.unwrap_err().rule(), Some("HeldReadsOn"));
}
