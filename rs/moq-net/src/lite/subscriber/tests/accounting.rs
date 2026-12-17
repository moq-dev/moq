//! Deliver the publisher model's wire through the real group reader. Advancing a
//! lease consumes bytes but only releasing it returns their connection credit.

use super::*;
use crate::lite::test_transport::{ResetError, ScriptedSession};
use crate::transport::poll;
use bytes::{Buf, Bytes};

/// A peer's stream: bytes so far, then open, FIN (`Some(None)`), or a reset code.
#[derive(Default)]
pub(in crate::lite) struct Pipe {
	bytes: Bytes,
	end: Option<Option<u32>>,
	held: usize,
	/// Credit the reader handed back by releasing leases.
	returned: usize,
	/// Every byte the peer sent.
	sent: usize,
	/// The reader stopped the stream, so the transport discards what it holds.
	stopped: bool,
}

/// The receive side of a [`Pipe`] the test keeps writing to.
#[derive(Clone, Default)]
pub(in crate::lite) struct Incoming(pub Arc<std::sync::Mutex<Pipe>>);

impl Incoming {
	pub fn push(&self, bytes: &[u8]) {
		let mut pipe = self.0.lock().unwrap();
		pipe.sent += bytes.len();
		pipe.bytes = [pipe.bytes.as_ref(), bytes].concat().into();
	}

	/// End the stream: `None` is a FIN, `Some` a reset with that code.
	pub fn end(&self, reset: Option<u32>) {
		self.0.lock().unwrap().end = Some(reset);
	}

	/// Whether every byte sent so far came back as credit.
	pub fn released(&self) -> bool {
		let pipe = self.0.lock().unwrap();
		pipe.stopped || pipe.returned == pipe.sent
	}
}

pub(in crate::lite) struct Lease<'a>(std::sync::MutexGuard<'a, Pipe>);

impl Buf for Lease<'_> {
	fn remaining(&self) -> usize {
		self.0.bytes.len()
	}
	fn chunk(&self) -> &[u8] {
		&self.0.bytes
	}
	fn advance(&mut self, n: usize) {
		self.0.bytes.advance(n);
		self.0.held += n;
	}
}

impl poll::Lease for Lease<'_> {
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		std::iter::once(self.chunk())
	}
	fn is_fin(&self) -> bool {
		self.0.end == Some(None)
	}
	fn release(mut self) {
		self.0.returned += std::mem::take(&mut self.0.held);
	}
}

impl poll::RecvStream for Incoming {
	type Error = ResetError;
	type Lease<'a> = Lease<'a>;

	fn poll_lease(&mut self, _: &kio::Waiter, want: usize) -> Poll<Result<Lease<'_>, ResetError>> {
		let pipe = self.0.lock().unwrap();
		if pipe.bytes.len() < want {
			match pipe.end {
				// Open: wait for more.
				None => return Poll::Pending,
				Some(Some(code)) => return Poll::Ready(Err(ResetError(Some(code)))),
				Some(None) => {}
			}
		}
		Poll::Ready(Ok(Lease(pipe)))
	}

	fn set_priority(&mut self, _: i64) {}
	fn stop(&mut self, _: u32) {
		self.0.lock().unwrap().stopped = true;
	}
}

impl UniServe {
	/// Serve `incoming` as a uni stream `subscriber` accepted.
	pub(in crate::lite) fn incoming(subscriber: Subscriber, incoming: Incoming) -> Self {
		let reader = Reader::new(crate::transport::boxed::RecvStream::new(incoming), subscriber.version);
		Self {
			subscriber,
			state: UniState::Start { reader },
		}
	}
}

impl Subscriber {
	/// The header and whole frames delivered before a reset cost credit too.
	/// Read the prefix before surfacing the reset, as RESET_STREAM_AT promises.
	pub(in crate::lite) fn receive_accounted(bytes: &[u8], reset: Option<u32>, span: std::ops::Range<u64>) {
		let version = Version::Lite07;
		let subscriber = serve_over(ScriptedSession::new(Vec::new()), version).subscriber;
		subscriber.peer_setup.set(lite::Setup::default()).unwrap();
		let tail = kio::Producer::new(Tail::proven());
		let track = track::Producer::new(Arc::default(), "video", track::Info::timed());
		subscriber.subscribes.lock().insert(
			0,
			TrackEntry::accepted(track, lite07(Some(Timescale::MILLI)), tail.clone()),
		);
		let incoming = Incoming::default();
		incoming.push(bytes);
		incoming.end(reset);
		let mut uni = UniServe::incoming(subscriber, incoming.clone());
		let Poll::Ready(result) = uni.poll_serve(&kio::Waiter::noop()) else {
			panic!("stream parked at end of input")
		};
		result.unwrap(); // UniServe contains group errors on the stream.
		assert!(incoming.released(), "unreleased receive credit");
		drop(uni);
		assert!(!tail.read().is_reading());
		assert!(tail.read().covers(span));
	}
}
