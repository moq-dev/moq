//! Validated output renditions in ascending bitrate and size order.

/// One candidate output rendition: a target resolution (by short side) and bitrate.
///
/// The other side is derived from the source aspect ratio at runtime, and a rung is
/// filtered against the source (see [`Ladder::yields`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Rung {
	/// Output short side in pixels. Rounded down to even when it enters a [`Ladder`]
	/// (I420 chroma is 2x2).
	pub short_side: u32,

	/// The configured maximum in bits per second: the CBR target advertised in the
	/// derivative catalog.
	pub bitrate: moq_net::bandwidth::Rate,
}

impl Rung {
	/// A rung at `short_side` pixels and `bitrate` bits per second.
	pub fn new(short_side: u32, bitrate: moq_net::bandwidth::Rate) -> Self {
		Self { short_side, bitrate }
	}
}

/// The source and candidate outputs for one catalog snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Plan<'a> {
	/// The selected rendition's name in the source video catalog.
	pub source: &'a str,

	/// Outputs in ascending bitrate order, empty if no rung fits the source.
	pub rungs: Vec<ResolvedRung>,
}

/// A configured rung sized against the selected source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedRung {
	/// The ladder's configured short side in pixels.
	pub short_side: u32,

	/// Even coded dimensions in pixels, before display rotation.
	pub size: moq_video::Size,

	/// The configured maximum bitrate.
	pub bitrate: moq_net::bandwidth::Rate,
}

/// Why a set of rungs is not a ladder.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// A rung that encodes nothing: a size that rounds to zero pixels, or no
	/// bitrate to spend.
	#[error("rung {short_side}p at {} bps encodes nothing", .bitrate.as_bps())]
	Empty {
		/// The configured size, before rounding to even.
		short_side: u32,
		/// The configured maximum.
		bitrate: moq_net::bandwidth::Rate,
	},

	/// Two rungs claim the same maximum bitrate, so neither one is the lower of
	/// the pair.
	#[error("rungs {first}p and {second}p share a maximum of {} bps", .bitrate.as_bps())]
	DuplicateBitrate {
		/// The shared maximum.
		bitrate: moq_net::bandwidth::Rate,
		/// The shorter rung's size, in pixels.
		first: u32,
		/// The taller rung's size, in pixels.
		second: u32,
	},

	/// Resolution runs backwards against bitrate: a rung costs more than the one
	/// below it without being taller, so bitrate and picture disagree on which
	/// rendition is lower.
	#[error(
		"rung {short_side}p at {} bps does not rise above {below_short_side}p at {} bps",
		.bitrate.as_bps(),
		.below_bitrate.as_bps()
	)]
	Unordered {
		/// The more expensive rung's size, in pixels.
		short_side: u32,
		/// The more expensive rung's maximum.
		bitrate: moq_net::bandwidth::Rate,
		/// The cheaper rung's size, in pixels.
		below_short_side: u32,
		/// The cheaper rung's maximum.
		below_bitrate: moq_net::bandwidth::Rate,
	},
}

/// The output ladder, in canonical order: strictly ascending maximum bitrate,
/// and strictly ascending size with it.
///
/// Construction validates the order; [`Ladder::rungs`] exposes a read-only slice. The
/// rungs are still filtered against the source at runtime (nothing above it
/// survives), which drops rungs but never reorders them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ladder {
	// Ascending by bitrate, and by short side with it. Sizes are even.
	rungs: Vec<Rung>,
}

impl Ladder {
	/// Resolve `rungs` into a ladder, in any order.
	///
	/// Sizes round down to even, and the result is sorted by maximum bitrate.
	/// An ambiguous ladder is an [`Error`] rather than a guess: two rungs at the
	/// same maximum have no lower one, and a rung that costs more without being
	/// taller means bitrate and picture disagree about which rendition is lower.
	/// An empty ladder is fine; it just offers nothing.
	pub fn new(rungs: impl IntoIterator<Item = Rung>) -> Result<Self, Error> {
		let mut rungs: Vec<Rung> = rungs.into_iter().collect();
		for rung in &mut rungs {
			if rung.short_side < 2 || rung.bitrate.as_bps() == 0 {
				return Err(Error::Empty {
					short_side: rung.short_side,
					bitrate: rung.bitrate,
				});
			}
			// Normalize before checking uniqueness: odd sizes can share a track name.
			rung.short_side &= !1;
		}

		rungs.sort_by_key(|rung| (rung.bitrate, rung.short_side));

		for pair in rungs.windows(2) {
			let (below, rung) = (pair[0], pair[1]);
			if below.bitrate == rung.bitrate {
				return Err(Error::DuplicateBitrate {
					bitrate: rung.bitrate,
					first: below.short_side,
					second: rung.short_side,
				});
			}
			if rung.short_side <= below.short_side {
				return Err(Error::Unordered {
					short_side: rung.short_side,
					bitrate: rung.bitrate,
					below_short_side: below.short_side,
					below_bitrate: below.bitrate,
				});
			}
		}

		Ok(Self { rungs })
	}

	/// The rungs, lowest first: ascending maximum bitrate and ascending size.
	pub fn rungs(&self) -> &[Rung] {
		&self.rungs
	}

	/// Select a source and size the candidate outputs without subscribing or probing codecs.
	///
	/// Assumes a fresh transcode with [automatic deinterlacing](crate::Deinterlace::Auto)
	/// and a decoder for every supported codec. A running transcode can keep an earlier
	/// source, pick another if a decoder is unavailable, or omit rungs an encoder refuses.
	///
	/// Returns `None` if there is no supported local rendition or the selected one
	/// lacks dimensions or advertises an invalid frame rate. An omitted frame rate
	/// is fine. A usable source can yield zero rungs.
	/// Smaller rungs must undercut any advertised source bitrate. At equal resolution
	/// a rung must undercut a known bitrate or convert interlaced video to progressive.
	pub fn resolve<'a>(&self, video: &'a hang::catalog::Video) -> Option<Plan<'a>> {
		let (name, source, _) = crate::catalog::candidates(video).next()?;
		let rungs = crate::catalog::resolve_rungs(self, crate::Deinterlace::Auto, name, source).ok()?;
		Some(Plan {
			source: name,
			rungs: rungs
				.into_iter()
				.map(|rung| ResolvedRung {
					short_side: rung.short_side,
					size: rung.size,
					bitrate: rung.bitrate,
				})
				.collect(),
		})
	}

	/// The configured rungs in [the resolved plan](Self::resolve), lowest first.
	///
	/// Empty when no source is usable or no rung fits.
	pub fn yields(&self, video: &hang::catalog::Video) -> Vec<Rung> {
		let Some(plan) = self.resolve(video) else {
			return Vec::new();
		};
		plan.rungs
			.into_iter()
			.map(|rung| Rung::new(rung.short_side, rung.bitrate))
			.collect()
	}
}

impl Default for Ladder {
	/// The default ladder: 240p to 1080p, each rung capped at `moq_video`'s default cap for a
	/// 16:9 picture of its size at 30 fps H.264, filtered against the source at runtime.
	fn default() -> Self {
		Self::new([240, 360, 480, 720, 1080].map(|short_side| {
			let width = (short_side * 16 / 9) & !1;
			let config = moq_video::encode::Config::new(width, short_side, moq_video::FrameRate::new(30, 1).unwrap());
			Rung::new(short_side, config.resolved_bitrate())
		}))
		.expect("the default ladder is ordered")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sizes(ladder: &Ladder) -> Vec<u32> {
		ladder.rungs().iter().map(|rung| rung.short_side).collect()
	}

	/// The operator writes the ladder top-down (or in whatever order), and it
	/// still resolves to one canonical bottom-up ranking.
	#[test]
	fn custom_ladder_out_of_order() {
		let ladder = Ladder::new([
			Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
			Rung::new(240, moq_net::bandwidth::Rate::from_bps(350_000)),
			Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000)),
		])
		.unwrap();
		assert_eq!(sizes(&ladder), [240, 480, 720]);
		// The neighbour is the next rendition down, which is what the band
		// formula reads.
		assert_eq!(ladder.rungs()[1].bitrate.as_bps(), 1_200_000);
		assert_eq!(ladder.rungs()[0].bitrate.as_bps(), 350_000);
	}

	/// Two rungs at one maximum: neither is the lower, so there is no ladder.
	#[test]
	fn duplicate_ceiling_is_refused() {
		let err = Ladder::new([
			Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
			Rung::new(480, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		])
		.unwrap_err();
		assert_eq!(
			err,
			Error::DuplicateBitrate {
				bitrate: moq_net::bandwidth::Rate::from_bps(2_500_000),
				first: 480,
				second: 720,
			}
		);
	}

	/// Odd sizes round to even, so a ladder can collide on a size it never
	/// literally wrote. Silently dropping one rung would move its neighbour's
	/// "next lower rendition", so it is refused too.
	#[test]
	fn duplicate_size_is_refused() {
		let err = Ladder::new([
			Rung::new(721, moq_net::bandwidth::Rate::from_bps(2_500_000)),
			Rung::new(720, moq_net::bandwidth::Rate::from_bps(1_200_000)),
		])
		.unwrap_err();
		assert_eq!(
			err,
			Error::Unordered {
				short_side: 720,
				bitrate: moq_net::bandwidth::Rate::from_bps(2_500_000),
				below_short_side: 720,
				below_bitrate: moq_net::bandwidth::Rate::from_bps(1_200_000),
			}
		);
	}

	/// Paying more for a smaller picture: bitrate and resolution disagree about
	/// which rendition is lower, and guessing either one mis-ranks the ladder.
	#[test]
	fn resolution_inversion_is_refused() {
		let err = Ladder::new([
			Rung::new(1080, moq_net::bandwidth::Rate::from_bps(1_000_000)),
			Rung::new(360, moq_net::bandwidth::Rate::from_bps(3_000_000)),
		])
		.unwrap_err();
		assert_eq!(
			err,
			Error::Unordered {
				short_side: 360,
				bitrate: moq_net::bandwidth::Rate::from_bps(3_000_000),
				below_short_side: 1080,
				below_bitrate: moq_net::bandwidth::Rate::from_bps(1_000_000),
			}
		);
	}

	#[test]
	fn rung_without_a_rendition_is_refused() {
		assert_eq!(
			Ladder::new([Rung::new(1, moq_net::bandwidth::Rate::from_bps(350_000))]).unwrap_err(),
			Error::Empty {
				short_side: 1,
				bitrate: moq_net::bandwidth::Rate::from_bps(350_000)
			}
		);
		assert_eq!(
			Ladder::new([Rung::new(240, moq_net::bandwidth::Rate::from_bps(0))]).unwrap_err(),
			Error::Empty {
				short_side: 240,
				bitrate: moq_net::bandwidth::Rate::from_bps(0)
			}
		);
	}

	/// The default rungs are the formula's 16:9 caps at 30 fps, so the ladder and a camera
	/// encoder at the same size price a rendition alike.
	#[test]
	fn default_rungs_follow_the_cap_formula() {
		let rungs: Vec<(u32, u64)> = Ladder::default()
			.rungs()
			.iter()
			.map(|rung| (rung.short_side, rung.bitrate.as_bps() / 10_000))
			.collect();
		assert_eq!(rungs, [(240, 68), (360, 142), (480, 227), (720, 397), (1080, 596)]);
	}

	#[test]
	fn empty_ladder_is_allowed() {
		assert!(Ladder::new([]).unwrap().rungs().is_empty());
	}
}
