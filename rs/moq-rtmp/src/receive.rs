use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use kio::clock::{self, Instant};
use moq_net::bandwidth::{Cap, Limit};
use socket2::SockRef;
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
/// Wrap the socket before any TLS layer so the cap includes TLS overhead. Start the
/// limit uncapped for the handshake and set it after authorizing a publisher.
pub struct Receive {
	stream: TcpStream,
	limit: Limit,
	park: kio::Park,
	cap: Option<Cap>,
	bucket: Option<Bucket>,
	timer: Option<clock::Sleep>,
	initial_buffer: Option<usize>,
}

impl Receive {
	/// Wrap an accepted TCP stream with the receive limit the transport will enforce.
	pub fn new(stream: TcpStream, mut limit: Limit) -> Self {
		let cap = limit.get();
		Self {
			stream,
			limit,
			park: kio::Park::default(),
			cap,
			bucket: None,
			timer: None,
			initial_buffer: None,
		}
	}

	fn configure(&mut self) -> io::Result<()> {
		let socket = SockRef::from(&self.stream);
		let uncapped = if cfg!(target_os = "linux") {
			// An explicit SO_RCVBUF turns off Linux autotuning. Ask the kernel for
			// its configured maximum when lifting a cap.
			MAX_RECV_BUFFER
		} else {
			match self.initial_buffer {
				Some(initial) => initial,
				None => *self.initial_buffer.insert(socket.recv_buffer_size()?),
			}
		};
		let now = clock::now();
		let next = self.cap.map(|cap| Bucket::new(cap, now, self.bucket.as_mut()));
		let size = match &next {
			Some(bucket) => bucket.burst().div_ceil(BYTE).clamp(1, MAX_RECV_BUFFER as u128) as usize,
			None => uncapped,
		};
		#[cfg(target_os = "macos")]
		let size = size.min(socket_buffer_max()?);
		socket.set_recv_buffer_size(size)?;
		self.bucket = next;
		self.timer = None;
		Ok(())
	}
}

impl AsyncRead for Receive {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		if buf.remaining() == 0 {
			return Poll::Ready(Ok(()));
		}
		let this = &mut *self;
		let waiter = this.park.hold(cx);
		// Reporting a change does not park the waiter for the next one.
		while let Poll::Ready(cap) = this.limit.poll_changed(waiter) {
			this.cap = cap;
		}
		if this.cap != this.bucket.as_ref().map(|bucket| bucket.cap) {
			this.configure()?;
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

// SO_RCVBUF takes a signed int, and Linux doubles it for bookkeeping.
const MAX_RECV_BUFFER: usize = i32::MAX as usize / 2;

#[cfg(target_os = "macos")]
fn socket_buffer_max() -> io::Result<usize> {
	// XNU clamps an oversized request but fails if the socket is already at its
	// ceiling. Read that ceiling so raising a cap above it doesn't end the stream.
	let mut size = 0u32;
	let mut len = std::mem::size_of_val(&size);
	// SAFETY: The name is NUL-terminated, the old-value buffer has len writable
	// bytes, and null with zero length leaves the sysctl unchanged.
	let result = unsafe {
		libc::sysctlbyname(
			c"kern.ipc.maxsockbuf".as_ptr(),
			(&raw mut size).cast(),
			&mut len,
			std::ptr::null_mut(),
			0,
		)
	};
	if result != 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(size as usize)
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

	#[cfg(target_os = "macos")]
	#[tokio::test]
	async fn consecutive_caps_above_the_socket_ceiling_apply_to_the_bucket() {
		kio::clock::host_time();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let _peer = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
		let (stream, _) = listener.accept().await.unwrap();
		let ceiling = socket_buffer_max().unwrap();
		let mut receive = Receive::new(stream, Limit::default());
		for bytes in [ceiling + 1, ceiling + 2] {
			let cap = Cap::new(Rate::from_bps(bytes as u64 * 8));
			receive.cap = Some(cap);
			receive.configure().unwrap();
			assert_eq!(SockRef::from(&receive.stream).recv_buffer_size().unwrap(), ceiling);
			assert_eq!(receive.bucket.as_ref().unwrap().cap, cap);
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
		let initial = SockRef::from(&stream).recv_buffer_size().unwrap();
		let limit = Limit::default();
		let mut receive = Receive::new(stream, limit.clone());
		peer.write_all(b"handshake").await.unwrap();
		let mut handshake = [0; 9];
		receive.read_exact(&mut handshake).await.unwrap();
		assert_eq!(&handshake, b"handshake");
		assert_eq!(SockRef::from(&receive.stream).recv_buffer_size().unwrap(), initial);

		limit.set(Cap::new(Rate::from_bps(8)));
		peer.write_all(b"media").await.unwrap();
		receive.stream.readable().await.unwrap();
		tokio::time::pause();
		let mut media = [0; 5];
		assert_eq!(receive.read(&mut media).await.unwrap(), 1);
		assert!(SockRef::from(&receive.stream).recv_buffer_size().unwrap() < initial);

		let mut next = Box::pin(receive.read(&mut media[1..]));
		assert!(futures::poll!(&mut next).is_pending(), "the burst is spent");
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
