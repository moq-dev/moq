//! FLV wire values, restated so a fixture never agrees with the muxer by construction.

/// FLV tag type: audio.
pub(crate) const TAG_AUDIO: u8 = 8;
/// FLV tag type: video.
pub(crate) const TAG_VIDEO: u8 = 9;
/// FLV tag type: script data (`onMetaData`, etc.).
pub(crate) const TAG_SCRIPT: u8 = 18;
/// Video CodecID for H.264 (low nibble of a video tag's first byte).
pub(crate) const VIDEO_CODEC_AVC: u8 = 7;
/// SoundFormat for AAC (high nibble of an audio tag's first byte).
pub(crate) const AUDIO_FORMAT_AAC: u8 = 10;
/// SoundFormat for MP3 (high nibble of an audio tag's first byte).
pub(crate) const AUDIO_FORMAT_MP3: u8 = 2;
/// Video FrameType for a keyframe.
pub(crate) const FRAME_TYPE_KEY: u8 = 1;
/// Video FrameType for an inter frame.
pub(crate) const FRAME_TYPE_INTER: u8 = 2;
/// AVCPacketType for the `AVCDecoderConfigurationRecord`.
pub(crate) const AVC_SEQUENCE_HEADER: u8 = 0;
/// AVCPacketType for a length-prefixed NALU access unit.
pub(crate) const AVC_NALU: u8 = 1;
/// AACPacketType for the `AudioSpecificConfig`.
pub(crate) const AAC_SEQUENCE_HEADER: u8 = 0;
/// AACPacketType for a raw AAC frame.
pub(crate) const AAC_RAW: u8 = 1;
/// Standard first byte of an AAC audio tag: SoundFormat 10, SoundRate 3
/// (44 kHz flag), SoundSize 1 (16-bit), SoundType 1 (stereo). The real rate and
/// channel layout live in the `AudioSpecificConfig`, so these bits are nominal.
pub(crate) const AAC_AUDIO_TAG_HEADER: u8 = (AUDIO_FORMAT_AAC << 4) | (3 << 2) | (1 << 1) | 1;
/// First byte of an MP3 audio tag: SoundFormat 2, with the same nominal
/// SoundRate / SoundSize / SoundType bits as AAC. The real rate and channel
/// layout live in the MP3 frame header that follows, so these bits are nominal.
pub(crate) const MP3_AUDIO_TAG_HEADER: u8 = (AUDIO_FORMAT_MP3 << 4) | (3 << 2) | (1 << 1) | 1;
/// Enhanced-RTMP (E-RTMP) video signaling: a set high bit on a video tag's
/// first byte switches from a legacy CodecID to a FourCC codec + packet type.
pub(crate) const VIDEO_EX_HEADER: u8 = 0x80;
/// Enhanced video `VideoPacketType` (low nibble of an ex-video tag's first byte).
pub(crate) const VIDEO_PACKET_SEQUENCE_START: u8 = 0;
pub(crate) const VIDEO_PACKET_CODED_FRAMES: u8 = 1;
/// Coded frames with the composition-time offset omitted (always zero).
pub(crate) const VIDEO_PACKET_CODED_FRAMES_X: u8 = 3;
/// Multitrack framing: the next byte carries the `AvMultitrackType` plus the real
/// `VideoPacketType`, and each track payload is tagged with its own track id. Not the audio
/// value: a video type 5 is `MPEG2TSSequenceStart`.
pub(crate) const VIDEO_PACKET_MULTITRACK: u8 = 6;
/// Enhanced-RTMP audio signaling: SoundFormat 9 in the high nibble of an audio
/// tag's first byte switches to a FourCC codec + packet type.
pub(crate) const AUDIO_FORMAT_EX: u8 = 9;
/// Enhanced audio `AudioPacketType` (low nibble of an ex-audio tag's first byte).
pub(crate) const AUDIO_PACKET_SEQUENCE_START: u8 = 0;
pub(crate) const AUDIO_PACKET_CODED_FRAMES: u8 = 1;
/// `AvMultitrackType` (high nibble of the multitrack framing byte): how the
/// per-track payloads that follow are laid out.
///
/// - `OneTrack`: a single track, tagged with its id; the payload runs to the end
///   of the tag (no per-track size).
/// - `ManyTracks`: several tracks sharing one codec, each length-prefixed.
/// - `ManyTracksManyCodecs`: several tracks, each carrying its own FourCC and
///   length prefix.
pub(crate) const MULTITRACK_ONE_TRACK: u8 = 0;
pub(crate) const MULTITRACK_MANY_TRACKS: u8 = 1;
pub(crate) const MULTITRACK_MANY_TRACKS_MANY_CODECS: u8 = 2;
pub(crate) fn read_u24(b: &[u8]) -> u32 {
	((b[0] as u32) << 16) | ((b[1] as u32) << 8) | (b[2] as u32)
}
pub(crate) fn read_i24(b: &[u8]) -> i32 {
	let v = read_u24(b) as i32;
	if v & 0x80_0000 != 0 { v - 0x100_0000 } else { v }
}
