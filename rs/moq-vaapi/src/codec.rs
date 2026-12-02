// Vendored from discord/cros-codecs (BSD-3-Clause): the H.264 DPB, and the H.265
// parser and DPB. kodecs-h264 parses and writes the H.264 syntax.
pub mod h264;
pub mod h265;
// Annex B NAL unit splitting for the H.265 parser, until k265 takes it over.
pub mod nalu;

/// A video coding format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
	/// H.264 (AVC).
	H264,
	/// H.265 (HEVC).
	H265,
}
