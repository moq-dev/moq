//! Validated output renditions in ascending bitrate and size order.

/// One candidate output rendition: a target resolution (by short side) and bitrate,
/// optionally in another codec or at a capped frame rate.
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

	/// The output codec, or `None` for the default, H.264. Fallback eligibility is configured
	/// explicitly on [`crate::Config::codec_fallback`].
	pub codec: Option<moq_video::encode::Codec>,

	/// The highest frame rate to encode, or `None` for the source's own.
	///
	/// A faster source is divided by the smallest whole number that brings it within
	/// the cap (60 to 30 fps, 50 to 25 fps): the rung encodes one in that many source
	/// pictures, each at its source timestamp. Each group opens on its keyframe, then keeps
	/// every n-th picture in step with the source frame grid, placed by its distance from the
	/// first picture the rung encoded, the keyframe standing in for the next grid picture when
	/// it falls between two, so the rate holds across groups that span at least that many
	/// pictures. A shorter group still keeps its keyframe, and so runs above the cap, so the
	/// rung is left out when the source's longest group on any track (`sync.interval`) is
	/// shorter. Shorter video groups under a longer interval, such as one audio sets, still run
	/// above it. Pictures are counted, not timed, so a source
	/// delivering below its advertised rate is divided again. The rung is left out while the
	/// source advertises no frame rate, or zero, and a serving one retires as soon as the
	/// source's rate or groups stop giving the rate it advertises.
	pub max_framerate: Option<moq_video::FrameRate>,
}

impl Rung {
	/// A rung at `short_side` pixels and `bitrate` bits per second, in H.264 at the
	/// source's frame rate.
	pub fn new(short_side: u32, bitrate: moq_net::bandwidth::Rate) -> Self {
		Self {
			short_side,
			bitrate,
			codec: None,
			max_framerate: None,
		}
	}

	/// The codec this rung encodes.
	pub(crate) fn output_codec(&self) -> moq_video::encode::Codec {
		self.codec.unwrap_or_default()
	}
}

/// Source filtering policy for [`Ladder::resolve`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolveOptions {
	/// Exempt other codecs from the bitrate rules, as in [`crate::Config::codec_fallback`].
	/// Disabled by default.
	pub codec_fallback: bool,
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

	/// Even coded dimensions in pixels, before display rotation. An AV1 encoder can settle a few
	/// pixels below them, at a size its GPU codes; the catalog carries what it coded.
	pub size: moq_video::Size,

	/// The maximum bitrate: the configured one, or less to stay below the source's.
	pub bitrate: moq_net::bandwidth::Rate,

	/// The codec it encodes.
	pub codec: moq_video::encode::Codec,

	/// The frame rate it encodes: the source's, divided down to the rung's
	/// [maximum](Rung::max_framerate). `None` when the source advertises none.
	pub framerate: Option<moq_video::FrameRate>,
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

	/// Two rungs in one codec claim the same maximum bitrate, so neither one is the
	/// lower of the pair.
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
	/// below it in its codec without being taller, so bitrate and picture disagree on
	/// which rendition is lower.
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

/// The output ladder, in canonical order: ascending maximum bitrate. Within each
/// codec the bitrates are distinct and the sizes rise strictly with them.
///
/// Construction validates the order; [`Ladder::rungs`] exposes a read-only slice. The
/// rungs are still filtered against the source at runtime (nothing above it
/// survives), which drops rungs but never reorders them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ladder {
	// Ascending by bitrate, then short side, then codec. Sizes are even.
	rungs: Vec<Rung>,
}

impl Ladder {
	/// Resolve `rungs` into a ladder, in any order.
	///
	/// Sizes round down to even, and the result is sorted by maximum bitrate.
	/// Each codec is ranked on its own, since a player compares renditions only
	/// within the codecs it decodes. An ambiguous ladder is an [`Error`] rather
	/// than a guess: two rungs in one codec at the same maximum have no lower one,
	/// and a rung that costs more without being taller than the one below it in
	/// its codec means bitrate and picture disagree about which rendition is lower.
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

		// The codec breaks ties across codecs, so any input order gives one ladder.
		rungs.sort_by_key(|rung| (rung.bitrate, rung.short_side, rung.output_codec().as_str()));

		for (index, rung) in rungs.iter().enumerate() {
			let Some(below) = rungs[..index]
				.iter()
				.rev()
				.find(|below| below.output_codec() == rung.output_codec())
			else {
				continue;
			};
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

	/// The rungs, lowest first: ascending maximum bitrate, and ascending size within each codec.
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
	/// is fine, except to a rung with a [maximum](Rung::max_framerate), which is left
	/// out. A usable source can yield zero rungs. The catalog's `sync.interval` isn't part of
	/// `video`, so a capped rung that a transcode leaves out for groups too short to meet its
	/// cap still appears here.
	///
	/// When a smaller rung is configured at or above a known source bitrate, all of them are
	/// scaled down by one factor to stay below it, in order, and those left under 32 kb/s are
	/// dropped. At equal resolution a rung must undercut a known source bitrate or convert
	/// interlaced video to progressive. Neither rule applies to a
	/// [codec fallback](ResolveOptions::codec_fallback).
	pub fn resolve<'a>(&self, video: &'a hang::catalog::Video, options: &ResolveOptions) -> Option<Plan<'a>> {
		let (name, rungs) = self.plan(video, options)?;
		Some(Plan {
			source: name,
			rungs: rungs
				.into_iter()
				.map(|(_, rung)| ResolvedRung {
					short_side: rung.short_side,
					size: rung.size,
					bitrate: rung.bitrate,
					codec: rung.codec,
					framerate: rung.framerate,
				})
				.collect(),
		})
	}

	/// The configured rungs in [the default plan](Self::resolve), lowest first, without codec fallback.
	///
	/// Each carries its configured bitrate, which the plan lowers under a cheaper source.
	///
	/// Empty when no source is usable or no rung fits.
	pub fn yields(&self, video: &hang::catalog::Video) -> Vec<Rung> {
		let Some((_, rungs)) = self.plan(video, &ResolveOptions::default()) else {
			return Vec::new();
		};
		rungs.into_iter().map(|(rung, _)| *rung).collect()
	}

	/// The source a fresh transcode would pick, and each rung resolved against it beside the
	/// configured rung it came from.
	fn plan<'a>(
		&self,
		video: &'a hang::catalog::Video,
		options: &ResolveOptions,
	) -> Option<(&'a str, Vec<(&Rung, crate::catalog::Resolved)>)> {
		let (name, source, _) = crate::catalog::candidates(video).next()?;
		let rungs = crate::catalog::resolve_configured(
			self,
			crate::Deinterlace::Auto,
			options.codec_fallback,
			name,
			source,
			&std::collections::HashMap::new(),
		)
		.ok()?
		.into_iter()
		.filter_map(|(configured, rung)| Some((configured, rung.ok()?)))
		.collect();
		Some((name, rungs))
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
mod test;
