//! # hang: WebCodecs compatible media encoding for MoQ
//!
//! Media-specific library built on [moq_net] for streaming audio and video with WebCodecs.
//!
//! Each `hang` broadcast consists of:
//!
//! - **Catalog**: A JSON track containing codec info and track metadata, updated live as tracks change.
//! - **Tracks**: Audio or video, supporting one or more renditions.
//! - **Thumbnails**: Optional still images, read on demand with [thumbnail::Consumer].
//!
//! **0.22.x**. Install with `cargo add hang --features async` for `.await` on catalog
//! and thumbnail reads. The feature is off by default.
//!
//! `hang` describes the renditions and how each frame carries encoded media.
//! Use [moq-mux](https://docs.rs/moq-mux) to import or export media files and streams.
//! You can read a catalog without a muxer or decoder.
//!
//! ```
//! let catalog: hang::Catalog = r#"{"sync":{"interval":1000}}"#.parse()?;
//! assert_eq!(catalog.sync.interval, Some(std::time::Duration::from_secs(1)));
//! # Ok::<(), hang::Error>(())
//! ```

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

mod error;
mod snapshot;

/// Publisher media and transport snapshots.
pub mod stats;

/// Solicited viewer feedback and echo broadcast names, replaced by `hang::feedback` in 0.23.0.
pub mod echo;

/// Client health graded from two consecutive stats or feedback reports.
pub mod health;

/// The catalog is used to describe the available media tracks and codecs.
pub mod catalog;

/// The container is the contents of each media track.
pub mod container;

/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;

/// Reading a broadcast's thumbnail stills, live or from its history.
pub mod thumbnail;

pub use catalog::Catalog;
pub use error::*;
