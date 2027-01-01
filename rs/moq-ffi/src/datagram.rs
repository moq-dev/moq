//! Live datagram tracks, independent of stream tracks with the same name.

use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};

use crate::consumer::MoqBroadcastConsumer;
use crate::error::MoqError;
use crate::ffi::{Background, OneShot, Poisonable, Polled};
use crate::media::MoqDatagram;
use crate::producer::{Child, Hold, MoqBroadcastProducer, Owner};

/// Publisher properties of a datagram track, fixed at creation.
#[derive(Clone, Default, uniffi::Record)]
pub struct MoqDatagramInfo {
	/// Publisher priority, breaking ties between equal subscriber priorities.
	#[uniffi(default = 0)]
	pub priority: i8,
	/// Timestamp ticks per second, or null for an untimed track.
	#[uniffi(default = None)]
	pub timescale: Option<u64>,
}

impl TryFrom<MoqDatagramInfo> for moq_net::datagram::Info {
	type Error = MoqError;

	fn try_from(info: MoqDatagramInfo) -> Result<Self, Self::Error> {
		let timescale = info
			.timescale
			.map(moq_net::Timescale::new)
			.transpose()
			.map_err(|_| MoqError::Codec {
				reason: "invalid datagram timescale".into(),
			})?;
		Ok(Self::default().with_priority(info.priority).with_timescale(timescale))
	}
}

impl From<moq_net::datagram::Info> for MoqDatagramInfo {
	fn from(info: moq_net::datagram::Info) -> Self {
		Self {
			priority: info.priority,
			timescale: info.timescale.map(|scale| scale.as_u64()),
		}
	}
}

#[uniffi::export]
impl MoqBroadcastProducer {
	/// Create a live datagram track in its own namespace.
	///
	/// Errors with `Duplicate` while a live datagram track holds the name.
	pub fn create_datagrams(
		&self,
		name: String,
		info: Option<MoqDatagramInfo>,
	) -> Result<Arc<MoqDatagramProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let info = info.unwrap_or_default().try_into()?;
		self.with_state(|state| {
			let producer = state
				.broadcast
				.create_datagrams(name, info)
				.ok_or(MoqError::Duplicate)?;
			MoqDatagramProducer::child(producer, &self.owner)
		})
	}
}

#[uniffi::export]
impl MoqBroadcastConsumer {
	/// Subscribe to a live datagram track, receiving only datagrams written from now on.
	///
	/// On a cold on-demand path, its first read follows the claim onto the job it started, as
	/// every read of this broadcast does, settling the broadcast only once the subscription is
	/// accepted.
	pub fn datagrams(&self, name: String) -> Result<Arc<MoqDatagramConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		let datagrams = match self.routed_binding()? {
			Some(binding) => {
				let priority = Arc::new(AtomicI8::new(0));
				let current: Arc<Mutex<Option<moq_net::datagram::Consumer>>> = Arc::new(Mutex::new(None));
				let track = name.clone();
				let current_priority = priority.clone();
				let current_consumer = current.clone();
				let mut open = binding
					.open(move |broadcast| {
						// Drop any prior in-flight consumer before opening on a replacement pin.
						*current_consumer.lock().recover() = None;
						let mut consumer = broadcast.datagrams(&track)?;
						consumer.set_priority(current_priority.load(Ordering::Relaxed));
						*current_consumer.lock().recover() = Some(consumer);
						Ok(DatagramOpening {
							consumer: current_consumer.clone(),
						})
					})
					.into_inner();
				// Start the request now so publisher handlers see it before `info()`/`recv()`, and
				// surface synchronous lookup errors (such as `NotFound` on a local broadcast) now.
				match open.poll_ok(&kio::Waiter::noop()) {
					Poll::Ready(Ok((_, consumer))) => Datagrams::Ready(consumer),
					Poll::Ready(Err(error)) => return Err(error.into()),
					Poll::Pending => Datagrams::Opening {
						name,
						priority,
						current,
						open,
					},
				}
			}
			None => Datagrams::Ready(self.inner.datagrams(&name)?),
		};
		Ok(Arc::new(MoqDatagramConsumer::from_state(
			datagrams,
			self.driver.clone(),
		)))
	}
}

/// Writes datagrams keyed by their timestamp, with no groups or cache.
#[derive(uniffi::Object)]
pub struct MoqDatagramProducer {
	inner: Polled<moq_net::datagram::Producer>,
	hold: Hold,
}

impl MoqDatagramProducer {
	fn child(producer: moq_net::datagram::Producer, owner: &Arc<Owner>) -> Result<Arc<Self>, MoqError> {
		owner.adopt(Arc::new(Self {
			inner: Polled::new(producer),
			hold: Hold::new(owner),
		}))
	}
}

impl Child for MoqDatagramProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		drop(self.inner.take(|_| Ok(())));
		self.hold.release();
	}
}

impl Drop for MoqDatagramProducer {
	fn drop(&mut self) {
		Child::close(self);
	}
}

#[uniffi::export]
impl MoqDatagramProducer {
	/// The datagram track's name.
	pub fn name(&self) -> Result<String, MoqError> {
		self.inner
			.peek(|producer| producer.name().to_owned())
			.ok_or(MoqError::Closed)
	}

	/// The publisher properties fixed when this track was created.
	pub fn info(&self) -> Result<MoqDatagramInfo, MoqError> {
		self.inner
			.peek(|producer| (*producer.info()).into())
			.ok_or(MoqError::Closed)
	}

	/// Write a datagram keyed by its timestamp, which must match the track's timescale.
	///
	/// The same timestamp must always carry the same payload: new content takes a fresh one.
	/// A scale-less track has no time, so there the timestamp is a bare
	/// [unscaled](crate::media::MoqTimestamp::unscaled) key.
	pub fn write(&self, datagram: MoqDatagram) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let datagram = moq_net::datagram::Datagram::new(datagram.timestamp.try_into()?, datagram.payload);
		Ok(self
			.inner
			.peek_mut(|producer| producer.write(datagram))
			.ok_or(MoqError::Closed)??)
	}

	/// Create a local consumer, starting with the next datagram written.
	pub fn consume(&self) -> Result<Arc<MoqDatagramConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		let consumer = self.inner.peek(|producer| producer.consume()).ok_or(MoqError::Closed)?;
		Ok(Arc::new(MoqDatagramConsumer::new(consumer, Background::default())))
	}

	/// The highest subscriber priority, or null while nobody consumes this track.
	pub fn priority(&self) -> Result<Option<i8>, MoqError> {
		self.inner.peek(|producer| producer.priority()).ok_or(MoqError::Closed)
	}

	/// Wait until the aggregate subscriber priority differs from `last`.
	pub async fn priority_changed(&self, last: Option<i8>) -> Result<Option<i8>, MoqError> {
		let result = self
			.inner
			.wait(|producer, waiter| {
				// The producer compares against what it last returned, which another call on this
				// shared handle may have moved past `last`. Register first, then compare to `last`,
				// so a change after the check still wakes this wait.
				loop {
					match producer.poll_priority_changed(waiter) {
						Poll::Ready(priority) if priority != last => return Poll::Ready(Ok(priority)),
						Poll::Ready(_) => continue,
						Poll::Pending => {
							let now = producer.priority();
							return match now != last {
								true => Poll::Ready(Ok(now)),
								false => Poll::Pending,
							};
						}
					}
				}
			})
			.await;
		// The wait ends as cancelled both when the producer is gone and when the runtime stops.
		if result.is_err() && self.inner.peek(|_| ()).is_none() {
			return Err(MoqError::Closed);
		}
		result
	}

	/// Finish the track; existing consumers drain their unread datagrams before its end.
	///
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		// Only a producer already gone refuses.
		let producer = self.inner.take(|_| Ok(())).map_err(|_| MoqError::Closed)?;
		producer.finish();
		self.hold.release();
		Ok(())
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector: readers end with `Dropped`. Later calls fail with `Closed`;
	/// closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}
}

/// Opens a datagram consumer on a broadcast at once, answering once the publisher accepts it
/// (`poll_info`), so a cold on-demand claim settles only on a real acceptance.
struct DatagramOpening {
	consumer: Arc<Mutex<Option<moq_net::datagram::Consumer>>>,
}

impl Drop for DatagramOpening {
	fn drop(&mut self) {
		// Release the in-flight consumer immediately when the opener is cancelled or replaced.
		*self.consumer.lock().recover() = None;
	}
}

impl kio::Task for DatagramOpening {
	type Output = moq_net::Result<moq_net::datagram::Consumer>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let mut guard = self.consumer.lock().recover();
		let result = ready!(guard.as_ref().expect("answers once").poll_info(waiter));
		let consumer = guard.take().expect("answers once");
		Poll::Ready(result.map(|_| consumer))
	}
}

/// Lifecycle of a datagram consumer, opening through a binding until accepted.
#[expect(clippy::large_enum_variant, reason = "one per consumer, opening only until accepted")]
enum Datagrams {
	Opening {
		name: String,
		priority: Arc<AtomicI8>,
		current: Arc<Mutex<Option<moq_net::datagram::Consumer>>>,
		open: moq_mux::binding::Open<DatagramOpening>,
	},
	Ready(moq_net::datagram::Consumer),
	Failed {
		name: String,
		priority: i8,
		error: moq_mux::Error,
	},
}

impl Datagrams {
	fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<Result<&mut moq_net::datagram::Consumer, MoqError>> {
		if let Self::Opening {
			name, priority, open, ..
		} = self
		{
			match ready!(open.poll_ok(waiter)) {
				Ok((_, consumer)) => *self = Self::Ready(consumer),
				Err(error) => {
					let name = std::mem::take(name);
					let priority = priority.load(Ordering::Relaxed);
					*self = Self::Failed {
						name,
						priority,
						error: error.clone(),
					};
					return Poll::Ready(Err(error.into()));
				}
			}
		}
		match self {
			Self::Ready(consumer) => Poll::Ready(Ok(consumer)),
			Self::Failed { error, .. } => Poll::Ready(Err(error.clone().into())),
			Self::Opening { .. } => unreachable!("opened above"),
		}
	}

	fn name(&self) -> String {
		match self {
			Self::Opening { name, .. } | Self::Failed { name, .. } => name.clone(),
			Self::Ready(consumer) => consumer.name().to_owned(),
		}
	}

	fn priority(&self) -> i8 {
		match self {
			Self::Opening { priority, .. } => priority.load(Ordering::Relaxed),
			Self::Failed { priority, .. } => *priority,
			Self::Ready(consumer) => consumer.priority(),
		}
	}

	fn set_priority(&mut self, value: i8) {
		match self {
			Self::Opening { priority, current, .. } => {
				priority.store(value, Ordering::Relaxed);
				if let Some(consumer) = current.lock().recover().as_mut() {
					consumer.set_priority(value);
				}
			}
			Self::Failed { priority, .. } => *priority = value,
			Self::Ready(consumer) => consumer.set_priority(value),
		}
	}
}

/// Reads a live datagram track from its own arrival cursor.
#[derive(uniffi::Object)]
pub struct MoqDatagramConsumer {
	inner: Polled<Datagrams>,
}

impl MoqDatagramConsumer {
	fn new(consumer: moq_net::datagram::Consumer, driver: Background) -> Self {
		Self::from_state(Datagrams::Ready(consumer), driver)
	}

	fn from_state(state: Datagrams, driver: Background) -> Self {
		Self {
			inner: Polled::new(state).supervised(driver),
		}
	}
}

#[uniffi::export]
impl MoqDatagramConsumer {
	/// The datagram track's name.
	pub fn name(&self) -> Result<String, MoqError> {
		self.inner.peek(Datagrams::name).ok_or(MoqError::Closed)
	}

	/// Wait for the publisher to accept this track and return its properties.
	pub async fn info(&self) -> Result<MoqDatagramInfo, MoqError> {
		self.inner
			.wait(|datagrams, waiter| {
				let consumer = ready!(datagrams.poll_ready(waiter))?;
				Poll::Ready(Ok(ready!(consumer.poll_info(waiter))?.into()))
			})
			.await
	}

	/// Receive the next datagram in arrival order, or null after the track finishes.
	pub async fn recv(&self) -> Result<Option<MoqDatagram>, MoqError> {
		self.inner
			.wait(|datagrams, waiter| {
				let consumer = ready!(datagrams.poll_ready(waiter))?;
				Poll::Ready(Ok(ready!(consumer.poll_recv(waiter))?.map(|datagram| MoqDatagram {
					timestamp: datagram.timestamp.into(),
					payload: datagram.payload.to_vec(),
				})))
			})
			.await
	}

	/// This consumer's subscriber priority.
	pub fn priority(&self) -> Result<i8, MoqError> {
		self.inner.peek(Datagrams::priority).ok_or(MoqError::Closed)
	}

	/// Change this consumer's subscriber priority, higher first.
	pub fn set_priority(&self, priority: i8) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner
			.peek_mut(|datagrams| datagrams.set_priority(priority))
			.ok_or(MoqError::Closed)
	}

	/// Cancel current and future reads and release this consumer's demand.
	pub fn cancel(&self) {
		self.inner.cancel();
	}
}

/// Handles requests for datagram tracks separately from stream tracks.
#[derive(uniffi::Object)]
pub struct MoqDatagramRequests {
	inner: Polled<moq_net::broadcast::DatagramRequests>,
	hold: Hold,
}

impl MoqDatagramRequests {
	pub(crate) fn new(requests: moq_net::broadcast::DatagramRequests, owner: &Arc<Owner>, driver: Background) -> Self {
		Self {
			inner: Polled::new(requests).supervised(driver),
			hold: Hold::new(owner),
		}
	}
}

#[uniffi::export]
impl MoqDatagramRequests {
	/// Wait for the next datagram track requested by a consumer, or `None` once the broadcast
	/// closes.
	pub async fn requested(&self) -> Result<Option<Arc<MoqDatagramRequest>>, MoqError> {
		let request = self
			.inner
			.wait(|requests, waiter| {
				Poll::Ready(match ready!(requests.poll_requested(waiter)) {
					Ok(request) => Ok(Some(request)),
					Err(moq_net::Error::Closed) => Ok(None),
					Err(err) => Err(err.into()),
				})
			})
			.await?;
		let Some(request) = request else { return Ok(None) };
		Ok(Some(Arc::new(MoqDatagramRequest {
			inner: OneShot::new(request),
			// Released by a cancel since, whose call this is.
			owner: self.hold.owner().map_err(|_| MoqError::Cancelled)?,
		})))
	}

	/// Cancel the handler and reject requests it has not handed out.
	pub fn cancel(&self) {
		self.inner.cancel();
		self.hold.release();
	}
}

/// A requested datagram track awaiting acceptance or rejection.
#[derive(uniffi::Object)]
pub struct MoqDatagramRequest {
	inner: OneShot<moq_net::datagram::Request>,
	owner: Arc<Owner>,
}

#[uniffi::export]
impl MoqDatagramRequest {
	/// The requested datagram track's name.
	pub fn name(&self) -> Result<String, MoqError> {
		self.inner.peek(|request| request.name().to_owned())
	}

	/// The highest priority among the consumers waiting for this track.
	pub fn priority(&self) -> Result<Option<i8>, MoqError> {
		self.inner.peek(|request| request.priority())
	}

	/// Accept the request with its fixed publisher properties.
	pub fn accept(&self, info: Option<MoqDatagramInfo>) -> Result<Arc<MoqDatagramProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let info = info.unwrap_or_default().try_into()?;
		self.inner
			.answer(|request| MoqDatagramProducer::child(request.accept(info), &self.owner))
	}

	/// Reject this request with an application error code.
	pub fn reject(&self, error_code: u16) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner.answer(|request| {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::App(error_code)));
			Ok(())
		})
	}
}
