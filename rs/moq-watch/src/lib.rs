//! Native synced playback of a Media over QUIC broadcast.
//!
//! The Rust counterpart of `@moq/watch`'s `Player`. A [`Player`] follows a broadcast
//! path on an origin across the publisher identities that serve it, reads each one's
//! catalog, picks a video and an audio rendition (shaped like the viewport, within
//! the connection's receive estimate, and as [`Config::select`] allows), and plays
//! them on one shared clock (`moq_mux::sync`), as `doc/concept/audio-jitter/SPEC.md`
//! describes. Video is retained encoded, GOP by GOP, decoded just ahead of when it
//! is due, and handed out as [`moq_video::Frame`]s through [`video::Frames`]. Audio
//! plays through [`moq_audio::playout`] into a speaker (with the `speaker` feature)
//! or into PCM the caller pulls ([`audio::Pcm`]).
//!
//! Everything is a handle: the player reports its [`Status`], catalog, and [`Stats`]
//! for the caller to read or wait on, and takes pause, mute, volume, and viewport
//! changes while it plays. Nothing here needs a window or an audio device, so a
//! headless consumer (a recorder, a test, a mobile binding) uses the same API.
//!
//! [`Player::new`] returns the handle beside the [`Driver`] that does the work, which the
//! caller spawns on its runtime or polls as one of its own tasks.
//!
//! `moq-video` includes a pure-Rust H.264 decoder. Enable `mediacodec`, `nvidia`, `v4l2`, or
//! `vaapi` for hardware decoding, `openh264` for faster software H.264, or `vpx` for VP8/VP9.
//! Speaker output requires `speaker`. If no decoder can play a rendition, the player reports
//! why through [`Status::Failed`].
//!
//! ```no_run
//! # async fn example(origin: moq_net::origin::Consumer) -> anyhow::Result<()> {
//! let path = moq_net::Path::new("room/alice")?;
//! let config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(Default::default()));
//! let (player, driver) = moq_watch::Player::new(origin, path, config)?;
//! tokio::spawn(driver.run());
//! let mut frames = player.frames();
//! let mut pcm = player.pcm().expect("the config pulls PCM");
//! loop {
//!     tokio::select! {
//!         Some(frame) = frames.next() => println!("picture at {:?}", frame.timestamp),
//!         Some(block) = pcm.read() => println!("audio at sample {}", block.position),
//!         else => break,
//!     }
//! }
//! # Ok(())
//! # }
//! ```

#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

mod buffer;
mod error;
mod media;
mod output;
mod playback;
mod player;
mod select;
mod timeline;

pub mod audio;
pub mod video;

#[cfg(test)]
mod fake;

pub use error::Error;
pub use output::Playing;
pub use player::{Config, Delay, Driver, Online, Player, Stats, Status};
