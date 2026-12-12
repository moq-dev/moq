//! What the AudioToolbox encoder and decoder share: an owned `AudioConverter`, the
//! speaker labels, and AAC's magic cookie.

use std::ptr::NonNull;

use objc2_audio_toolbox::{
	AudioConverterDispose, AudioConverterGetProperty, AudioConverterNew, AudioConverterRef, AudioConverterReset,
	AudioConverterSetProperty,
};
use objc2_core_audio_types::{
	AudioChannelLabel, AudioStreamBasicDescription, kAudioChannelLabel_Center, kAudioChannelLabel_CenterSurround,
	kAudioChannelLabel_LFEScreen, kAudioChannelLabel_Left, kAudioChannelLabel_LeftSurround,
	kAudioChannelLabel_LeftSurroundDirect, kAudioChannelLabel_Mono, kAudioChannelLabel_RearSurroundLeft,
	kAudioChannelLabel_RearSurroundRight, kAudioChannelLabel_Right, kAudioChannelLabel_RightSurround,
	kAudioChannelLabel_RightSurroundDirect,
};

use crate::Error;
use crate::layout::Speaker;

/// An owned `AudioConverterRef`, disposed on drop.
pub(crate) struct Converter(pub(crate) AudioConverterRef);

// SAFETY: an AudioConverter has no thread affinity, and its owners only reach it
// through `&mut self`, so calls never overlap.
unsafe impl Send for Converter {}

// A panic in a call leaves at worst a converter mid-packet, which a reset recovers.
impl std::panic::UnwindSafe for Converter {}
impl std::panic::RefUnwindSafe for Converter {}

impl Drop for Converter {
	fn drop(&mut self) {
		// SAFETY: the converter was created by `AudioConverterNew` and is disposed once.
		unsafe { AudioConverterDispose(self.0) };
	}
}

impl Converter {
	/// A converter from `input` to `output`, or the status AudioToolbox refused them with.
	pub(crate) fn new(input: &AudioStreamBasicDescription, output: &AudioStreamBasicDescription) -> Result<Self, i32> {
		let mut raw: AudioConverterRef = std::ptr::null_mut();
		// SAFETY: both descriptions and the out pointer are valid for the call.
		let status = unsafe { AudioConverterNew(NonNull::from(input), NonNull::from(output), NonNull::from(&mut raw)) };
		match status {
			0 if !raw.is_null() => Ok(Self(raw)),
			0 => Err(-1),
			status => Err(status),
		}
	}

	/// Read a fixed-size property.
	pub(crate) fn property<T: Copy>(&self, id: u32, what: &str) -> Result<T, Error> {
		let mut value = std::mem::MaybeUninit::<T>::zeroed();
		let mut size = size_of::<T>() as u32;
		// SAFETY: `value` holds `size` writable bytes, and every `T` read here is plain old data.
		let status = unsafe {
			AudioConverterGetProperty(self.0, id, NonNull::from(&mut size), NonNull::from(&mut value).cast())
		};
		if status != 0 || size as usize != size_of::<T>() {
			return Err(Error::Codec(format!("audiotoolbox {what}: {}", fourcc(status))));
		}
		// SAFETY: the converter wrote the whole value.
		Ok(unsafe { value.assume_init() })
	}

	/// Write a property, returning the status AudioToolbox refused it with.
	pub(crate) fn set_property<T: ?Sized>(&self, id: u32, value: &T) -> Result<(), i32> {
		// SAFETY: the converter is live and `value` outlives the call, which copies it.
		let status =
			unsafe { AudioConverterSetProperty(self.0, id, size_of_val(value) as u32, NonNull::from(value).cast()) };
		match status {
			0 => Ok(()),
			status => Err(status),
		}
	}

	pub(crate) fn reset(&self) -> Result<(), Error> {
		// SAFETY: the converter is live.
		let status = unsafe { AudioConverterReset(self.0) };
		match status {
			0 => Ok(()),
			status => Err(Error::Codec(format!("audiotoolbox reset: {}", fourcc(status)))),
		}
	}
}

/// An `OSStatus` as its four-character code when it spells one, else its number.
pub(crate) fn fourcc(status: i32) -> String {
	let bytes = status.to_be_bytes();
	if bytes.iter().all(|byte| byte.is_ascii_graphic() || *byte == b' ') {
		format!("'{}' ({status})", String::from_utf8_lossy(&bytes))
	} else {
		format!("OSStatus {status}")
	}
}

#[expect(non_upper_case_globals, reason = "AudioToolbox names its constants in C style")]
pub(crate) fn speaker(label: AudioChannelLabel) -> Option<Speaker> {
	Some(match label {
		kAudioChannelLabel_Left => Speaker::FrontLeft,
		kAudioChannelLabel_Right => Speaker::FrontRight,
		kAudioChannelLabel_Center | kAudioChannelLabel_Mono => Speaker::FrontCenter,
		kAudioChannelLabel_LFEScreen => Speaker::Lfe,
		kAudioChannelLabel_LeftSurround | kAudioChannelLabel_LeftSurroundDirect => Speaker::SideLeft,
		kAudioChannelLabel_RightSurround | kAudioChannelLabel_RightSurroundDirect => Speaker::SideRight,
		kAudioChannelLabel_RearSurroundLeft => Speaker::BackLeft,
		kAudioChannelLabel_RearSurroundRight => Speaker::BackRight,
		kAudioChannelLabel_CenterSurround => Speaker::BackCenter,
		_ => return None,
	})
}

/// Wrap an AudioSpecificConfig in the MPEG-4 `ES_Descriptor` AudioToolbox takes
/// as AAC's magic cookie, as an MP4 `esds` box carries it.
pub(crate) fn esds(asc: &[u8]) -> Result<Vec<u8>, Error> {
	/// A descriptor's tag, its length in the four-byte expandable form, then its body.
	fn descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) -> Result<(), Error> {
		let len = u32::try_from(body.len())
			.ok()
			.filter(|len| *len < 1 << 28)
			.ok_or_else(|| Error::Unsupported("aac description is too long".into()))?;
		out.push(tag);
		out.extend([21, 14, 7].map(|shift| 0x80 | ((len >> shift) & 0x7f) as u8));
		out.push((len & 0x7f) as u8);
		out.extend_from_slice(body);
		Ok(())
	}

	// DecoderConfigDescriptor: objectTypeIndication 0x40 (MPEG-4 audio), streamType 5
	// (audio) with the reserved bit set, then the buffer size and bitrates, all unknown.
	let mut config = vec![0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	descriptor(&mut config, 0x05, asc)?;

	// ES_Descriptor: ES_ID 0 and no flags, the decoder config, and the predefined
	// SLConfigDescriptor MP4 files use.
	let mut es = vec![0, 0, 0];
	descriptor(&mut es, 0x04, &config)?;
	descriptor(&mut es, 0x06, &[0x02])?;

	let mut out = Vec::new();
	descriptor(&mut out, 0x03, &es)?;
	Ok(out)
}

/// The AudioSpecificConfig inside an `ES_Descriptor`, the inverse of [`esds`], or `None`
/// when the descriptor carries none.
pub(crate) fn esds_asc(cookie: &[u8]) -> Option<&[u8]> {
	/// Split off one descriptor with `tag`, returning its body and what follows it.
	fn descriptor(data: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
		let (&found, mut rest) = data.split_first()?;
		let mut len = 0usize;
		for _ in 0..4 {
			let (&byte, tail) = rest.split_first()?;
			rest = tail;
			len = len << 7 | usize::from(byte & 0x7f);
			if byte & 0x80 == 0 {
				return (found == tag && len <= rest.len()).then(|| rest.split_at(len));
			}
		}
		None
	}

	let (es, _) = descriptor(cookie, 0x03)?;
	// ES_ID, then the flags naming the optional fields before the decoder config.
	let (&[_, _, flags], mut es) = es.split_first_chunk::<3>()?;
	if flags & 0x80 != 0 {
		es = es.get(2..)?;
	}
	if flags & 0x40 != 0 {
		let (&len, rest) = es.split_first()?;
		es = rest.get(usize::from(len)..)?;
	}
	if flags & 0x20 != 0 {
		es = es.get(2..)?;
	}
	let (config, _) = descriptor(es, 0x04)?;
	let (asc, _) = descriptor(config.get(13..)?, 0x05)?;
	Some(asc)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn esds_wraps_the_config() {
		let cookie = esds(&[0x12, 0x10]).unwrap();
		assert_eq!(
			cookie,
			[
				0x03, 0x80, 0x80, 0x80, 0x22, 0, 0, 0, // ES_Descriptor
				0x04, 0x80, 0x80, 0x80, 0x14, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // DecoderConfig
				0x05, 0x80, 0x80, 0x80, 0x02, 0x12, 0x10, // DecoderSpecificInfo
				0x06, 0x80, 0x80, 0x80, 0x01, 0x02, // SLConfig
			]
		);
		assert_eq!(esds_asc(&cookie), Some(&[0x12, 0x10][..]));
	}

	/// Lengths may take one byte, and the flags may add fields before the decoder config.
	#[test]
	fn esds_asc_reads_short_lengths_and_flagged_fields() {
		let cookie = [
			0x03, 0x19, 0, 1, 0xA0, 0, 2, 0, 3, // ES_ID 1, a dependency and an OCR stream
			0x04, 0x10, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // DecoderConfig
			0x05, 0x01, 0x12, // DecoderSpecificInfo
		];
		assert_eq!(esds_asc(&cookie), Some(&[0x12][..]));
		assert_eq!(esds_asc(&cookie[..cookie.len() - 1]), None);
		assert_eq!(esds_asc(&[0x04, 0x00]), None);
	}
}
