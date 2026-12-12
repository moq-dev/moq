//! Where the media task's output goes: the window and the speaker in `moq play`,
//! a recorder in tests.
//!
//! This seam is what lets the task logic in `media.rs` run without a device.

use super::window::Event;

/// The window the media task wakes, and the speaker it opens.
pub(super) trait Output: Clone + Send + Sync + 'static {
	/// An open speaker, closed once it and every sink from it are dropped. Every
	/// sink opened from one mixes on the same device stream.
	type Speaker: moq_audio::playout::Output + Clone;

	/// Open the speaker.
	fn speaker(&self) -> impl Future<Output = anyhow::Result<Self::Speaker>> + Send;

	/// Tell the window something changed. Dropped if the window is gone.
	fn send(&self, event: Event);

	/// What to decode video as for the window's renderer, once its device is open.
	fn render(&self) -> impl Future<Output = moq_video::Output> + Send;
}

/// One stream of PCM on its way to the speaker.
pub(super) type Sink<O> = <<O as Output>::Speaker as moq_audio::playout::Output>::Sink;
