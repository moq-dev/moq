use std::num::NonZeroU32;

use crate::Error;

/// Speaker meaning and interleaving order for PCM channels.
///
/// Named layouts interleave in the SMPTE/WAVE order (front left, front right,
/// center, LFE, back left, back right, back center, side left, side right),
/// keeping only the speakers the layout has. Every decoder reorders its codec's
/// native order into this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Layout {
	/// One center channel.
	Mono,
	/// Left then right channels.
	#[default]
	Stereo,
	/// Channels with no declared speaker positions, in source order.
	///
	/// Passes through unchanged but can't be remixed into another layout.
	Discrete(NonZeroU32),
	/// 2.1: left, right, LFE.
	TwoPointOne,
	/// 3.0: left, right, center.
	ThreePointZero,
	/// Quad: left, right, back left, back right.
	Quad,
	/// 4.0: left, right, center, back center.
	FourPointZero,
	/// 5.0: left, right, center, side left, side right.
	FivePointZero,
	/// 5.1: left, right, center, LFE, side left, side right.
	FivePointOne,
	/// 6.1: left, right, center, LFE, back center, side left, side right.
	SixPointOne,
	/// 7.1: left, right, center, LFE, back left, back right, side left, side right.
	SevenPointOne,
}

/// One speaker position, declared in the canonical interleaving order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Speaker {
	FrontLeft,
	FrontRight,
	FrontCenter,
	Lfe,
	BackLeft,
	BackRight,
	BackCenter,
	SideLeft,
	SideRight,
}

impl Layout {
	/// The default layout for a channel count, by the WAVE convention: 1 is mono,
	/// 2 stereo, 3 2.1, 4 quad, 5 5.0, 6 5.1, 7 6.1, and 8 7.1.
	///
	/// Any other count is [`Discrete`](Self::Discrete), since there is no
	/// convention to take speaker positions from.
	pub fn from_channels(channels: u32) -> Result<Self, Error> {
		let Some(count) = NonZeroU32::new(channels) else {
			return Err(Error::Unsupported(
				"audio layout must contain at least one channel".into(),
			));
		};
		Ok(match channels {
			1 => Self::Mono,
			2 => Self::Stereo,
			3 => Self::TwoPointOne,
			4 => Self::Quad,
			5 => Self::FivePointZero,
			6 => Self::FivePointOne,
			7 => Self::SixPointOne,
			8 => Self::SevenPointOne,
			_ => Self::Discrete(count),
		})
	}

	/// The layout a WAVE channel mask names for `channels` interleaved channels,
	/// as Windows reports a decoder's output.
	///
	/// The mask's speakers interleave in ascending bit order, the order every named
	/// layout uses, so naming the layout is the whole mapping. A 5.0 or 5.1 mask
	/// may put its surround pair at the back rather than the sides (AAC's
	/// channelConfiguration 6 decodes that way): the same channels in the same
	/// order, so it names the side layout. A mask naming no layout here, or
	/// disagreeing with the count, is [`Discrete`](Self::Discrete).
	#[cfg(any(target_os = "windows", test))]
	pub(crate) fn from_wave_mask(mask: u32, channels: u32) -> Result<Self, Error> {
		use Speaker::*;

		// The WAVE channel-mask bits from SPEAKER_FRONT_LEFT on, in bit order.
		const BITS: [Option<Speaker>; 11] = [
			Some(FrontLeft),
			Some(FrontRight),
			Some(FrontCenter),
			Some(Lfe),
			Some(BackLeft),
			Some(BackRight),
			None, // front left of center
			None, // front right of center
			Some(BackCenter),
			Some(SideLeft),
			Some(SideRight),
		];
		const NAMED: [Layout; 10] = [
			Layout::Mono,
			Layout::Stereo,
			Layout::TwoPointOne,
			Layout::ThreePointZero,
			Layout::Quad,
			Layout::FourPointZero,
			Layout::FivePointZero,
			Layout::FivePointOne,
			Layout::SixPointOne,
			Layout::SevenPointOne,
		];

		let Some(count) = NonZeroU32::new(channels) else {
			// Refused with the same error as any other empty layout.
			return Self::from_channels(channels);
		};
		let discrete = Self::Discrete(count);
		if mask.count_ones() != channels || mask >> BITS.len() != 0 {
			return Ok(discrete);
		}
		let Some(speakers) = (0..BITS.len())
			.filter(|bit| mask & (1 << bit) != 0)
			.map(|bit| BITS[bit])
			.collect::<Option<Vec<_>>>()
		else {
			return Ok(discrete);
		};
		let sides: Vec<Speaker> = speakers
			.iter()
			.map(|&speaker| match speaker {
				BackLeft if !speakers.contains(&SideLeft) => SideLeft,
				BackRight if !speakers.contains(&SideRight) => SideRight,
				speaker => speaker,
			})
			.collect();

		// Equal lists keep the order too, so the alias never reorders a channel.
		let find = |wanted: &[Speaker]| NAMED.into_iter().find(|layout| layout.speakers() == Some(wanted));
		Ok(find(&speakers).or_else(|| find(&sides)).unwrap_or(discrete))
	}

	/// Number of interleaved channels in this layout.
	pub fn channels(self) -> u32 {
		match self {
			Self::Discrete(channels) => channels.get(),
			layout => layout.speakers().map_or(0, <[_]>::len) as u32,
		}
	}

	/// The speaker each channel feeds, in interleaved order, or `None` for a
	/// discrete layout.
	pub(crate) fn speakers(self) -> Option<&'static [Speaker]> {
		use Speaker::*;

		Some(match self {
			Self::Mono => &[FrontCenter],
			Self::Stereo => &[FrontLeft, FrontRight],
			Self::Discrete(_) => return None,
			Self::TwoPointOne => &[FrontLeft, FrontRight, Lfe],
			Self::ThreePointZero => &[FrontLeft, FrontRight, FrontCenter],
			Self::Quad => &[FrontLeft, FrontRight, BackLeft, BackRight],
			Self::FourPointZero => &[FrontLeft, FrontRight, FrontCenter, BackCenter],
			Self::FivePointZero => &[FrontLeft, FrontRight, FrontCenter, SideLeft, SideRight],
			Self::FivePointOne => &[FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight],
			Self::SixPointOne => &[FrontLeft, FrontRight, FrontCenter, Lfe, BackCenter, SideLeft, SideRight],
			Self::SevenPointOne => &[
				FrontLeft,
				FrontRight,
				FrontCenter,
				Lfe,
				BackLeft,
				BackRight,
				SideLeft,
				SideRight,
			],
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn counts_map_to_the_wave_defaults() {
		let expected = [
			Layout::Mono,
			Layout::Stereo,
			Layout::TwoPointOne,
			Layout::Quad,
			Layout::FivePointZero,
			Layout::FivePointOne,
			Layout::SixPointOne,
			Layout::SevenPointOne,
		];
		for (count, layout) in (1..).zip(expected) {
			assert_eq!(Layout::from_channels(count).unwrap(), layout);
			assert_eq!(layout.channels(), count);
		}

		assert_eq!(
			Layout::from_channels(9).unwrap(),
			Layout::Discrete(9.try_into().unwrap())
		);
		assert!(Layout::from_channels(0).is_err());
	}

	#[test]
	fn wave_masks_name_their_layouts() {
		for (mask, channels, layout) in [
			(0x4, 1, Layout::Mono),
			(0x3, 2, Layout::Stereo),
			(0xB, 3, Layout::TwoPointOne),
			(0x33, 4, Layout::Quad),
			(0x107, 4, Layout::FourPointZero),
			(0x607, 5, Layout::FivePointZero),
			// 5.0 and 5.1 with the surround pair at the back.
			(0x37, 5, Layout::FivePointZero),
			(0x3F, 6, Layout::FivePointOne),
			(0x60F, 6, Layout::FivePointOne),
			(0x70F, 7, Layout::SixPointOne),
			(0x63F, 8, Layout::SevenPointOne),
		] {
			assert_eq!(Layout::from_wave_mask(mask, channels).unwrap(), layout, "{mask:#x}");
		}

		let discrete = |channels: u32| Layout::Discrete(channels.try_into().unwrap());
		// Front left and right of center have no speaker here.
		assert_eq!(Layout::from_wave_mask(0xFF, 8).unwrap(), discrete(8));
		// A count the mask disagrees with.
		assert_eq!(Layout::from_wave_mask(0x3, 3).unwrap(), discrete(3));
		// Speakers no layout names, and back corners with a back center, which the
		// side alias would reorder.
		assert_eq!(Layout::from_wave_mask(0x603, 4).unwrap(), discrete(4));
		assert_eq!(Layout::from_wave_mask(0x13F, 7).unwrap(), discrete(7));
		assert!(Layout::from_wave_mask(0, 0).is_err());
	}

	/// Canonical order is the WAVE bit order, so every layout's speakers must
	/// ascend through [`Speaker`]'s declaration order without repeating.
	#[test]
	fn speakers_follow_the_canonical_order() {
		let layouts = [
			Layout::Mono,
			Layout::Stereo,
			Layout::TwoPointOne,
			Layout::ThreePointZero,
			Layout::Quad,
			Layout::FourPointZero,
			Layout::FivePointZero,
			Layout::FivePointOne,
			Layout::SixPointOne,
			Layout::SevenPointOne,
		];
		for layout in layouts {
			let speakers = layout.speakers().unwrap();
			assert!(
				speakers.windows(2).all(|pair| (pair[0] as u8) < (pair[1] as u8)),
				"{layout:?} is out of order"
			);
		}
	}
}
