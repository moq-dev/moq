//! Metadata subscriptions: a track's group and frame progress without its payload.
//!
//! A metadata subscription is a subscription of its own beside any payload subscription to
//! the same track, with its mode fixed for its life. [`broadcast::Consumer::meta`] reads each
//! frame's timestamp and exact plain length, and [`broadcast::Consumer::timestamps`] its timestamp
//! alone. Lite-07 carries both and lite-08 only timestamps. Where the upstream cannot supply the
//! requested metadata, the reader shares the payload copy and drops its bytes.
//!
//! A reader that wants the payload after all opens a payload subscription from the group it
//! reached and skips to its first missing frame ([`group::Consumer::skip_to`]): nothing changes
//! mode in place.

use std::ops::Deref;
use std::task::{Poll, ready};

use crate::{Result, broadcast, frame, group, track};

/// What a metadata copy can supply. A size-bearing reader cannot use a copy
/// that carries only timestamps, even when both readers share a relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Format {
	Sizes,
	Times,
}

/// One metadata frame. An absent size means the publisher sent only its timestamp.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Frame {
	/// The frame timestamp in the track's timescale.
	pub timestamp: crate::Timestamp,
	/// The exact plain byte length when available. An empty payload has size `Some(0)`.
	pub size: Option<u64>,
}

/// A lazy handle to a track's metadata, from [`broadcast::Consumer::meta`] or
/// [`broadcast::Consumer::timestamps`].
///
/// Like [`track::Consumer`], holding it requests nothing: only a [`Self::subscribe`] made from
/// it is demand.
#[derive(Clone)]
pub struct Consumer {
	inner: track::Consumer,
	format: Format,
}

impl Consumer {
	/// Read `inner`, which must be the copy a reader of `format` takes.
	pub(super) fn new(inner: track::Consumer, format: Format) -> Self {
		Self { inner, format }
	}

	/// The track name this handle is bound to.
	pub fn name(&self) -> &str {
		self.inner.name()
	}

	/// Clear the stats scope for internal reads, as [`track::Consumer::unmetered`] does.
	pub fn unmetered(self) -> Self {
		Self::new(self.inner.unmetered(), self.format)
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.inner.broadcast()
	}

	/// Open a live metadata subscription, delivering the groups `subscription` covers as
	/// [`track::Consumer::subscribe`] does, each frame as its header alone.
	pub fn subscribe(&self, subscription: impl Into<Option<track::Subscription>>) -> kio::Pending<Subscribing> {
		kio::Pending::new(Subscribing {
			inner: self.inner.subscribe(subscription).into_inner(),
			format: self.format,
		})
	}
}

/// The pollable state of a [`Consumer::subscribe`]; awaited via the [`kio::Pending`] wrapper.
pub struct Subscribing {
	inner: track::Subscribing,
	format: Format,
}

impl Subscribing {
	/// Poll until the publisher confirms the subscription, yielding the [`Subscriber`].
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Subscriber>> {
		let inner = ready!(self.inner.poll_ok(waiter))?;
		Poll::Ready(Ok(Subscriber {
			inner,
			format: self.format,
		}))
	}

	/// Change the subscription preferences before (or after) it resolves; see
	/// [`track::Subscribing::update`].
	pub fn update(&mut self, subscription: track::Subscription) -> Result<()> {
		self.inner.update(subscription)
	}
}

impl kio::Task for Subscribing {
	type Output = Result<Subscriber>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// A live metadata subscription: [`track::Subscriber`] whose groups hold headers alone.
pub struct Subscriber {
	inner: track::Subscriber,
	format: Format,
}

impl Subscriber {
	/// The track's [`track::Info`], resolved when the subscription was established.
	pub fn info(&self) -> &track::Info {
		self.inner.info()
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.inner.name()
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.inner.broadcast()
	}

	/// Create a handle for updating this subscriber's delivery preferences.
	pub fn control(&self) -> track::Control {
		self.inner.control()
	}

	/// Receive the next group, as [`track::Subscriber::poll_recv_group`] does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Group>>> {
		let group = ready!(self.inner.poll_recv_group(waiter))?;
		Poll::Ready(Ok(group.map(|group| Group::new(group, self.format))))
	}

	/// The track's declared end, as [`track::Subscriber::poll_finished`] reports it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<track::Position>> {
		self.inner.poll_finished(waiter)
	}

	/// Replace this subscriber's delivery preferences; see [`track::Subscriber::update`].
	pub fn update(&mut self, subscription: track::Subscription) -> Result<()> {
		self.inner.update(subscription)
	}

	/// Read this track's groups in key order instead of arrival order, as
	/// [`track::Subscriber::ordered`] does.
	pub fn ordered(self) -> Ordered {
		Ordered {
			inner: self.inner.ordered(),
			format: self.format,
		}
	}
}

/// A metadata [`Subscriber`] that reads groups in key order: [`track::Ordered`] whose groups
/// hold headers alone.
pub struct Ordered {
	inner: track::Ordered,
	format: Format,
}

/// What [`Ordered::poll_next_item`] returns next, as [`track::Item`] does.
#[non_exhaustive]
pub enum Item {
	/// A group, with a higher key than any group returned before.
	Group(Group),
	/// Groups this reader gave up on, which it will not return; see [`track::Item::Gap`].
	#[non_exhaustive]
	Gap {
		/// The keys given up, as group starts.
		range: std::ops::Range<u64>,
		/// Why: what a read of those groups would have ended with.
		error: crate::Error,
		/// When the latest of those groups landed here, if one did and is still cached.
		landed: Option<crate::clock::Instant>,
	},
}

impl Ordered {
	/// The next group in key order, passing over gaps as [`track::Ordered::poll_next_group`] does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Group>>> {
		let group = ready!(self.inner.poll_next_group(waiter))?;
		Poll::Ready(Ok(group.map(|group| Group::new(group, self.format))))
	}

	/// Whether the publisher declared this entire range skipped, as [`track::Ordered::is_skipped`] reports.
	pub fn is_skipped(&self, groups: std::ops::Range<u64>) -> bool {
		self.inner.is_skipped(groups)
	}

	/// The next declared skip, independent of group and gap reads. See [`track::Ordered::poll_next_skip`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_skip(&mut self, waiter: &kio::Waiter) -> Poll<Option<std::ops::Range<u64>>> {
		self.inner.poll_next_skip(waiter)
	}

	/// The track's [`track::Info`], resolved when the subscription was established.
	pub fn info(&self) -> &track::Info {
		self.inner.info()
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.inner.name()
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.inner.broadcast()
	}

	/// Create a handle for updating this subscriber's delivery preferences.
	pub fn control(&self) -> track::Control {
		self.inner.control()
	}

	/// The next group with a higher key than any previously returned, or a gap this reader
	/// gave up on, as [`track::Ordered::poll_next_item`] returns them.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>>> {
		let item = ready!(self.inner.poll_next_item(waiter))?;
		Poll::Ready(Ok(item.map(|item| match item {
			track::Item::Group(group) => Item::Group(Group::new(group, self.format)),
			track::Item::Gap { range, error, landed } => Item::Gap { range, error, landed },
		})))
	}

	/// The track's declared end, as [`track::Ordered::poll_finished`] reports it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<track::Position>> {
		self.inner.poll_finished(waiter)
	}

	/// Replace this subscriber's delivery preferences; see [`track::Ordered::update`].
	pub fn update(&mut self, subscription: track::Subscription) -> Result<()> {
		self.inner.update(subscription)
	}
}

/// One group of a metadata subscription, read header by header.
///
/// Dereferences to its [`group::Info`] for the group's start.
#[derive(Clone)]
pub struct Group {
	inner: group::Consumer,
	format: Format,
	// A route may close without GROUP_END while this reader still has unread headers.
	finishing: Option<Box<group::Consumer>>,
}

impl Deref for Group {
	type Target = group::Info;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl Group {
	fn new(inner: group::Consumer, format: Format) -> Self {
		// Stored slices carry each frame's plain size beside them, so a header read neither
		// waits for nor inflates a compressed frame.
		Self {
			inner: inner.compressed(),
			format,
			finishing: None,
		}
	}

	/// The index of the next frame this reader returns.
	pub fn index(&self) -> u64 {
		self.inner.index()
	}

	/// The group's declared end in its track's timescale, if it finished with one.
	pub fn end(&self) -> Option<u64> {
		self.inner.end().or_else(|| self.finishing.as_ref()?.end())
	}

	/// This reader's next frame index once the group ends, without consuming any headers.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		if self.finishing.is_none() && (!self.inner.resumes() || self.inner.end().is_some()) {
			return self.inner.poll_finished(waiter);
		}
		// Judge a short close at the end of the buffered prefix, like a header read.
		// Keep the route alive across polls without advancing the caller's cursor.
		let reader = self.finishing.get_or_insert_with(|| Box::new(self.inner.clone()));
		loop {
			let at = ready!(reader.poll_finished(waiter))?;
			let frames = reader.frame_count() as u64;
			if reader.end().is_some() || at >= frames {
				return Poll::Ready(Ok(self.inner.index()));
			}
			reader.skip_to(frames);
		}
	}

	/// The next frame's timing and its plain size when available, or `None` at the group end.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Frame>>> {
		self.inner.poll_next_header(waiter).map_ok(|header| {
			header.map(|header| Frame {
				size: self
					.inner
					.has_sizes()
					.then_some(header.inflated.unwrap_or(header.info.size)),
				timestamp: header.info.timestamp,
			})
		})
	}

	/// The next frame's timestamp and exact plain size, or `None` at the group end.
	/// A group from [`broadcast::Consumer::timestamps`] returns
	/// [`crate::StreamError::NotSupported`], as its publisher may not know sizes: read it with
	/// [`Self::poll_next_frame`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_header(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Info>>> {
		const UNSIZED: crate::Error = crate::Error::Stream(crate::StreamError::NotSupported);
		// Refused whatever this copy holds, so a reader never works on one peer's version alone.
		if self.format == Format::Times {
			return Poll::Ready(Err(UNSIZED));
		}
		let Some(frame) = ready!(self.poll_next_frame(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		Poll::Ready(Ok(Some(frame::Info {
			timestamp: frame.timestamp,
			size: frame.size.ok_or(UNSIZED)?,
		})))
	}
}

impl std::fmt::Debug for Group {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Group").field("start", &self.start).finish()
	}
}
