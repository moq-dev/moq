//! A media track the catalog publishes.

use super::producer::Streamed;
use super::{Container, Finished, Frame, Producer};
use crate::catalog::hang::Wire;

/// A catalog entry by its key, with its config type erased.
pub(super) trait Named: Send + Sync {
	fn name(&self) -> &str;
}

/// A [`catalog::tracks::Rendition`](crate::catalog::tracks::Rendition) with its catalog extension
/// erased, so a [`Rendition`] names only its config.
trait Entry<R>: Named {
	fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp>;
	fn set(&mut self, config: R) -> crate::Result<()>;
	fn config(&self) -> crate::Result<R>;
	fn replace(&mut self, config: R) -> crate::Result<()>;
	fn replace_on_drop(&mut self, config: R) -> crate::Result<()>;
	fn supply_bitrate(&mut self, bitrate: u64) -> crate::Result<()>;
	fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()>;
	fn measuring(&self) -> bool;
	fn measure(&mut self, measurement: crate::catalog::tracks::Measurement);
	fn fresh(
		&self,
		container: Wire,
		info: moq_net::track::Info,
		interval: Option<std::time::Duration>,
	) -> crate::Result<Rendition<Wire, R>>;
}

impl<E, R> Named for crate::catalog::tracks::Rendition<E, R>
where
	E: crate::catalog::hang::CatalogExt,
	R: crate::catalog::RenditionConfig<E>,
{
	fn name(&self) -> &str {
		self.name()
	}
}

impl<E, R> Entry<R> for crate::catalog::tracks::Rendition<E, R>
where
	E: crate::catalog::hang::CatalogExt,
	R: crate::catalog::RenditionConfig<E>,
{
	fn fresh(
		&self,
		container: Wire,
		info: moq_net::track::Info,
		interval: Option<std::time::Duration>,
	) -> crate::Result<Rendition<Wire, R>> {
		self.fresh(container, info, interval)
	}

	fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		self.timestamp(hint)
	}

	fn set(&mut self, config: R) -> crate::Result<()> {
		self.set(config)
	}

	fn config(&self) -> crate::Result<R> {
		self.config()
	}

	fn replace(&mut self, config: R) -> crate::Result<()> {
		self.replace(config)
	}

	fn replace_on_drop(&mut self, config: R) -> crate::Result<()> {
		self.replace_on_drop(config)
	}

	fn supply_bitrate(&mut self, bitrate: u64) -> crate::Result<()> {
		self.supply_bitrate(bitrate)
	}

	fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		self.raise_jitter(jitter)
	}

	fn measuring(&self) -> bool {
		self.measuring()
	}

	fn measure(&mut self, measurement: crate::catalog::tracks::Measurement) {
		self.measure(measurement)
	}
}

/// A media config whose decoder identity names its track, so
/// [`Rendition::reconfigure`] can move a decoder change to a fresh one.
pub trait Reconfigurable: Clone + Send + 'static {
	/// Whether `other` decodes as this config does, so it may replace it in place.
	fn same_identity(&self, other: &Self) -> bool;

	/// The container the config declares.
	fn wire(&self) -> crate::Result<Wire>;
}

impl Reconfigurable for hang::catalog::VideoConfig {
	fn same_identity(&self, other: &Self) -> bool {
		self.same_identity(other)
	}

	fn wire(&self) -> crate::Result<Wire> {
		self.try_into()
	}
}

impl Reconfigurable for hang::catalog::AudioConfig {
	fn same_identity(&self, other: &Self) -> bool {
		self.same_identity(other)
	}

	fn wire(&self) -> crate::Result<Wire> {
		self.try_into()
	}
}

/// A media track the catalog publishes: a [`Producer`] and the catalog entry it owns, made through
/// [`catalog::Producer::video`](crate::catalog::Producer::video) and its sibling APIs.
///
/// It writes like the [`Producer`] it wraps, whose read-only methods it derefs to. The entry leaves
/// the catalog when this drops.
///
/// A plain [`Producer`] publishes no config, so it has none to edit:
///
/// ```compile_fail,E0599
/// # fn cannot_modify(mut track: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>) {
/// track.modify().unwrap();
/// # }
/// ```
pub struct Rendition<C: Container, R> {
	/// The catalog entry, `None` once the track was given up. Dropped before the track, so a handler
	/// asked for the track again finds the name free.
	entry: Option<Box<dyn Entry<R>>>,
	producer: Producer<C>,
}

impl<C: Container, R> std::ops::Deref for Rendition<C, R> {
	type Target = Producer<C>;

	// No `DerefMut`: a write through the bare producer would skip the catalog's measurement.
	fn deref(&self) -> &Self::Target {
		&self.producer
	}
}

impl<C: Container, R: Clone + Send + 'static> Rendition<C, R>
where
	crate::Error: From<C::Error>,
{
	/// Publish `producer`'s track as `entry`, which measures it.
	pub(crate) fn new<E>(producer: Producer<C>, entry: crate::catalog::tracks::Rendition<E, R>) -> Self
	where
		E: crate::catalog::hang::CatalogExt,
		R: crate::catalog::RenditionConfig<E>,
	{
		Self {
			producer: producer.with_estimator(entry.estimator()),
			entry: Some(Box::new(entry)),
		}
	}

	/// The catalog entry, refused once the track was given up.
	fn entry(&self) -> crate::Result<&dyn Entry<R>> {
		self.entry.as_deref().ok_or(moq_net::Error::Closed.into())
	}

	fn entry_mut(&mut self) -> crate::Result<&mut Box<dyn Entry<R>>> {
		self.entry.as_mut().ok_or(moq_net::Error::Closed.into())
	}

	/// Report every estimate, and how much media they cover, into an initial catalog waiting for them.
	fn measure(&mut self, ended: bool) {
		if let Some(entry) = self.entry.as_mut().filter(|entry| entry.measuring()) {
			entry.measure(self.producer.estimator.measurement(ended));
		}
	}

	/// The catalog key owned by this rendition.
	pub fn name(&self) -> &str {
		self.entry
			.as_ref()
			.map_or(self.producer.name(), |entry| entry.name())
	}

	/// Publish or replace this track's catalog config.
	///
	/// Unset jitter and delay keep their published floor; explicitly lowering either is refused.
	/// If an identity field changes, this returns [`crate::Error::IdentityChanged`]. Use
	/// [`Self::reconfigure`] to rotate to a fresh track in that case.
	pub fn set(&mut self, config: R) -> crate::Result<()> {
		self.entry_mut()?.set(config)
	}

	/// Advertise `bitrate` as the rendition's maximum, such as an encoder's retuned target. Every
	/// other published field stays as it is.
	#[deprecated(note = "set `bitrate` through `modify()` and commit the guard")]
	pub fn set_bitrate(&mut self, bitrate: u64) -> crate::Result<()> {
		self.entry_mut()?.supply_bitrate(bitrate)
	}

	/// Modify the published catalog config.
	///
	/// Jitter and delay may not drop below the published value: subscribers sized their buffers for
	/// it. Errors with [`NotPublished`](crate::Error::NotPublished) before the first [`set`](Self::set).
	pub fn modify(&mut self) -> crate::Result<Guard<'_, R>> {
		let entry = self.entry_mut()?;
		let config = entry.config()?;
		Ok(Guard {
			entry: entry.as_mut(),
			config: Some(config),
			unwinding: std::thread::panicking(),
		})
	}

	/// Resolve a timestamp on the broadcast's shared clock: `hint`, or the clock's reading now.
	///
	/// A reading comes from the clock rather than media, so one landing inside the newest group
	/// (or on its start) is moved past its latest frame and declared end so a keyframe still opens
	/// a fresh group.
	pub fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		let now = self.entry()?.timestamp(hint)?;
		let producer = &self.producer;
		match hint {
			Some(_) => Ok(now),
			None => Ok(crate::start::next_after(&producer.inner, now, producer.newest, producer.ended)?.1),
		}
	}

	/// Advertise at least `jitter`, which the container says its frames arrive late by.
	pub(crate) fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		self.entry_mut()?.raise_jitter(jitter)
	}

	/// The config the catalog holds for this track, once one is published.
	pub(crate) fn config(&self) -> crate::Result<R> {
		self.entry()?.config()
	}

	/// Buffer frames into each container frame; see [`Producer::with_buffer`].
	pub fn with_buffer(mut self, duration: std::time::Duration) -> Self {
		self.producer = self.producer.with_buffer(duration);
		self
	}

	/// Claim the measured peak bitrate; see [`Producer::with_bandwidth`].
	pub fn with_bandwidth(mut self, allocator: moq_net::bandwidth::Allocator) -> Self {
		self.producer = self.producer.with_bandwidth(allocator);
		self
	}

	/// Record a frame's reorder delay; see [`Producer::reorder`].
	pub fn reorder(&mut self, delay: std::time::Duration) {
		self.producer.reorder(delay);
	}

	/// Mark frames at or before `until` as history; see [`Producer::history`].
	pub fn history(&mut self, until: moq_net::Timestamp) {
		self.producer.history(until);
	}

	/// Write a frame to the track; see [`Producer::write`].
	pub fn write(&mut self, frame: Frame) -> crate::Result<()> {
		self.producer.write(frame)?;
		// The group may outlast the wait, which is bounded by the media written rather than cut.
		self.measure(false);
		Ok(())
	}

	/// Cut the current group; see [`Producer::cut`].
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.producer.cut(end)?;
		self.measure(false);
		Ok(())
	}

	/// [`cut`](Self::cut) without declaring an end; see [`Producer::cut_unended`].
	pub(crate) fn cut_unended(&mut self) -> crate::Result<()> {
		self.producer.cut_unended()?;
		self.measure(false);
		Ok(())
	}

	/// [`cut`](Self::cut) ahead of a keyframe at `next`; see [`Producer::cut_before`].
	pub(crate) fn cut_before(
		&mut self,
		next: moq_net::Timestamp,
		known: Option<moq_net::Timestamp>,
	) -> crate::Result<()> {
		self.producer.cut_before(next, known)?;
		self.measure(false);
		Ok(())
	}

	/// Publish a break in the timeline; see [`Producer::discontinuity`].
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		let marker = self.producer.break_off()?;
		// Before the marker, which starts the estimates over.
		self.measure(false);
		self.producer.mark(marker)
	}

	/// Finish the track; see [`Producer::finish`].
	///
	/// The rendition stays in the catalog until the [`Finished`] track drops.
	pub fn finish(mut self) -> crate::Result<Finished<C>> {
		self.finish_in_place()?;
		Ok(Finished {
			entry: self.entry.map(|entry| entry as Box<dyn Named>),
			producer: self.producer,
		})
	}

	/// Flush and finish the track, for an owner that keeps this rendition. A track that cannot
	/// close its last group is [given up](Self::fail) instead.
	pub(crate) fn finish_in_place(&mut self) -> crate::Result<()> {
		let finished = self.producer.finish_track();
		if self.producer.failed() {
			self.entry = None;
		}
		finished?;
		self.measure(true);
		self.producer.estimator.discontinuity();
		Ok(())
	}

	/// [`finish`](Self::finish) the track unless it already ended, for an owner about to drop it.
	pub(crate) fn end(&mut self) -> crate::Result<()> {
		match self.producer.over() {
			true => Ok(()),
			false => self.finish_in_place(),
		}
	}

	/// Give up the track; see [`Producer::fail`]. The rendition leaves the catalog, since the track
	/// can no longer be finished.
	pub(crate) fn fail(&mut self) {
		self.producer.fail();
		self.entry = None;
	}
}

impl<R: Clone + Send + 'static> Rendition<Wire, R> {
	/// Open a streamed frame; see [`Producer::open`].
	pub(crate) fn open(&mut self, frame: Frame, size: usize) -> crate::Result<Streamed> {
		self.producer.open(frame, size)
	}

	/// Finish a streamed frame; see [`Producer::commit`].
	pub(crate) fn commit(&mut self, frame: Streamed) -> crate::Result<()> {
		self.producer.commit(frame)?;
		self.measure(false);
		Ok(())
	}
}

impl<R: Reconfigurable> Rendition<Wire, R> {
	/// Publish a decoder change under a fresh raw track name.
	///
	/// Identity-preserving changes are published in place, like [`Self::set`]. When an identity
	/// field changes, the current track is finished and a numbered successor is created with the
	/// same measured group interval and buffering configuration.
	pub fn reconfigure(&mut self, config: R) -> crate::Result<()> {
		match self.config() {
			Ok(previous) if previous.same_identity(&config) => return self.set(config),
			Ok(_) => {}
			Err(crate::Error::NotPublished) => return self.set(config),
			Err(err) => return Err(err),
		}
		let interval = self.producer.member.as_ref().and_then(|member| member.interval());
		let info = self.producer.inner.info().clone();
		let mut next = (self.entry()?.fresh(config.wire()?, info, interval)?).with_buffer(self.producer.buffer_duration);
		next.set(config)?;
		self.finish_in_place()?;
		*self = next;
		Ok(())
	}
}

/// A published rendition config edited in place.
///
/// Dropping it publishes the edit as a dropped [`catalog::Guard`](crate::catalog::Guard) does: a
/// failed publish drops the catalog tracks, and a panic while it is held publishes nothing. Call
/// [`commit`](Self::commit) to get the error instead.
pub struct Guard<'a, R> {
	entry: &'a mut dyn Entry<R>,
	config: Option<R>,
	/// Whether the guard opened during an unwind, whose edit is whole and publishes as usual.
	unwinding: bool,
}

impl<R> Guard<'_, R> {
	/// Publish the edited config and return any error.
	pub fn commit(mut self) -> crate::Result<()> {
		let config = self.config.take().expect("config is present until commit");
		self.entry.replace(config)
	}
}

impl<R> std::ops::Deref for Guard<'_, R> {
	type Target = R;

	fn deref(&self) -> &Self::Target {
		self.config.as_ref().expect("config is present until commit")
	}
}

impl<R> std::ops::DerefMut for Guard<'_, R> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.config.as_mut().expect("config is present until commit")
	}
}

impl<R> Drop for Guard<'_, R> {
	fn drop(&mut self) {
		let Some(config) = self.config.take() else {
			return;
		};
		// A panic that began while the guard was held may have torn the edit: discard it, as the
		// catalog's own guard does.
		if std::thread::panicking() && !self.unwinding {
			return;
		}
		if let Err(err) = self.entry.replace_on_drop(config) {
			tracing::error!(%err, "refused a modified rendition on guard drop");
		}
	}
}
