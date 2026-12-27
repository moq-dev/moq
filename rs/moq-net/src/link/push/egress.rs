//! A track pushed to the peer: its PUBLISH, and the groups it is sent.

use std::{
	sync::Arc,
	task::{Poll, ready},
};

use kixel_net::link::Working;

use super::{
	RefuseCode, Tune,
	driver::{Right, Shared},
	handoff::{Call, End, Feed, Handoff},
	streams::{Rank, Ranked},
};
use crate::{
	Error, Path, StreamError,
	coding::{Closing, Reader, Recv, Writer},
	group,
	lite::{GroupWriter, Version, push},
	priority::{self, Priority, PriorityHandle},
	transport::{
		boxed::{Group, RecvStream, SendStream},
		open::Open,
		poll::{SendGroup as _, SendOptions, Session as _},
	},
};

/// A PUBLISH to the peer.
pub(super) struct Egress {
	shared: Arc<Shared>,
	/// Names the track on this link.
	id: u64,
	call: Call,
	/// Where the peer listens, in its own paths.
	path: Option<Path>,
	stage: Stage,
	_working: Working,
}

enum Stage {
	/// The transport has yet to open a stream.
	Opening(Open),
	Open(Box<Opened>),
	Closed,
}

/// The Publish Stream, once it is open.
struct Opened {
	reader: Reader<RecvStream, Version>,
	sending: Phase,
}

enum Phase {
	/// The peer's answer is awaited.
	Asked(Writer<SendStream, Version>),
	Sending(Writer<SendStream, Version>, Box<Outflow>),
	/// Every group is delivered or given up, and the peer has yet to say it is done too.
	Finished(Closing<SendStream, Version>),
	/// Between two phases.
	Over,
}

impl Phase {
	/// Reset what the peer does not have yet, saying why.
	fn abort(self, err: &Error) {
		match self {
			Self::Asked(writer) | Self::Sending(writer, _) => writer.abort(err),
			Self::Finished(closing) => closing.abort(err),
			Self::Over => {}
		}
	}
}

/// How many groups may wait to be reported lost before no more are opened, for a peer that stops
/// streams but leaves the Publish Stream unread. As many as a [link](super::Limits::groups) has under
/// way at once by default, so one that reads it never has so many outstanding.
const UNREPORTED: usize = 1024;

/// The groups of a track the peer took.
struct Outflow {
	feed: Feed,
	tune: Tune,
	/// Ranks them together, on a transport that can.
	group: Option<Group>,
	/// The one group waiting for stream credit. The rest wait in the track's cache, which ages
	/// them, and one that outranks it takes its place.
	opening: Option<Waiting>,
	shared: Arc<Common>,
	/// The track ended, and no group is left to open.
	drained: bool,
	/// How many streams it opened.
	opened: u64,
	/// The peer is told how many, and nothing more follows.
	ended: bool,
}

struct Waiting {
	group: group::Consumer,
	open: Open,
	rank: Ranking,
}

/// What a track's groups share with it.
struct Common {
	id: u64,
	handoff: Handoff,
	/// The publisher's priority.
	priority: i8,
	/// Groups with a stream.
	inflight: kio::Shared<usize>,
	/// The starts of groups whose stream ended before the peer surely read which one it carried,
	/// until the Publish Stream names them.
	lost: kio::Shared<Vec<u64>>,
}

/// Where a group's stream is ranked.
enum Ranking {
	/// In its track's send group, by its start.
	Group,
	/// Among all of the link's, on a transport without send groups.
	Queue(PriorityHandle),
}

impl Ranking {
	/// The priority to open or send a stream of group `key` at, kept current by `waiter`.
	fn priority(&mut self, key: u64, tune: Tune, waiter: &kio::Waiter) -> i64 {
		match self {
			Self::Group => priority::in_group(key, 0, tune.order),
			Self::Queue(handle) => {
				handle.steer(tune.priority, tune.order);
				PriorityHandle::send_order_of(handle.watch(waiter)).into()
			}
		}
	}
}

impl Egress {
	pub fn new(shared: Arc<Shared>, id: u64, call: Call, working: Working) -> Self {
		let path = call.offer.path.strip_prefix(&shared.exit.root);
		let stage = match &path {
			Some(path) if shared.may(Right::Listen, path) => Stage::Opening(Open::default()),
			_ => {
				call.side.handoff.end(End::Refused(RefuseCode::UNROUTABLE));
				Stage::Closed
			}
		};
		Self {
			shared,
			id,
			call,
			path,
			stage,
			_working: working,
		}
	}

	pub fn path(&self) -> Option<&Path> {
		self.path.as_ref()
	}

	/// End it both ways, saying why. Its groups follow.
	pub fn cut(mut self, err: StreamError) {
		self.stop(&err);
	}

	fn stop(&mut self, err: &StreamError) {
		self.call.side.handoff.end(End::Cut(err.clone()));
		if let Stage::Open(mut open) = std::mem::replace(&mut self.stage, Stage::Closed) {
			open.sending.abort(&err.clone().into());
			open.reader.abort(err.clone());
		}
	}

	/// The PUBLISH, on the stream it opened.
	fn publish(&mut self, send: SendStream, recv: RecvStream) -> Result<(), Error> {
		let mut writer = Writer::new(send, Version::Kixel);
		let mut reader = Reader::new(recv, Version::Kixel);
		reader.set_priority(priority::RECV_CONTROL);
		let Call { offer, info, .. } = &self.call;
		writer.buffer_varint(push::PUBLISH)?;
		writer.buffer(&push::Publish {
			path: self.path.clone().unwrap_or_default(),
			track: offer.track.clone(),
			identity: offer.identity.clone(),
			epoch: offer.epoch,
			listener: offer.listener.clone(),
			node: offer.node,
			priority: info.priority,
			max_age: info.max_age,
			timescale: info.timescale,
			id: self.id,
			metadata: Ok(self.shared.exit.role.say(&offer.metadata)),
		})?;
		self.stage = Stage::Open(Box::new(Opened {
			reader,
			sending: Phase::Asked(writer),
		}));
		Ok(())
	}

	/// Ready once it is over, failing when the peer broke the protocol.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), &'static str>> {
		loop {
			let handoff = &self.call.side.handoff;
			if !matches!(self.stage, Stage::Closed)
				&& let Poll::Ready(end) = handoff.poll_end(waiter)
			{
				// Whoever publishes hung up: nobody else ends it but this leg.
				let err = match end {
					End::Cut(err) => err,
					End::Refused(_) | End::Finished(_) => StreamError::Cancel,
				};
				self.stop(&err);
				continue;
			}
			match &mut self.stage {
				Stage::Opening(open) => {
					let opened = ready!((self.shared.session).poll_open_bi(open, waiter, SendOptions::default()));
					let Ok((send, recv)) = opened else {
						// The link is closing, and says why for itself.
						self.stop(&crate::SessionError::Cancel.into());
						continue;
					};
					if self.publish(send, recv).is_err() {
						// Too long a name, which no hop could pass on either.
						handoff_refuse(&self.call, RefuseCode::NOT_SUPPORTED);
						self.stage = Stage::Closed;
					}
				}
				Stage::Open(open) => {
					let Opened { reader, sending } = &mut **open;
					let step = match sending {
						Phase::Asked(writer) => ready!(poll_asked(writer, reader, waiter)),
						Phase::Sending(writer, outflow) => ready!(outflow.poll(&self.shared, writer, reader, waiter)),
						Phase::Finished(_) => ready!(poll_finished(reader, waiter)),
						Phase::Over => unreachable!("replaced before the next poll"),
					};
					match step {
						Step::Take(tune) => {
							let Phase::Asked(writer) = std::mem::replace(sending, Phase::Over) else {
								unreachable!("only an answer takes the track");
							};
							let outflow = Outflow::new(&self.shared, self.id, &self.call, tune);
							*sending = Phase::Sending(writer, Box::new(outflow));
							// Reading already, so nothing sent from now on is missed.
							self.call.side.handoff.tune(tune);
						}
						Step::Refuse(code) => {
							handoff_refuse(&self.call, code);
							// The peer reads no more of it.
							std::mem::replace(sending, Phase::Over).abort(&StreamError::Cancel.into());
							self.stage = Stage::Closed;
						}
						Step::Drained => {
							let Phase::Sending(writer, _) = std::mem::replace(sending, Phase::Over) else {
								unreachable!("only a track being sent drains");
							};
							match writer.closing() {
								Ok(closing) => *sending = Phase::Finished(closing),
								Err(err) => self.stop(&(&err).into()),
							}
						}
						Step::Finish => {
							self.call.side.handoff.finish();
							self.stage = Stage::Closed;
						}
						Step::Cut(err) => self.stop(&err),
						Step::Violation(reason) => {
							self.stop(&StreamError::Cancel);
							return Poll::Ready(Err(reason));
						}
					}
				}
				Stage::Closed => return Poll::Ready(Ok(())),
			}
		}
	}
}

fn handoff_refuse(call: &Call, code: RefuseCode) {
	call.side.handoff.end(End::Refused(code));
}

/// What moves a PUBLISH on.
enum Step {
	/// The listener takes the track.
	Take(Tune),
	Refuse(RefuseCode),
	/// Every group is delivered or given up.
	Drained,
	/// The peer has all of it.
	Finish,
	Cut(StreamError),
	Violation(&'static str),
}

/// Wait for the answer to a PUBLISH.
fn poll_asked(
	writer: &mut Writer<SendStream, Version>,
	reader: &mut Reader<RecvStream, Version>,
	waiter: &kio::Waiter,
) -> Poll<Step> {
	// The answer may explain a write that failed.
	let _ = writer.poll_flush(waiter);
	Poll::Ready(match ready!(reader.poll_recv::<push::Answer>(waiter)) {
		Recv::Message(push::Answer::Ok(tune)) => Step::Take(tune),
		Recv::Message(push::Answer::Refuse(code)) => Step::Refuse(code),
		Recv::Reset(err, _) => Step::Cut((&err).into()),
		Recv::Ended => Step::Violation("a PUBLISH that ended unanswered"),
		Recv::Truncated(_) | Recv::Malformed(_) => Step::Violation("a malformed answer to a PUBLISH"),
	})
}

/// Wait for the peer to say it has all of a track this end finished. Whether it acknowledged the
/// FIN or stopped the stream, its answer still says how it went.
fn poll_finished(reader: &mut Reader<RecvStream, Version>, waiter: &kio::Waiter) -> Poll<Step> {
	loop {
		return match reader.poll_recv::<Tune>(waiter) {
			// It crossed the FIN, and changes nothing any more.
			Poll::Ready(Recv::Message(_)) => continue,
			Poll::Ready(Recv::Ended) => Poll::Ready(Step::Finish),
			Poll::Ready(Recv::Reset(err, _)) => Poll::Ready(Step::Cut((&err).into())),
			Poll::Ready(Recv::Truncated(_) | Recv::Malformed(_)) => {
				Poll::Ready(Step::Violation("a malformed PUBLISH_UPDATE"))
			}
			Poll::Pending => Poll::Pending,
		};
	}
}

impl Outflow {
	fn new(shared: &Arc<Shared>, id: u64, call: &Call, tune: Tune) -> Self {
		Self {
			feed: Feed::new(&call.track, tune.sending()),
			tune,
			group: (shared.session).send_group(priority::group(tune.priority, call.info.priority)),
			opening: None,
			shared: Arc::new(Common {
				id,
				handoff: call.side.handoff.clone(),
				priority: call.info.priority,
				inflight: kio::Shared::new(0),
				lost: kio::Shared::default(),
			}),
			drained: false,
			opened: 0,
			ended: false,
		}
	}

	fn tune(&mut self, tune: Tune) {
		self.tune = tune;
		self.feed.tune(tune.sending());
		if let Some(group) = &mut self.group {
			group.set_priority(priority::group(tune.priority, self.shared.priority));
		}
		self.shared.handoff.tune(tune);
	}

	fn poll(
		&mut self,
		link: &Arc<Shared>,
		writer: &mut Writer<SendStream, Version>,
		reader: &mut Reader<RecvStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Step> {
		loop {
			match reader.poll_recv::<Tune>(waiter) {
				Poll::Ready(Recv::Message(tune)) => {
					self.tune(tune);
					continue;
				}
				// Only a listener that has all of a finished track ends it cleanly.
				Poll::Ready(Recv::Ended) => return Poll::Ready(Step::Cut(StreamError::Cancel)),
				Poll::Ready(Recv::Reset(err, _)) => return Poll::Ready(Step::Cut((&err).into())),
				Poll::Ready(Recv::Truncated(_) | Recv::Malformed(_)) => {
					return Poll::Ready(Step::Violation("a malformed PUBLISH_UPDATE"));
				}
				Poll::Pending => {}
			}
			match self.poll_report(writer, waiter) {
				Poll::Ready(Ok(())) => {}
				Poll::Ready(Err(err)) => return Poll::Ready(Step::Cut((&err).into())),
				Poll::Pending if self.shared.lost.read().len() >= UNREPORTED => return Poll::Pending,
				Poll::Pending => {}
			}
			if self.poll_opening(link, waiter).is_ready() {
				continue;
			}
			match self.poll_next(link, waiter) {
				Poll::Ready(Ok(())) => continue,
				Poll::Ready(Err(err)) => return Poll::Ready(Step::Cut((&err).into())),
				Poll::Pending => {}
			}
			if !self.drained || self.opening.is_some() {
				return Poll::Pending;
			}
			let inflight = self.shared.inflight.poll(waiter, |count| match **count {
				0 => Poll::Ready(()),
				_ => Poll::Pending,
			});
			drop(ready!(inflight));
			// The last of them may only now be lost.
			let reported = ready!(self.poll_report(writer, waiter));
			let ended = reported.and_then(|()| match std::mem::replace(&mut self.ended, true) {
				true => Ok(()),
				false => writer.buffer(&push::Report::End(self.opened)),
			});
			let flushed = match ended {
				Ok(()) => ready!(writer.poll_flush(waiter)),
				Err(err) => Err(err),
			};
			return Poll::Ready(match flushed {
				Ok(()) => Step::Drained,
				Err(err) => Step::Cut((&err).into()),
			});
		}
	}

	/// Name the groups lost since. Ready once the stream took all of it.
	fn poll_report(&self, writer: &mut Writer<SendStream, Version>, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			ready!(writer.poll_flush(waiter))?;
			let lost = self.shared.lost.poll(waiter, |lost| match lost.is_empty() {
				true => Poll::Pending,
				false => Poll::Ready(()),
			});
			let Poll::Ready(mut lost) = lost else {
				return Poll::Ready(Ok(()));
			};
			for start in std::mem::take(&mut *lost) {
				writer.buffer(&push::Report::Drop(start))?;
			}
		}
	}

	/// Take the next group, or one that outranks the group waiting for a stream.
	fn poll_next(&mut self, link: &Shared, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.drained {
			return Poll::Pending;
		}
		let above = self.opening.as_ref().map(|waiting| waiting.group.start);
		let next = self
			.feed
			.poll(waiter, |track, waiter| track.poll_recv_group_above(above, waiter));
		let Some(group) = ready!(next)? else {
			self.drained = true;
			return Poll::Ready(Ok(()));
		};
		let key = group.start;
		let rank = match &self.group {
			Some(_) => Ranking::Group,
			None => {
				let place = Priority::new(self.tune.priority, self.shared.id, key)
					.with_publisher(self.shared.priority)
					.with_order(self.tune.order);
				Ranking::Queue(link.priority.insert(place))
			}
		};
		self.opening = Some(Waiting {
			group,
			open: Open::default(),
			rank,
		});
		self.feed.hold(Some(key), above);
		Poll::Ready(Ok(()))
	}

	/// Open the stream of the group waiting for one. Ready once it no longer waits.
	fn poll_opening(&mut self, link: &Arc<Shared>, waiter: &kio::Waiter) -> Poll<()> {
		let Some(waiting) = &mut self.opening else {
			return Poll::Pending;
		};
		let key = waiting.group.start;
		// Stale before it found a stream.
		let stale =
			waiting.group.poll_expired(waiter) || matches!(waiting.group.poll_finished(waiter), Poll::Ready(Err(_)));
		let opened = match stale {
			true => None,
			false => {
				let options = SendOptions {
					group: self.group.as_ref(),
					priority: waiting.rank.priority(key, self.tune, waiter),
				};
				let preempt = StreamError::TooFarBehind.to_code();
				ready!((link.session).poll_open_group(&mut waiting.open, waiter, options, preempt)).ok()
			}
		};
		let Some(Waiting { group, rank, .. }) = self.opening.take() else {
			return Poll::Pending;
		};
		self.feed.hold(None, None);
		// A link that opens no more is closing, and says so for itself.
		if let Some(stream) = opened
			&& let Ok(writer) = GroupWriter::new(
				stream,
				self.shared.id,
				group,
				self.feed.timescale(),
				link.session.reliable_reset(),
			) {
			self.opened += 1;
			let sending = Sending::new(self.shared.clone(), writer, key, rank, self.tune);
			let _ = link.opened.try_push(sending);
		}
		Poll::Ready(())
	}
}

/// A Publish Group Stream to the peer.
pub(super) struct Sending {
	track: Arc<Common>,
	/// Until it is over.
	writer: Option<GroupWriter>,
	key: u64,
	rank: Ranking,
	tune: Tune,
}

impl Sending {
	fn new(track: Arc<Common>, writer: GroupWriter, key: u64, rank: Ranking, tune: Tune) -> Self {
		*track.inflight.lock() += 1;
		Self {
			track,
			writer: Some(writer),
			key,
			rank,
			tune,
		}
	}

	fn stop(&mut self, err: &Error) {
		if let Some(mut writer) = self.writer.take() {
			if !writer.accounts() {
				self.track.lost.lock().push(self.key);
			}
			writer.abort(err);
		}
	}
}

impl Drop for Sending {
	fn drop(&mut self) {
		// Dropped mid-group.
		self.stop(&StreamError::Cancel.into());
		*self.track.inflight.lock() -= 1;
	}
}

impl kio::Task for Sending {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		while let Poll::Ready(tune) = self.track.handoff.poll_tune(Some(self.tune), waiter) {
			match tune {
				Ok(tune) => self.tune = tune,
				Err(end) => {
					let err = match end {
						End::Cut(err) => err,
						End::Refused(_) | End::Finished(_) => StreamError::Cancel,
					};
					self.stop(&err.into());
					return Poll::Ready(());
				}
			}
		}
		let priority = self.rank.priority(self.key, self.tune, waiter);
		let Some(writer) = &mut self.writer else {
			return Poll::Ready(());
		};
		writer.set_priority(priority);
		match ready!(writer.poll(waiter)) {
			// The peer has all of it, which leaves nothing to reset.
			Ok(()) => self.writer = None,
			Err(err) => self.stop(&err),
		}
		Poll::Ready(())
	}
}

impl Ranked for Sending {
	fn rank(&self) -> Rank {
		let track = priority::group(self.tune.priority, self.track.priority);
		(track, priority::in_group(self.key, 0, self.tune.order))
	}

	fn shed(mut self) {
		self.stop(&StreamError::TooFarBehind.into());
	}
}
