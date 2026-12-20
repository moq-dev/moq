//! The newest picture the ladder's shared video decode produced, for a local reader.
//!
//! A caller that wants the source's pixels alongside its ladder (a thumbnail, a
//! preview, an analysis pass) would otherwise subscribe to the source and run a
//! second decoder. A [`Consumer`] reads the decode the rungs already share
//! instead, and holding one is demand on its own: the source subscription and
//! decoder stay open while it lives, even when no rung is encoding.
//!
//! It is a latest-value slot, not a queue. Each newly decoded picture replaces the
//! unread one, which is dropped at once, so a slow reader skips stale pictures
//! rather than stalling the decode or pinning decoder surfaces behind it. A reader
//! holds at most the picture it was last handed plus the one waiting in the slot.
//!
//! The slot follows the ladder's source rendition: a move onto another source
//! track or stream takes pictures from the new decode only, so a rung still
//! draining the old one never mixes its pictures in, and the size of
//! the pictures (their [`moq_video::Frame::size`]) may change across it. Pictures
//! come at the source's native size, in whatever memory the decoder leaves them
//! (see [`crate::Config::output`]).

use std::sync::Arc;
use std::task::{Poll, ready};

use crate::feed::{Demand, Feed};

#[derive(Default)]
struct State {
	/// Pictures stored so far, so a handle tells a new one from the one it was handed.
	stored: u64,
	/// Open handles: the one reader count every decision reads. Counted under this lock
	/// rather than through the channel's consumer count, so neither a picture nor the
	/// decode is held after the last handle has gone.
	handles: usize,
	/// The decode the slot takes pictures from, and the newest of them.
	binding: Binding,
	/// The [`Writer::generation`] last handed out.
	generations: u64,
}

/// Which decode feeds the slot.
#[derive(Default)]
enum Binding {
	/// None: the ladder has not resolved a source yet, its source track finished (handles
	/// wait for the next one), or no handle is left to read it.
	#[default]
	Unbound,
	/// The ladder's current feed, held open for the handles. A session that fails keeps
	/// the hold, for the feed to start a fresh one on.
	Bound {
		generation: u64,
		/// Held, never read: dropping it releases the decode.
		_demand: Demand,
		/// The newest picture, so unbinding releases it along with the decode.
		frame: Option<Arc<moq_video::Frame>>,
	},
}

/// The transcoder's half, created by the first [`Transcoder::decoded`](crate::Transcoder::decoded).
#[derive(Clone, Default)]
pub(crate) struct Producer {
	state: kio::Producer<State>,
}

impl Producer {
	/// A fresh handle, starting with the picture already in the slot, if any.
	pub(crate) fn consume(&self) -> Consumer {
		if let Ok(mut state) = self.state.write() {
			state.handles += 1;
		}
		Consumer {
			state: self.state.consume(),
			slot: self.state.downgrade(),
			seen: 0,
		}
	}

	/// A writer for a feed about to be built, which takes pictures once [`Writer::bind`]
	/// makes that feed current.
	pub(crate) fn writer(&self) -> Writer {
		let generation = match self.state.write() {
			Ok(mut state) => {
				state.generations += 1;
				state.generations
			}
			Err(_) => 0,
		};
		Writer {
			slot: self.state.clone(),
			generation,
		}
	}

	/// Whether any handle is open.
	pub(crate) fn wanted(&self) -> bool {
		self.state.read().handles > 0
	}

	/// Resolves once no handle is open, or the slot closed and none will be again.
	#[kio::wrapper]
	pub(crate) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		let _ = ready!(self.state.poll_ref(waiter, |state| match state.handles {
			0 => Poll::Ready(()),
			_ => Poll::Pending,
		}));
		Poll::Ready(())
	}

	/// End every handle, releasing the picture in the slot and the decode it holds.
	pub(crate) fn close(&self) {
		let Ok(mut state) = self.state.write() else { return };
		let held = std::mem::take(&mut state.binding);
		state.close();
		// Released after the lock, since a decoder surface or a session may go with it.
		drop(held);
	}
}

/// One feed's link to the slot. Writes are ignored unless its feed is the current one.
#[derive(Clone)]
pub(crate) struct Writer {
	slot: kio::Producer<State>,
	generation: u64,
}

impl Writer {
	/// Make `feed`, built with this writer, the slot's source, holding it open for the
	/// handles. Releases the previous source's picture and decode. Binds nothing with no
	/// handle open.
	pub(crate) fn bind(&self, feed: &Feed) {
		let Ok(mut state) = self.slot.write() else { return };
		if self.current(&state) {
			return;
		}
		let binding = match state.handles {
			0 => Binding::Unbound,
			_ => Binding::Bound {
				generation: self.generation,
				_demand: feed.demand(),
				frame: None,
			},
		};
		let held = std::mem::replace(&mut state.binding, binding);
		drop(state);
		drop(held);
	}

	/// Store a newly decoded picture, dropping the unread one it supersedes.
	pub(crate) fn write(&self, frame: &Arc<moq_video::Frame>) {
		// A lock-free skip for the common case of no reader; the binding below decides.
		if !self.slot.wanted() {
			return;
		}
		let Ok(mut guard) = self.slot.write() else { return };
		// Judged before borrowing mutably, so a stale feed's write wakes no reader.
		if !self.current(&guard) {
			return;
		}
		let state = &mut *guard;
		let Binding::Bound { frame: slot, .. } = &mut state.binding else {
			return;
		};
		let superseded = slot.replace(frame.clone());
		state.stored += 1;
		drop(guard);
		drop(superseded);
	}

	/// The feed's source track finished, so nothing more will decode from it: release the
	/// hold and the last picture, leaving the handles for the ladder's next source.
	pub(crate) fn finished(&self) {
		let Ok(mut state) = self.slot.write() else { return };
		if !self.current(&state) {
			return;
		}
		let held = std::mem::take(&mut state.binding);
		drop(state);
		drop(held);
	}

	fn current(&self, state: &State) -> bool {
		matches!(state.binding, Binding::Bound { generation, .. } if generation == self.generation)
	}
}

/// A pull handle on the newest decoded source picture.
///
/// Holding it keeps the ladder's source subscription and video decoder running,
/// with or without rungs encoding; dropping the last one releases that demand and
/// the picture it left in the slot. Obtained from
/// [`Transcoder::decoded`](crate::Transcoder::decoded); see the
/// [module docs](self).
///
/// ```no_run
/// # async fn example(decoded: &mut moq_transcode::decoded::Consumer) {
/// // Each call waits for a picture newer than the last one returned,
/// // skipping any that arrived while the caller was busy.
/// while let Some(frame) = decoded.next().await {
///     println!("{:?} at {:?}", frame.size(), frame.timestamp);
/// }
/// # }
/// ```
pub struct Consumer {
	state: kio::Consumer<State>,
	/// Releases this handle's count, which only the writing side may change.
	slot: kio::Weak<State>,
	/// The [`State::stored`] of the picture last returned.
	seen: u64,
}

impl Consumer {
	/// The newest decoded picture since the one last returned, or `None` once the
	/// transcoder is gone.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<Arc<moq_video::Frame>>> {
		let seen = &mut self.seen;
		match ready!(self.state.poll(waiter, |state| newer(state, seen))) {
			Ok(frame) => Poll::Ready(Some(frame)),
			// Closed: discard the Ref so its lock guard doesn't escape this call.
			Err(_) => Poll::Ready(None),
		}
	}

	/// The newest decoded picture since the one last returned, or `None` if there is
	/// none yet.
	///
	/// `None` does NOT mean the transcoder is gone; see [`is_closed`](Self::is_closed).
	pub fn try_next(&mut self) -> Option<Arc<moq_video::Frame>> {
		match newer(&self.state.read(), &mut self.seen) {
			Poll::Ready(frame) => Some(frame),
			Poll::Pending => None,
		}
	}

	/// True once the transcoder is gone: no picture will arrive again.
	pub fn is_closed(&self) -> bool {
		self.state.is_closed()
	}
}

/// The picture in the slot if `seen` has not been handed it, moving `seen` past it.
fn newer(state: &State, seen: &mut u64) -> Poll<Arc<moq_video::Frame>> {
	match &state.binding {
		Binding::Bound { frame: Some(frame), .. } if state.stored != *seen => {
			*seen = state.stored;
			Poll::Ready(frame.clone())
		}
		_ => Poll::Pending,
	}
}

impl Drop for Consumer {
	fn drop(&mut self) {
		let Some(slot) = self.slot.upgrade() else { return };
		let Ok(mut state) = slot.write() else { return };
		state.handles = state.handles.saturating_sub(1);
		if state.handles > 0 {
			return;
		}
		// Nobody is left to read: the picture pins a decoder surface, and the hold the
		// decode, for nothing.
		let held = std::mem::take(&mut state.binding);
		drop(state);
		drop(held);
	}
}

#[cfg(test)]
mod test;
