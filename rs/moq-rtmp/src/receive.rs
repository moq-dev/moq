use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use kio::clock::{self, Instant};
use moq_net::bandwidth::{Cap, Limit};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

// One byte of credit, expressed in bits times nanoseconds per second. Keeping the
// fractional credit allows any bitrate, including less than one byte per second.
const BYTE: u128 = 8_000_000_000;
// Once the burst is spent, earn a short batch before reading again. Low rates
// still progress a byte at a time, and small caller buffers don't wait for more.
const READ_INTERVAL: Duration = Duration::from_millis(10);

/// A TCP stream whose reads follow a live bitrate limit, applying TCP backpressure.
///
/// The cap bounds bytes read from the socket. TCP manages its own receive queue
/// and applies backpressure to the sender as that queue fills.
///
/// Wrap the socket before TLS so the cap includes TLS overhead, then pass the
/// resulting stream to [`Request::handshake`](crate::Request::handshake).
/// Start with an uncapped [`moq_net::bandwidth::Limit`] and pass a clone in
/// `moq_relay::auth::Limits::publish` to `Lease::gateway` so admission and
/// revalidation update the same connection.
pub struct Receive {
	stream: TcpStream,
	limit: Limit,
	park: kio::Park,
	bucket: Option<Bucket>,
	timer: Option<clock::Sleep>,
}

impl Receive {
	/// Wrap an accepted TCP stream with the receive limit the transport will enforce.
	pub fn new(stream: TcpStream, mut limit: Limit) -> Self {
		let bucket = limit.get().map(|cap| Bucket::new(cap, clock::now(), None));
		Self {
			stream,
			limit,
			park: kio::Park::default(),
			bucket,
			timer: None,
		}
	}
}

impl AsyncRead for Receive {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		if buf.remaining() == 0 {
			return Poll::Ready(Ok(()));
		}
		let this = &mut *self;
		let current = this.bucket.as_ref().map(|bucket| bucket.cap);
		let mut cap = current;
		while let Poll::Ready(next) = this.park.poll(cx, |waiter| this.limit.poll_changed(waiter)) {
			cap = next;
		}
		if cap != current {
			this.bucket = cap.map(|cap| Bucket::new(cap, clock::now(), this.bucket.as_mut()));
			this.timer = None;
		}
		let Some(bucket) = &mut this.bucket else {
			return Pin::new(&mut this.stream).poll_read(cx, buf);
		};
		if bucket.cap.rate.as_bps() == 0 {
			return Poll::Pending;
		}

		let now = clock::now();
		bucket.refill(now);
		let available = usize::try_from(bucket.credit / BYTE).unwrap_or(usize::MAX);
		let target = bucket.read_target(buf.remaining());
		if available < target {
			let at = now.saturating_add(bucket.wait_for(target));
			let timer = this.timer.get_or_insert_with(|| clock::sleep_until(at));
			if timer.deadline() != at {
				timer.reset(at);
			}
			if Pin::new(timer).poll(cx).is_ready() {
				// The clock advanced after we refilled. Poll again with fresh credit.
				cx.waker().wake_by_ref();
			}
			return Poll::Pending;
		}
		let mut limited = buf.take(available);
		ready!(Pin::new(&mut this.stream).poll_read(cx, &mut limited))?;
		let read = limited.filled().len();
		// SAFETY: `take` starts at the unfilled part of `buf`, and the successful
		// read initialized and filled these bytes in the same allocation.
		unsafe { buf.assume_init(read) };
		buf.advance(read);
		bucket.credit -= read as u128 * BYTE;
		Poll::Ready(Ok(()))
	}
}

impl AsyncWrite for Receive {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.stream).poll_write(cx, buf)
	}

	fn poll_write_vectored(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		bufs: &[io::IoSlice<'_>],
	) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
	}

	fn is_write_vectored(&self) -> bool {
		self.stream.is_write_vectored()
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_shutdown(cx)
	}
}

struct Bucket {
	cap: Cap,
	credit: u128,
	last: Instant,
}

impl Bucket {
	fn new(cap: Cap, now: Instant, previous: Option<&mut Self>) -> Self {
		let mut bucket = Self {
			cap,
			credit: 0,
			last: now,
		};
		let earned = match previous {
			Some(previous) => {
				previous.refill(now);
				previous.credit
			}
			None => bucket.burst(),
		};
		bucket.credit = earned.min(bucket.burst());
		bucket
	}

	fn burst(&self) -> u128 {
		let rate = u128::from(self.cap.rate.as_bps());
		if rate == 0 {
			return 0;
		}
		// The stream cannot deliver part of a byte.
		rate.saturating_mul(self.cap.burst.as_nanos()).max(BYTE)
	}

	fn refill(&mut self, now: Instant) {
		let elapsed = now.saturating_duration_since(self.last).as_nanos();
		let earned = elapsed.saturating_mul(u128::from(self.cap.rate.as_bps()));
		self.credit = self.credit.saturating_add(earned).min(self.burst());
		self.last = now;
	}

	fn read_target(&self, remaining: usize) -> usize {
		let rate = u128::from(self.cap.rate.as_bps());
		// Leave room to earn credit past the target when a timer wakes late.
		let batch = (rate * READ_INTERVAL.as_nanos()).min(self.burst() / 2) / BYTE;
		batch.clamp(1, remaining as u128) as usize
	}

	fn wait_for(&self, bytes: usize) -> Duration {
		let nanos = (bytes as u128 * BYTE - self.credit).div_ceil(u128::from(self.cap.rate.as_bps()));
		Duration::from_nanos(nanos as u64)
	}
}

/// The token bucket driven by five-byte operations, as `poll_read` drives it: an operation byte
/// and a big-endian `u32` value.
///
/// The operation byte's low two bits pick it. 0 sets a cap of `value` bits per second, its burst
/// `1 << (op >> 2)` microseconds, carrying the earned credit over as a cap change does. 1 lets
/// `value << (op >> 2 & 15)` nanoseconds pass. 2 and 3 read up to `value % 65536 + 1` bytes,
/// taking what the credit
/// covers once that reaches the read target, and otherwise asking how long to wait, which must be
/// exactly long enough to earn the target. Credit never exceeds the burst.
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) fn fuzz(data: &[u8]) -> bool {
	let mut now = Instant::ZERO;
	let mut bucket: Option<Bucket> = None;
	for &[op, a, b, c, d] in data.as_chunks::<5>().0 {
		let value = u32::from_be_bytes([a, b, c, d]);
		match op & 3 {
			0 => {
				let burst = Duration::from_micros(1 << (op >> 2).min(40));
				let cap = Cap::new(moq_net::bandwidth::Rate::from_bps(value.into())).with_burst(burst);
				bucket = Some(Bucket::new(cap, now, bucket.as_mut()));
			}
			1 => now = now.saturating_add(Duration::from_nanos(u64::from(value) << (op >> 2 & 15))),
			_ => {
				// A zero rate reads nothing, before the bucket is asked.
				let Some(bucket) = bucket.as_mut().filter(|bucket| bucket.cap.rate.as_bps() != 0) else {
					continue;
				};
				bucket.refill(now);
				let remaining = (value & 0xffff) as usize + 1;
				let target = bucket.read_target(remaining);
				assert!((1..=remaining).contains(&target), "read target {target} of {remaining}");
				let available = usize::try_from(bucket.credit / BYTE).unwrap_or(usize::MAX);
				if available < target {
					let rate = u128::from(bucket.cap.rate.as_bps());
					let needed = target as u128 * BYTE;
					let wait = bucket.wait_for(target).as_nanos();
					assert!(
						bucket.credit + wait * rate >= needed,
						"waiting {wait}ns does not earn {target} bytes"
					);
					assert!(
						bucket.credit + (wait - 1) * rate < needed,
						"waiting {wait}ns is longer than {target} bytes need"
					);
				} else {
					let read = available.min(remaining);
					bucket.credit -= read as u128 * BYTE;
				}
			}
		}
		if let Some(bucket) = &bucket {
			assert!(bucket.credit <= bucket.burst(), "credit beyond the burst");
		}
	}
	true
}

/// Operation sequences for [`fuzz`]: a cap, reads past its burst, waits, and a cap change.
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) fn seeds() -> Vec<Vec<u8>> {
	let op = |op: u8, value: u32| [&[op][..], &value.to_be_bytes()].concat();
	// A 4 Mb/s cap with a 1.024 s burst, then a 1 b/s one with a 16 µs burst.
	let fast = [
		op(10 << 2, 4_000_000),
		op(2, 8191),
		op(2, 8191),
		op(1, 2_000_000),
		op(2, 512),
	];
	let slow = [
		op(4 << 2, 1),
		op(2, 0),
		op(1 | 4 << 2, 1_000_000_000),
		op(2, 3),
		op(9 << 2, 9),
	];
	vec![fast.concat(), [fast.concat(), slow.concat()].concat()]
}

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::bandwidth::Rate;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	#[kio::test]
	async fn byte_credit_is_exact_across_ticks_and_cap_changes() {
		let start = clock::now();
		let mut bucket = Bucket::new(Cap::new(Rate::from_bps(3)), start, None);
		assert_eq!(bucket.credit, BYTE);
		bucket.credit -= BYTE;
		let ms = |ms| start.saturating_add(Duration::from_millis(ms));
		bucket.refill(ms(1000));
		assert_eq!(bucket.wait_for(1), Duration::from_nanos(1_666_666_667));

		let mut bucket = Bucket::new(Cap::new(Rate::from_bps(9)), ms(2000), Some(&mut bucket));
		assert_eq!(bucket.credit, 6_000_000_000, "a cap change preserves earned credit");
		bucket.refill(ms(2230));
		assert_eq!(bucket.credit / BYTE, 1);
		bucket.refill(ms(90_000));
		assert_eq!(bucket.credit, bucket.burst(), "idle time cannot bank extra credit");
	}

	#[kio::test]
	async fn spent_burst_refills_in_batches_at_high_rates() {
		let start = clock::now();
		let mut bucket = Bucket::new(Cap::new(Rate::from_mbps(4)), start, None);
		bucket.credit = 0;
		assert_eq!(bucket.read_target(8192), 5000);
		assert_eq!(bucket.read_target(1024), 1024);
		bucket.refill(start.saturating_add(Duration::from_micros(2)));
		assert_eq!(bucket.credit, BYTE);
		assert_eq!(bucket.wait_for(5000), READ_INTERVAL - Duration::from_micros(2));

		let cap = Cap::new(Rate::from_mbps(4)).with_burst(Duration::from_micros(1500));
		let mut bucket = Bucket::new(cap, start, None);
		bucket.credit = 0;
		let target = bucket.read_target(8192);
		assert_eq!(target, 375);
		assert_eq!(bucket.wait_for(target), Duration::from_micros(750));
		bucket.refill(start.saturating_add(Duration::from_millis(1)));
		assert_eq!(bucket.credit / BYTE, 500);
	}

	/// Receive buffer sizing stays with TCP: a fixed `SO_RCVBUF` near the burst was rejected
	/// for `Receive`. Read from the source because the reported size can't show a rewrite on
	/// every host: macOS autotunes even an explicitly set buffer as data arrives.
	#[test]
	fn receive_never_sizes_the_socket_buffer() {
		let (code, _) = include_str!("receive.rs")
			.split_once("#[cfg(test)]\nmod tests")
			.expect("the test module follows the code");
		for setter in ["recv_buffer_size", "RCVBUF"] {
			assert!(
				!code.contains(setter),
				"the receive path sets its buffer through {setter}"
			);
		}
	}

	#[tokio::test]
	async fn receive_follows_the_limit_after_the_stream_is_open() {
		use std::sync::Arc;
		use std::sync::atomic::{AtomicBool, Ordering};
		use std::task::{Wake, Waker};

		use tokio::net::TcpListener;

		#[derive(Default)]
		struct Woken(AtomicBool);
		impl Wake for Woken {
			fn wake(self: Arc<Self>) {
				self.0.store(true, Ordering::Relaxed);
			}
		}

		kio::clock::host_time();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let mut peer = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
		let (stream, _) = listener.accept().await.unwrap();
		let limit = Limit::default();
		let mut receive = Receive::new(stream, limit.clone());
		peer.write_all(b"handshake").await.unwrap();
		let mut handshake = [0; 9];
		receive.read_exact(&mut handshake).await.unwrap();
		assert_eq!(&handshake, b"handshake");

		limit.set(Cap::new(Rate::from_bps(8)));
		peer.write_all(b"media").await.unwrap();
		receive.stream.readable().await.unwrap();
		tokio::time::pause();
		let mut media = [0; 5];
		assert_eq!(receive.read(&mut media).await.unwrap(), 1);

		let mut next = Box::pin(receive.read(&mut media[1..]));
		assert!(futures_util::poll!(&mut next).is_pending(), "the burst is spent");
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(next.await.unwrap(), 1, "the cap earns one more byte");

		limit.set(Cap::new(Rate::ZERO));
		let woken = Arc::new(Woken::default());
		let waker = Waker::from(woken.clone());
		let mut remainder = Box::pin(receive.read_exact(&mut media[2..]));
		assert!(remainder.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
		limit.set(None);
		assert!(
			woken.0.load(Ordering::Relaxed),
			"lifting a cap wakes a read parked by it"
		);
		remainder.await.unwrap();
		assert_eq!(&media, b"media");
	}
}
