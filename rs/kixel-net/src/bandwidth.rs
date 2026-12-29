//! Bandwidth caps an embedder puts on one session.
//!
//! A [`Limit`] is a live [`Cap`] whose clones share it: the embedder keeps one and the
//! session enforces another however its protocol allows.

use std::task::Poll;

use crate::Rate;

/// A rate cap: the sustained rate traffic may arrive or leave at, and the burst above it.
///
/// What it counts is up to whoever enforces it: QMux counts every byte on its transport,
/// framing included, while WebRTC counts RTP media payload, leaving RTP headers, padding,
/// SRTP, and UDP overhead outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cap {
	/// The sustained rate.
	pub rate: Rate,
	/// How far ahead of `rate` traffic may run, as time at `rate`. Defaults to
	/// [`Cap::DEFAULT_BURST`], as on QUIC.
	pub burst: std::time::Duration,
}

impl Cap {
	/// About one second of the cap.
	pub const DEFAULT_BURST: std::time::Duration = std::time::Duration::from_secs(1);

	/// A cap at `rate` with the default burst.
	pub const fn new(rate: Rate) -> Self {
		Self {
			rate,
			burst: Self::DEFAULT_BURST,
		}
	}

	/// This cap with a burst of `burst` at its rate.
	pub const fn with_burst(mut self, burst: std::time::Duration) -> Self {
		self.burst = burst;
		self
	}
}

impl From<Rate> for Cap {
	fn from(rate: Rate) -> Self {
		Self::new(rate)
	}
}

/// A live cap for one session, uncapped while it holds `None`.
///
/// Clones share the cap, so an embedder keeps one and hands another to the session, which
/// follows each [`set`](Self::set) at once. [`Default`] is uncapped.
pub struct Limit {
	cap: kio::Producer<Option<Cap>>,
	/// The cap [`poll_changed`](Self::poll_changed) last reported through this handle.
	last: Option<Cap>,
}

impl Limit {
	/// A handle starting at `cap`, or uncapped for `None`.
	pub fn new(cap: impl Into<Option<Cap>>) -> Self {
		let cap = cap.into();
		Self {
			cap: kio::Producer::new(cap),
			last: cap,
		}
	}

	/// Replace the cap; `None` lifts it.
	pub fn set(&self, cap: impl Into<Option<Cap>>) {
		let cap = cap.into();
		// Only a dropped producer closes the channel, and this handle is one.
		if let Ok(mut state) = self.cap.write()
			&& *state != cap
		{
			*state = cap;
		}
	}

	/// The current cap, if any, which [`poll_changed`](Self::poll_changed) then counts as seen.
	pub fn get(&mut self) -> Option<Cap> {
		self.last = *self.cap.read();
		self.last
	}

	/// The cap once it differs from the one this handle last saw: at its creation or clone,
	/// its last [`get`](Self::get), or its last report.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<Cap>> {
		let last = self.last;
		match self.cap.poll_ref(waiter, |cap| match **cap {
			cap if cap != last => Poll::Ready(cap),
			_ => Poll::Pending,
		}) {
			Poll::Ready(Ok(cap)) => {
				self.last = cap;
				Poll::Ready(cap)
			}
			// This handle holds the producer, so the channel never closes under it.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}
}

impl Clone for Limit {
	fn clone(&self) -> Self {
		Self {
			cap: self.cap.clone(),
			last: *self.cap.read(),
		}
	}
}

impl Default for Limit {
	fn default() -> Self {
		Self::new(None)
	}
}

impl std::fmt::Debug for Limit {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Limit").field(&*self.cap.read()).finish()
	}
}

#[cfg(test)]
mod tests;
