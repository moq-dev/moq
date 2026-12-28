//! Where the media task's output goes: the [`Player`](crate::Player)'s handles, or a
//! recorder in tests.
//!
//! This seam is what lets the task logic in `media.rs` run without a device or a codec.

use std::sync::Arc;

/// A rendition playing, and the decoder backend decoding it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Playing {
	/// The rendition, by its catalog name.
	pub rendition: String,
	/// The backend decoding it, such as `kodecs-h264`, `vaapi`, or `opus`.
	pub decoder: String,
}

/// What the media task tells whoever presents it.
#[derive(Clone)]
pub(crate) enum Event {
	/// The rendition whose pictures are reaching the screen.
	VideoReport(Option<Arc<moq_mux::report::Received>>),
	/// New media is queued; redraw.
	Wake,
	/// A publisher identity serves the path, read through this source.
	Online(Arc<moq_mux::Source>),
	/// The player waits for the next identity. A cut-short track can take it offline
	/// before the publisher finishes the catalog.
	Offline {
		finished: bool,
	},
	/// Why the identity that last played was cut short, or `None` while it wasn't.
	Failure(Option<String>),
	/// The newest catalog snapshot of the identity playing.
	Catalog(Box<moq_mux::catalog::hang::Catalog>),
	/// What a half plays, or `None` once it plays none.
	Rendition {
		kind: crate::playback::Kind,
		playing: Option<Playing>,
	},
	/// This player's slice of the connection's receive estimate changed.
	Grant(Option<moq_net::bandwidth::Rate>),
	/// The origin closed, so the broadcast can never come back. Present what is
	/// still queued, then stop.
	Ended,
	Failed(crate::Error),
	/// Audio resumed after a declared silence.
	Utterance(moq_audio::playout::Utterance),
	/// What a playout counted since the last one.
	Played(Played),
}

/// What the playouts gave up to stay live, added to the player's [`Stats`](crate::Stats).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Played {
	pub trimmed: std::time::Duration,
	pub skips: u64,
	pub underruns: u64,
	pub accelerated: std::time::Duration,
}

/// The presenter the media task wakes, the speaker it opens, and the decoders it opens.
pub(crate) trait Output: Clone + Send + Sync + 'static {
	/// An open speaker, closed once it and every sink from it are dropped. Every
	/// sink opened from one mixes on the same device stream.
	type Speaker: moq_audio::playout::Output + Clone;

	/// A video decoder.
	type Decoder: crate::video::Decoder + Send + 'static;

	/// Open the speaker.
	fn speaker(&self) -> impl Future<Output = anyhow::Result<Self::Speaker>> + Send;

	/// Wake the presenter if it is still running.
	fn send(&self, event: Event);

	/// Open a decoder for `config`, decoding what the presenter draws.
	fn decoder(
		&self,
		config: &hang::catalog::VideoConfig,
	) -> impl Future<Output = anyhow::Result<Self::Decoder>> + Send;
}

/// One stream of PCM on its way to the speaker.
pub(crate) type Sink<O> = <<O as Output>::Speaker as moq_audio::playout::Output>::Sink;
