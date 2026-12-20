use std::{
	io,
	pin::Pin,
	task::{Context, Poll, ready},
	time::Duration,
};

use kio::clock::{self, Instant};
use moq_net::bandwidth::{Cap, Limit};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Live byte-stream limits shared with the session driver.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Pacer {
	/// Limit on bytes arriving from the peer, including framing.
	pub receive: Limit,
	/// Limit on bytes sent to the peer, including framing.
	pub send: Limit,
}

/// Limit each I/O before either record framing or tungstenite can buffer a message.
pub(crate) struct Paced<S> {
	io: S,
	read: Direction,
	write: Direction,
	pub(crate) socket: Option<crate::SharedSocketStats>,
}

impl<S> Paced<S> {
	pub(crate) fn new(io: S) -> Box<Self> {
		Box::new(Self {
			io,
			read: Direction::default(),
			write: Direction::default(),
			socket: None,
		})
	}

	pub(crate) fn pacer(&self) -> Pacer {
		Pacer {
			receive: self.read.limit.clone(),
			send: self.write.limit.clone(),
		}
	}
}

// Credit in bit-nanoseconds retains fractional bytes even below eight bits per second.
const BYTE: u128 = 8_000_000_000;

#[derive(Default)]
struct Direction {
	limit: Limit,
	park: kio::Park,
	bucket: Option<Bucket>,
}

struct Bucket {
	cap: Cap,
	last: Instant,
	credit: u128,
	timer: Option<clock::Sleep>,
}

impl Bucket {
	fn burst(cap: Cap) -> u128 {
		(u128::from(cap.rate.as_bps()).saturating_mul(cap.burst.as_nanos())).max(BYTE)
	}

	fn refill(&mut self, now: Instant) {
		let elapsed = now.saturating_duration_since(self.last).as_nanos();
		let earned = elapsed.saturating_mul(u128::from(self.cap.rate.as_bps()));
		self.credit = self.credit.saturating_add(earned).min(Self::burst(self.cap));
		self.last = now;
	}
}

impl Direction {
	fn poll_allowance(&mut self, cx: &mut Context<'_>, len: usize, changed: impl FnOnce(Option<Cap>)) -> Poll<usize> {
		if len == 0 {
			return Poll::Ready(0);
		}
		let current = self.bucket.as_ref().map(|bucket| bucket.cap);
		let mut cap = current;
		while let Poll::Ready(next) = self.park.poll(cx, |waiter| self.limit.poll_changed(waiter)) {
			cap = next;
		}
		if cap != current {
			self.bucket = cap.map(|cap| {
				let now = clock::now();
				let mut credit = Bucket::burst(cap);
				// Refreshing a grant must not mint another burst.
				if let Some(previous) = &mut self.bucket {
					previous.refill(now);
					credit = credit.min(previous.credit);
				}
				Bucket {
					cap,
					last: now,
					credit,
					timer: None,
				}
			});
			changed(cap);
		}
		let Some(bucket) = &mut self.bucket else {
			return Poll::Ready(len);
		};
		let now = clock::now();
		bucket.refill(now);
		let rate = u128::from(bucket.cap.rate.as_bps());
		// At zero, only a change to the limit can make progress.
		if rate == 0 {
			return Poll::Pending;
		}
		// Batch wakeups without waiting for more credit than the burst can hold.
		let target = (rate * Duration::from_millis(10).as_nanos() / BYTE)
			.clamp(1, (len as u128).min(Bucket::burst(bucket.cap) / BYTE));
		if bucket.credit >= target * BYTE {
			return Poll::Ready((bucket.credit / BYTE).min(len as u128) as usize);
		}
		let nanos = (target * BYTE - bucket.credit).div_ceil(rate);
		let at = now.saturating_add(Duration::from_nanos(nanos as u64));
		let timer = bucket.timer.get_or_insert_with(|| clock::sleep_until(at));
		if timer.deadline() != at {
			timer.reset(at);
		}
		if Pin::new(timer).poll(cx).is_ready() {
			cx.waker().wake_by_ref();
		}
		Poll::Pending
	}

	fn charge(&mut self, bytes: usize) {
		if let Some(bucket) = &mut self.bucket {
			bucket.credit -= bytes as u128 * BYTE;
		}
	}
}

impl<S: AsyncRead + Unpin> AsyncRead for Paced<S> {
	fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		let available = ready!(this.read.poll_allowance(cx, buf.remaining(), |_| {}));
		let mut limited = buf.take(available);
		ready!(Pin::new(&mut this.io).poll_read(cx, &mut limited))?;
		let read = limited.filled().len();
		// SAFETY: take starts at buf's unfilled prefix, and the read initialized these bytes.
		unsafe { buf.assume_init(read) };
		buf.advance(read);
		this.read.charge(read);
		Poll::Ready(Ok(()))
	}
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Paced<S> {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		let available = ready!(this.write.poll_allowance(cx, buf.len(), |cap| {
			if let Some(socket) = &this.socket
				&& let Err(err) = socket
					.limit_send_buffer(cap.map(|cap| (Bucket::burst(cap) / BYTE).min(usize::MAX as u128) as usize))
			{
				// Some kernels reject bursts larger than their maximum. The bucket
				// still enforces the cap, just as for a type-erased HTTP upgrade.
				tracing::debug!(%err, "could not tune TCP send buffer");
			}
		}));
		let written = ready!(Pin::new(&mut this.io).poll_write(cx, &buf[..available]))?;
		this.write.charge(written);
		Poll::Ready(Ok(written))
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.io).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.io).poll_shutdown(cx)
	}
}

#[cfg(test)]
mod test;
