//! Catalog stream trait.
//!
//! [`Stream`] yields a sequence of [`Catalog<E>`](super::hang::Catalog) snapshots, each with the
//! timestamp it takes effect at. Both the
//! raw [`Consumer`](super::Consumer) and the rendition-selecting
//! [`Select`](super::Select) wrapper implement it, so exporters can be written
//! against the trait and the caller picks the selection policy.
//!
//! The yielded catalog carries the application extension `E` (defaulting to
//! `()` for media-only catalogs) via the [`Ext`](Stream::Ext) associated type,
//! so an exporter that only touches `video`/`audio` works for any extension.

use std::task::Poll;

use super::Select;
use super::hang::{Catalog, CatalogExt};

/// A stream of catalog snapshots.
///
/// `poll_next` returns the next snapshot (a full catalog, not a delta) with the timestamp it takes
/// effect at, or `None` once the underlying track has ended. Late snapshots supersede
/// earlier ones, so an implementation may drop intermediate snapshots.
///
/// Stream types are required to be `Send + 'static` so they can be moved
/// across threads and held inside exporters without per-call bounds.
pub trait Stream: Send + 'static {
	/// The application extension carried by the yielded catalog (`()` for media-only).
	type Ext: CatalogExt;

	/// Poll for the next catalog snapshot and the timestamp it takes effect at on the broadcast's
	/// media timeline, or `None` once the stream ends. A scale-less catalog track has no timeline:
	/// there the timestamp is the group key (see [`moq_json::Timed`]), so apply it on arrival.
	#[expect(clippy::type_complexity, reason = "the same shape every catalog consumer returns")]
	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<Self::Ext>>>>>;

	/// Wait until every snapshot already published was yielded, so the next one is still to come, or
	/// the stream ended. Drive it beside [`Self::poll_next`], which alone moves the stream on.
	///
	/// Ready at once by default, for a stream that doesn't replay history.
	fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let _ = waiter;
		Poll::Ready(())
	}

	/// Wait for the next snapshot.
	#[cfg(feature = "async")]
	fn next(
		&mut self,
	) -> impl std::future::Future<Output = crate::Result<Option<moq_json::Timed<Catalog<Self::Ext>>>>> + Send
	where
		Self: Sized,
	{
		async move { kio::wait(|waiter| self.poll_next(waiter)).await }
	}

	/// Wrap this stream in a [`Select`] that drops every rendition `selection`
	/// doesn't keep.
	fn select(self, selection: crate::select::Broadcast) -> Select<Self>
	where
		Self: Sized,
	{
		Select::new(self, selection)
	}
}

/// A boxed stream forwards to the stream it holds, so `Box<dyn Stream<Ext = E>>` is a stream.
impl<S: Stream + ?Sized> Stream for Box<S> {
	type Ext = S::Ext;

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<Self::Ext>>>>> {
		(**self).poll_next(waiter)
	}

	fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		(**self).poll_caught_up(waiter)
	}
}
