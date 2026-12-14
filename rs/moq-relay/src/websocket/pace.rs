use std::{
	io,
	pin::Pin,
	task::{Context, Poll, ready},
	time::Duration,
};

use kio::clock::{self, Instant};
use moq_net::bandwidth::{Cap, Limit};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::auth::{Limits, Pacer};

/// Charge the upgraded byte stream before QMux can buffer a whole WebSocket message.
pub(super) struct Paced<S> {
	io: S,
	read: Direction,
	write: Direction,
	tcp: Option<fn(&S) -> &TcpStream>,
	original_send_buffer: Option<usize>,
}

impl<S> Paced<S> {
	pub(super) fn new(io: S, tcp: Option<fn(&S) -> &TcpStream>) -> (Self, Pacer) {
		let read = Direction::default();
		let write = Direction::default();
		let pacer = Pacer::Gateway(Limits {
			publish: Some(read.limit.clone()),
			subscribe: Some(write.limit.clone()),
		});
		(
			Self {
				io,
				read,
				write,
				tcp,
				original_send_buffer: None,
			},
			pacer,
		)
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
		(u128::from(cap.rate.as_bps()) * cap.burst.as_nanos()).max(BYTE)
	}

	fn refill(&mut self, now: Instant) {
		let elapsed = now.saturating_duration_since(self.last).as_nanos();
		let earned = elapsed.saturating_mul(u128::from(self.cap.rate.as_bps()));
		self.credit = self.credit.saturating_add(earned).min(Self::burst(self.cap));
		self.last = now;
	}
}

impl Direction {
	fn poll_allowance(
		&mut self,
		cx: &mut Context<'_>,
		len: usize,
		changed: impl FnOnce(Option<Cap>) -> io::Result<()>,
	) -> Poll<io::Result<usize>> {
		if len == 0 {
			return Poll::Ready(Ok(0));
		}
		let waiter = self.park.hold(cx);
		let current = self.bucket.as_ref().map(|bucket| bucket.cap);
		let mut cap = current;
		while let Poll::Ready(next) = self.limit.poll_changed(waiter) {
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
			changed(cap)?;
		}
		let Some(bucket) = &mut self.bucket else {
			return Poll::Ready(Ok(len));
		};
		let now = clock::now();
		bucket.refill(now);
		let rate = u128::from(bucket.cap.rate.as_bps());
		// Batch wakeups at high rates. Auth rates are positive, even for sub-byte caps.
		let target = (rate * Duration::from_millis(10).as_nanos() / BYTE).clamp(1, len as u128);
		if bucket.credit >= target * BYTE {
			return Poll::Ready(Ok((bucket.credit / BYTE).min(len as u128) as usize));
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
		let available = ready!(this.read.poll_allowance(cx, buf.remaining(), |_| Ok(())))?;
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
			// An external HTTP server can leave the socket type-erased. Both paths
			// still meter every write, independent of kernel pacing support.
			if let Some(tcp) = this.tcp {
				let socket = socket2::SockRef::from(tcp(&this.io));
				let original = *this.original_send_buffer.get_or_insert(socket.send_buffer_size()?);
				let size = cap.map_or(original as u128, |cap| Bucket::burst(cap) / BYTE);
				// Linux doubles SO_SNDBUF for bookkeeping, including on getsockopt.
				let size = if cfg!(target_os = "linux") {
					size.div_ceil(2)
				} else {
					size
				};
				socket.set_send_buffer_size(size.clamp(1, i32::MAX as u128) as usize)?;
			}
			Ok(())
		}))?;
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
