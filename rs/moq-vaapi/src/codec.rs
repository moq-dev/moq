// Vendored from discord/cros-codecs (BSD-3-Clause): the H.264 and H.265 DPBs.
// kodecs-h264 parses and writes the H.264 syntax, and kodecs-h265 parses the H.265 syntax.
pub mod h264;
pub mod h265;

/// A video coding format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
	/// H.264 (AVC).
	H264,
	/// H.265 (HEVC).
	H265,
}
