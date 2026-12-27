//! A track the peer pushes: its PUBLISH, and the groups it sends.

use std::{
	sync::Arc,
	task::{Poll, ready},
};

use super::{
	Offer, RefuseCode, Tune,
	account::{Arrival, Counted},
	driver::{Right, Shared},
	handoff::{End, Handoff, Side},
	streams::{Rank, Ranked},
};
use crate::{
	Error, Path, StreamError,
	coding::{self, Reader, Recv, Writer},
	group,
	lite::{self, FrameIngest, Version, push},
	priority, track,
	transport::boxed::{RecvStream, SendStream},
};

/// A track the peer pushes, once it is taken.
#[derive(Clone)]
pub(super) struct Inflow {
	pub track: track::Producer,
	pub handoff: Handoff,
	/// The groups the peer's streams and its reports account for.
	counted: kio::Shared<Counted>,
}

const OPEN: &str = "only the FIN takes the writer";

/// The peer's PUBLISH.
pub(super) struct Ingress {
	shared: Arc<Shared>,
	/// Taken by the FIN.
	writer: Option<Writer<SendStream, Version>>,
	reader: Reader<RecvStream, Version>,
	/// Where the peer pushes, once it said.
	path: Option<Path>,
	/// Its Publish ID, while the peer may name it.
	id: Option<u64>,
	stage: Stage,
	_working: kixel_net::link::Working,
}

enum Stage {
	/// Reading what the stream is.
	Typing,
	/// Its PUBLISH is on the way.
	Reading,
	/// Where it goes is not known yet.
	Routing(Box<(Offer, track::Info)>),
	/// It went on.
	Placed(Box<Placed>),
	/// The last word is on its way, and the FIN follows it.
	Closing,
	/// The peer may not have all of it yet.
	Finished(coding::Closing<SendStream, Version>),
	Closed,
}

struct Placed {
	side: Side,
	track: track::Producer,
	/// What the peer was last told.
	told: Option<Tune>,
	publisher: Publisher,
	counted: kio::Shared<Counted>,
}

/// Whether more groups may come.
enum Publisher {
	Sending,
	/// It opened so many streams, and its FIN follows.
	Ending(u64),
	/// It finished, and its last groups may not be read yet.
	Finishing(u64),
	Finished,
}

impl Ingress {
	/// The peer opened a stream, which is refused at once when the link is `full`.
	pub fn new(
		shared: Arc<Shared>,
		writer: Writer<SendStream, Version>,
		mut reader: Reader<RecvStream, Version>,
		full: bool,
	) -> Self {
		reader.set_priority(priority::RECV_CONTROL);
		let mut leg = Self {
			_working: shared.exit.work.start(),
			shared,
			writer: Some(writer),
			reader,
			path: None,
			id: None,
			stage: Stage::Typing,
		};
		if full {
			leg.refuse(RefuseCode::NO_CAPACITY);
		}
		leg
	}

	pub fn path(&self) -> Option<&Path> {
		self.path.as_ref()
	}

	/// End it both ways, saying why.
	pub fn cut(mut self, err: StreamError) {
		self.stop(&err);
	}

	fn stop(&mut self, err: &StreamError) {
		let why: Error = err.clone().into();
		match std::mem::replace(&mut self.stage, Stage::Closed) {
			Stage::Placed(placed) => {
				let Placed { side, track, .. } = *placed;
				side.handoff.end(End::Cut(err.clone()));
				// Fails only on a track that ended.
				let _ = track.abort(why.clone());
			}
			Stage::Finished(closing) => closing.abort(&why),
			_ => {}
		}
		if let Some(writer) = self.writer.take() {
			writer.abort(&why);
		}
		self.reader.abort(err.clone());
	}

	fn refuse(&mut self, code: RefuseCode) {
		self.reader.abort(StreamError::Cancel);
		// A refusal always fits a message.
		let writer = self.writer.as_mut().expect(OPEN);
		self.stage = match writer.buffer(&push::Answer::Refuse(code)) {
			Ok(()) => Stage::Closing,
			Err(_) => Stage::Closed,
		};
	}

	/// The peer's PUBLISH, checked and made the next hop's.
	fn admit(&mut self, publish: push::Publish) -> Result<Result<Offer, RefuseCode>, String> {
		match self.shared.inflows().entry(publish.id) {
			std::collections::hash_map::Entry::Occupied(_) => {
				return Err("a Publish ID used twice".to_owned());
			}
			std::collections::hash_map::Entry::Vacant(entry) => _ = entry.insert(None),
		}
		self.id = Some(publish.id);
		let allowed = self.shared.may(Right::Push, &publish.path);
		self.path = Some(publish.path.clone());
		if !allowed {
			return Ok(Err(RefuseCode::UNAUTHORIZED));
		}
		let Ok(said) = publish.metadata else {
			return Ok(Err(RefuseCode::INVALID_METADATA));
		};
		let Some(metadata) = self.shared.exit.role.vouch(&publish.path, said) else {
			return Ok(Err(RefuseCode::UNAUTHORIZED));
		};
		let Ok(path) = self.shared.exit.root.join(&publish.path) else {
			return Ok(Err(RefuseCode::UNROUTABLE));
		};
		Ok(Ok(Offer {
			path,
			track: publish.track,
			identity: self.shared.salt.scope(publish.identity),
			epoch: publish.epoch,
			listener: publish.listener,
			node: publish.node,
			metadata,
		}))
	}

	/// Ready once it is over, failing when the peer broke the protocol.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), String>> {
		loop {
			match &mut self.stage {
				Stage::Typing => match ready!(self.reader.poll_varint(waiter)) {
					Ok(push::PUBLISH) => self.stage = Stage::Reading,
					Ok(_) => self.stop(&StreamError::NotSupported),
					Err(_) => self.stop(&StreamError::Cancel),
				},
				Stage::Reading => match ready!(self.reader.poll_recv::<push::Publish>(waiter)) {
					Recv::Message(publish) => {
						let info = publish.info();
						match self.admit(publish)? {
							Ok(offer) => self.stage = Stage::Routing(Box::new((offer, info))),
							Err(code) => self.refuse(code),
						}
					}
					Recv::Reset(..) => self.stop(&StreamError::Cancel),
					Recv::Ended => return Poll::Ready(Err("a stream without a PUBLISH".to_owned())),
					Recv::Truncated(err) => return Poll::Ready(Err(err.to_string())),
					Recv::Malformed(err) => return Poll::Ready(Err(err.to_string())),
				},
				Stage::Routing(pushed) => {
					let (offer, info) = &mut **pushed;
					let tag = self.shared.edge.tag();
					match self.shared.switch.poll_route(Some(tag), offer, waiter) {
						Poll::Pending => {
							// A publisher that hangs up meanwhile is not worth an answer.
							let gone = matches!(self.reader.poll_has_more(waiter), Poll::Ready(Err(_)));
							if !gone && self.writer.as_mut().expect(OPEN).poll_closed(waiter).is_pending() {
								return Poll::Pending;
							}
							self.stop(&StreamError::Cancel);
						}
						Poll::Ready(None) => self.refuse(RefuseCode::UNROUTABLE),
						Poll::Ready(Some(way)) => {
							let broadcast = self.shared.broadcast(offer.path.clone(), offer.identity.clone());
							let track =
								track::Producer::new(Arc::new(broadcast), offer.track.as_str(), Some(info.clone()));
							track.received();
							let handoff = way.hand(offer.clone(), &track);
							self.stage = Stage::Placed(Box::new(Placed {
								side: Side::new(handoff, End::Cut(StreamError::Cancel)),
								track,
								told: None,
								publisher: Publisher::Sending,
								counted: kio::Shared::new(Counted::new(self.shared.groups)),
							}));
						}
					}
				}
				Stage::Placed(placed) => {
					if let Poll::Ready(over) = placed.publisher.poll(&mut self.reader, &placed.counted, waiter) {
						if let Err(err) = over? {
							self.stop(&(&err).into());
							continue;
						}
						// Moot on a track that was aborted.
						let _ = placed.track.finish_shared();
					}
					let writer = self.writer.as_mut().expect(OPEN);
					if ready!(writer.poll_flush(waiter)).is_err() {
						self.stop(&StreamError::Cancel);
						continue;
					}
					match placed.side.handoff.poll_tune(placed.told, waiter) {
						Poll::Pending => {
							// A publisher that stops listening for answers hangs up.
							ready!(writer.poll_closed(waiter)).ok();
							self.stop(&StreamError::Cancel);
						}
						Poll::Ready(Ok(tune)) => {
							let told = match placed.told.replace(tune) {
								None => {
									if let Some(id) = self.id {
										let inflow = Inflow {
											track: placed.track.clone(),
											handoff: placed.side.handoff.clone(),
											counted: placed.counted.clone(),
										};
										self.shared.inflows().insert(id, Some(inflow));
									}
									writer.buffer(&push::Answer::Ok(tune))
								}
								Some(_) => writer.buffer(&tune),
							};
							if told.is_err() {
								// Only a max delay past 2^62 ms does not fit, which this end chose.
								self.stop(&StreamError::Internal);
							}
						}
						Poll::Ready(Err(End::Refused(code))) if placed.told.is_none() => self.refuse(code),
						Poll::Ready(Err(End::Finished(_))) => self.stage = Stage::Closing,
						Poll::Ready(Err(End::Refused(_))) => self.stop(&StreamError::Cancel),
						Poll::Ready(Err(End::Cut(err))) => self.stop(&err),
					}
				}
				Stage::Closing => {
					let flushed = ready!(self.writer.as_mut().expect(OPEN).poll_flush(waiter));
					let writer = self.writer.take().expect(OPEN);
					// Fails only on a stream the peer stopped, which it need not read then.
					match flushed.and_then(|()| writer.closing()) {
						Ok(closing) => self.stage = Stage::Finished(closing),
						Err(_) => self.stop(&StreamError::Cancel),
					}
				}
				Stage::Finished(closing) => {
					let _ = ready!(closing.poll(waiter));
					self.stage = Stage::Closed;
				}
				Stage::Closed => return Poll::Ready(Ok(())),
			}
		}
	}
}

impl Drop for Ingress {
	fn drop(&mut self) {
		if let Some(id) = self.id {
			self.shared.inflows().remove(&id);
		}
	}
}

impl Publisher {
	/// Ready once no more groups come, or with why the peer cut the track, failing when it broke the
	/// protocol.
	fn poll(
		&mut self,
		reader: &mut Reader<RecvStream, Version>,
		counted: &kio::Shared<Counted>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Result<(), Error>, String>> {
		loop {
			match self {
				Self::Sending => match ready!(reader.poll_recv::<push::Report>(waiter)) {
					Recv::Message(push::Report::Drop(start)) => counted.lock().dropped(start),
					Recv::Message(push::Report::End(count)) => *self = Self::Ending(count),
					Recv::Reset(err, _) => return Poll::Ready(Ok(Err(err))),
					Recv::Ended => return Poll::Ready(Err("a PUBLISH that ended without a PUBLISH_END".to_owned())),
					Recv::Truncated(err) => return Poll::Ready(Err(err.to_string())),
					Recv::Malformed(err) => return Poll::Ready(Err(err.to_string())),
				},
				Self::Ending(count) => match ready!(reader.poll_has_more(waiter)) {
					Ok(true) => return Poll::Ready(Err("bytes after a PUBLISH_END".to_owned())),
					Ok(false) => *self = Self::Finishing(*count),
					Err(err) => return Poll::Ready(Ok(Err(err))),
				},
				Self::Finishing(count) => {
					let all = counted.poll(waiter, |counted| match counted.total() >= *count {
						true => Poll::Ready(()),
						false => Poll::Pending,
					});
					drop(ready!(all));
					*self = Self::Finished;
					return Poll::Ready(Ok(Ok(())));
				}
				Self::Finished => return Poll::Pending,
			}
		}
	}
}

/// A stream the peer opened, until it says which group it carries.
pub(super) struct Arriving {
	shared: Arc<Shared>,
	/// Until it did.
	reader: Option<Reader<RecvStream, Version>>,
	/// Whether it is a Publish Group Stream, whose header is on the way.
	typed: bool,
}

impl Arriving {
	pub fn new(shared: Arc<Shared>, reader: Reader<RecvStream, Version>) -> Self {
		Self {
			shared,
			reader: Some(reader),
			typed: false,
		}
	}

	/// The group a stream carries, of a track that is taken. The stream accounts for it whether or
	/// not it is wanted.
	fn open(&self, header: &lite::Group) -> Result<(Inflow, Arrival, group::Producer), Error> {
		let inflow = match self.shared.inflows().get(&header.subscribe) {
			Some(Some(inflow)) => inflow.clone(),
			// It ended, or it never was: either way nobody waits for the group.
			Some(None) | None => return Err(StreamError::Cancel.into()),
		};
		let arrival = Arrival::new(inflow.counted.clone(), header.key);
		let info = group::Info { start: header.key };
		match inflow.track.create_group_at(info, header.frame_start, 0..0)? {
			track::Received::Group(group) => Ok((inflow, arrival, group)),
			// Another stream carries it already.
			_ => Err(Error::Duplicate),
		}
	}
}

impl kio::Task for Arriving {
	/// `None` for a stream that carries no group anyone waits for.
	type Output = Option<Receiving>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let Some(reader) = &mut self.reader else {
			return Poll::Ready(None);
		};
		if !self.typed {
			match ready!(reader.poll_varint(waiter)) {
				Ok(push::GROUP) => self.typed = true,
				Ok(_) => {
					reader.abort(StreamError::NotSupported);
					return Poll::Ready(None);
				}
				Err(err) => {
					reader.abort(&err);
					return Poll::Ready(None);
				}
			}
		}
		let header = ready!(reader.poll_decode::<lite::Group>(waiter));
		let Some(mut reader) = self.reader.take() else {
			return Poll::Ready(None);
		};
		Poll::Ready(match header.and_then(|header| Ok((self.open(&header)?, header))) {
			Ok(((inflow, arrival, group), header)) => Some(Receiving::new(reader, inflow, arrival, group, &header)),
			Err(err) => {
				reader.abort(&err);
				None
			}
		})
	}
}

/// A Publish Group Stream the peer opened, whose group is known.
pub(super) struct Receiving {
	reader: Reader<RecvStream, Version>,
	inflow: Inflow,
	_arrival: Arrival,
	key: u64,
	/// Until it is over.
	group: Option<crate::recv::Group>,
	ingest: FrameIngest,
	tune: Tune,
}

impl Receiving {
	fn new(
		reader: Reader<RecvStream, Version>,
		inflow: Inflow,
		arrival: Arrival,
		group: group::Producer,
		header: &lite::Group,
	) -> Self {
		let clock = lite::Clock::new(Version::Kixel, header.key, header.frame_start);
		let framing = lite::Framing::new(inflow.track.info(), Version::Kixel);
		let mut this = Self {
			reader,
			ingest: FrameIngest::new(framing, false, header.frame_start, clock),
			key: header.key,
			group: Some(crate::recv::Group::new(group)),
			tune: inflow.handoff.tuned().unwrap_or_default(),
			inflow,
			_arrival: arrival,
		};
		this.steer();
		this
	}

	fn fail(&mut self, err: &Error) {
		if let Some(group) = self.group.take() {
			// Fails only on a group that ended.
			let _ = group.abort(err.clone());
		}
		self.reader.abort(err);
	}

	/// Rank the stream for eviction as the listener ranks its group.
	fn steer(&mut self) {
		(self.reader).set_priority(priority::recv_group(self.tune.priority, self.key, self.tune.order));
	}

	/// Ready with where the group ends, or with why it is given up.
	fn poll_fill(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<u64>, Error>> {
		while let Poll::Ready(tune) = self.inflow.handoff.poll_tune(Some(self.tune), waiter) {
			match tune {
				Ok(tune) => {
					self.tune = tune;
					self.steer();
				}
				Err(End::Cut(err)) => return Poll::Ready(Err(err.into())),
				Err(End::Refused(_)) => return Poll::Ready(Err(StreamError::Cancel.into())),
				// Its bytes are all here, and whoever was handed the group still reads them.
				Err(End::Finished(_)) => break,
			}
		}
		let Some(group) = &mut self.group else {
			return Poll::Ready(Err(StreamError::Cancel.into()));
		};
		if let Poll::Ready(err) = group.handle().poll_receive_error(waiter) {
			return Poll::Ready(Err(err));
		}
		self.ingest.poll(&mut self.reader, group, waiter)
	}
}

impl kio::Task for Receiving {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match ready!(self.poll_fill(waiter)) {
			Ok(end) => {
				// A group that says where it ends accounts for every start before that.
				if let Some(group) = self.group.take()
					&& group.end(end).is_ok()
					&& let Some(end) = end
				{
					self.inflow.track.skip_groups(self.key.saturating_add(1)..end);
				}
			}
			Err(err) => self.fail(&err),
		}
		Poll::Ready(())
	}
}

impl Ranked for Receiving {
	fn rank(&self) -> Rank {
		let track = priority::group(self.tune.priority, self.inflow.track.info().priority);
		(track, priority::in_group(self.key, 0, self.tune.order))
	}

	fn shed(mut self) {
		self.fail(&StreamError::TooFarBehind.into());
	}
}

#[cfg(test)]
mod test;
