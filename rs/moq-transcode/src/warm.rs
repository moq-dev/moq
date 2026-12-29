//! Encoders and decoders opened ahead of demand.
//!
//! The driver serializes these opens across the whole GPU, so rungs gaining demand together
//! queue behind each other, and behind every other source's. A ladder's [`Warmer`] opens them
//! one at a time while nobody waits, and leaves each rung's encoder in its [`Slot`].
//!
//! A source can retire the whole ladder on every catalog edit, faster than one open finishes.
//! The warmer takes the ladder published by the time it is free, so however many a source goes
//! through, it has one open running and at most one ladder to open.

use std::collections::VecDeque;
use std::sync::Arc;

use moq_video::Color;
use moq_video::encode::{self, Sink};
use tokio::sync::watch;

/// The encoder a published rung keeps open between demand sessions, shared by the ladder, its
/// warmer, and the rung's live session.
#[derive(Clone, Debug)]
pub(crate) struct Slot(Arc<watch::Sender<State>>);

enum State {
	/// None yet, and one should be opened ahead of demand.
	Queued,
	/// The warmer is opening one.
	Opening,
	/// One is open and idle, encoding this color.
	Ready(Sink, Color),
	/// None to wait for: a session has it, or opens its own to leave here as it ends.
	Vacant,
	/// The rung retired, so none is kept.
	Retired,
}

impl std::fmt::Debug for State {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Queued => "Queued",
			Self::Opening => "Opening",
			Self::Ready(..) => "Ready",
			Self::Vacant => "Vacant",
			Self::Retired => "Retired",
		})
	}
}

impl Slot {
	pub(crate) fn new() -> Self {
		Self(Arc::new(watch::Sender::new(State::Queued)))
	}

	/// Take the rung's encoder for a session, waiting for one being opened rather than opening a
	/// second beside it. `None` leaves the session to open its own.
	pub(crate) async fn claim(&self) -> Option<(Sink, Color)> {
		let mut state = self.0.subscribe();
		loop {
			let mut claimed = None;
			let mut opening = false;
			self.0.send_if_modified(|state| match state {
				State::Queued | State::Ready(..) => {
					if let State::Ready(sink, color) = std::mem::replace(state, State::Vacant) {
						claimed = Some((sink, color));
					}
					true
				}
				State::Opening => {
					opening = true;
					false
				}
				State::Vacant | State::Retired => false,
			});
			if !opening {
				return claimed;
			}
			// `self` holds the sender, so waiting never fails.
			let _ = state.wait_for(|state| !matches!(state, State::Opening)).await;
		}
	}

	/// Leave a session's encoder for the next one, returning it when the slot takes none.
	#[must_use]
	pub(crate) fn park(&self, sink: Sink, color: Color) -> Option<Sink> {
		self.fill(sink, color, |state| matches!(state, State::Vacant))
	}

	/// Whether the caller is to open the encoder, which it reports to [`Self::opened`].
	pub(crate) fn begin(&self) -> bool {
		self.0.send_if_modified(|state| {
			let queued = matches!(state, State::Queued);
			if queued {
				*state = State::Opening;
			}
			queued
		})
	}

	/// End [`Self::begin`] with the encoder opened, returning it if the rung retired meanwhile.
	#[must_use]
	pub(crate) fn opened(&self, sink: Sink, color: Color) -> Option<Sink> {
		self.fill(sink, color, |state| matches!(state, State::Opening))
	}

	/// End [`Self::begin`] without an encoder, for a session to open its own.
	fn failed(&self) {
		self.0.send_if_modified(|state| {
			let opening = matches!(state, State::Opening);
			if opening {
				*state = State::Vacant;
			}
			opening
		});
	}

	/// Leave `sink` here if the state `takes` one, returning it otherwise.
	fn fill(&self, sink: Sink, color: Color, takes: impl FnOnce(&State) -> bool) -> Option<Sink> {
		let mut sink = Some(sink);
		self.0.send_if_modified(|state| {
			let takes = takes(state);
			if takes && let Some(sink) = sink.take() {
				*state = State::Ready(sink, color);
			}
			takes
		});
		sink
	}

	/// Close the idle encoder, to be opened again ahead of demand, and return once its session is
	/// free. Returns whether there was one.
	pub(crate) async fn release(&self) -> bool {
		let mut idle = None;
		self.0.send_if_modified(|state| {
			let ready = matches!(state, State::Ready(..));
			if ready {
				idle = Some(std::mem::replace(state, State::Queued));
			}
			ready
		});
		let Some(idle) = idle else { return false };
		blocking(move || drop(idle)).await;
		true
	}

	/// Keep none from here on, handing back the idle one for the caller to close.
	fn retire(&self) -> Option<Sink> {
		match self.0.send_replace(State::Retired) {
			State::Ready(sink, _) => Some(sink),
			_ => None,
		}
	}

	#[cfg(test)]
	pub(crate) fn is_ready(&self) -> bool {
		matches!(*self.0.borrow(), State::Ready(..))
	}

	#[cfg(test)]
	pub(crate) fn is_retired(&self) -> bool {
		matches!(*self.0.borrow(), State::Retired)
	}

	/// Whether a session is waiting for the encoder being opened.
	#[cfg(test)]
	pub(crate) fn is_awaited(&self) -> bool {
		self.0.receiver_count() != 0
	}

	/// Wait until the warmer is done with this slot.
	#[cfg(test)]
	pub(crate) async fn settled(&self) {
		let mut state = self.0.subscribe();
		let _ = state
			.wait_for(|state| !matches!(state, State::Queued | State::Opening))
			.await;
	}
}

/// A ladder's opens and closes, run one at a time off the runtime's workers.
///
/// Dropping it closes what it was handed and opens nothing more.
pub(crate) struct Warmer(Arc<watch::Sender<Work>>);

/// What a [`Warmer`] still has to do: the latest ladder's share of it, not a queue of ladders.
#[derive(Default)]
struct Work {
	/// Retired encoders to close, which free their sessions before another opens.
	closing: Vec<Sink>,
	/// The source to open an idle decoder for.
	decoder: Option<Decoder>,
	/// The published rungs that may lack an encoder.
	encoders: VecDeque<(Slot, Encoder)>,
	/// The ladder is gone.
	ended: bool,
}

/// A decoder to open in `pool`.
pub(crate) struct Decoder {
	pub(crate) pool: moq_video::decode::Pool,
	pub(crate) config: moq_video::decode::Config,
	pub(crate) codec: moq_video::decode::Codec,
}

/// A rung's encoder to open, for frames in `color`.
pub(crate) struct Encoder {
	pub(crate) config: encode::Config,
	pub(crate) color: Color,
}

enum Job {
	Close(Vec<Sink>),
	Decoder(Decoder),
	Encoder(Slot, Encoder),
	End,
}

impl Work {
	fn next(&mut self) -> Option<Job> {
		if !self.closing.is_empty() {
			return Some(Job::Close(std::mem::take(&mut self.closing)));
		}
		if let Some(decoder) = self.decoder.take() {
			return Some(Job::Decoder(decoder));
		}
		while let Some((slot, encoder)) = self.encoders.pop_front() {
			if slot.begin() {
				return Some(Job::Encoder(slot, encoder));
			}
		}
		self.ended.then_some(Job::End)
	}
}

impl Warmer {
	pub(crate) fn new() -> Self {
		let work = Arc::new(watch::Sender::new(Work::default()));
		tokio::spawn(run(work.clone()));
		Self(work)
	}

	/// Open an idle decoder for the ladder's source, in place of any it moved on from.
	pub(crate) fn decoder(&self, decoder: Decoder) {
		self.0.send_modify(|work| work.decoder = Some(decoder));
	}

	/// Open the encoders of the ladder now published, in place of the last one's still to open.
	pub(crate) fn encoders(&self, encoders: impl IntoIterator<Item = (Slot, Encoder)>) {
		let encoders = encoders.into_iter().collect();
		self.0.send_modify(|work| work.encoders = encoders);
	}

	/// Retire a rung's slot, closing the encoder it holds.
	pub(crate) fn retire(&self, slot: &Slot) {
		if let Some(sink) = slot.retire() {
			self.0.send_modify(|work| work.closing.push(sink));
		}
	}
}

impl Drop for Warmer {
	fn drop(&mut self) {
		self.0.send_modify(|work| {
			work.decoder = None;
			work.encoders.clear();
			work.ended = true;
		});
	}
}

async fn run(work: Arc<watch::Sender<Work>>) {
	let mut changed = work.subscribe();
	loop {
		changed.mark_unchanged();
		let mut job = None;
		work.send_if_modified(|work| {
			job = work.next();
			false
		});
		match job {
			// Closing joins the encoder's thread, and creating a decoder blocks on the driver.
			Some(Job::Close(sinks)) => blocking(move || drop(sinks)).await,
			Some(Job::Decoder(Decoder { pool, config, codec })) => {
				blocking(move || {
					if let Err(err) = pool.prewarm(codec, &config) {
						tracing::warn!(%err, "could not open an idle decoder");
					}
				})
				.await
			}
			Some(Job::Encoder(slot, Encoder { config, color })) => match Sink::open(&config).await {
				Ok(sink) => {
					if let Some(sink) = slot.opened(sink, color) {
						blocking(move || drop(sink)).await;
					}
				}
				Err(err) => {
					slot.failed();
					tracing::warn!(%err, "could not open a warm encoder");
				}
			},
			Some(Job::End) => return,
			None => {
				// This task holds the sender, so waiting never fails.
				let _ = changed.changed().await;
			}
		}
	}
}

async fn blocking(work: impl FnOnce() + Send + 'static) {
	if let Err(err) = tokio::task::spawn_blocking(work).await {
		tracing::warn!(%err, "a warm codec's thread panicked");
	}
}

#[cfg(test)]
mod test;
