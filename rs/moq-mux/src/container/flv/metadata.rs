//! The rates an encoder states in its `onMetaData` script tag.

use bytes::Buf;

/// Containers nested deeper than this are refused, which bounds the reader's recursion.
const MAX_DEPTH: usize = 16;

/// The `onMetaData` fields the sequence headers can't state, for the default video and audio track.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Metadata {
	/// The frame rate, in frames per second (`framerate`).
	pub framerate: Option<f64>,
	/// The video bitrate, in bits per second (`videodatarate`).
	pub video_bitrate: Option<u64>,
	/// The audio bitrate, in bits per second (`audiodatarate`).
	pub audio_bitrate: Option<u64>,
}

impl Metadata {
	/// Read a script tag's body, with or without the `@setDataFrame` an RTMP publisher leads with.
	///
	/// `None` for any other script, a malformed one, or one stating no rate.
	pub(super) fn parse(mut body: &[u8]) -> Option<Self> {
		let mut name = string(&mut body)?;
		if name == b"@setDataFrame" {
			name = string(&mut body)?;
		}
		if name != b"onMetaData" {
			return None;
		}
		match body.try_get_u8().ok()? {
			OBJECT => {}
			// The count is advisory: the properties end at a marker, as an object's do.
			ECMA_ARRAY => drop(body.try_get_u32().ok()?),
			_ => return None,
		}
		let mut metadata = Self::default();
		properties(&mut body, 0, |name, value| match name {
			b"framerate" => metadata.framerate = Some(value).filter(|fps| fps.is_finite() && *fps > 0.0),
			b"videodatarate" => metadata.video_bitrate = bitrate(value),
			b"audiodatarate" => metadata.audio_bitrate = bitrate(value),
			_ => {}
		})?;
		(metadata != Self::default()).then_some(metadata)
	}
}

/// Kilobits per second as bits, or `None` for a rate left unset (zero) or past what the catalog's
/// JSON can carry.
fn bitrate(kilobits: f64) -> Option<u64> {
	let bits = (kilobits * 1000.0).round();
	(bits >= 1.0 && bits <= hang::catalog::MAX_SAFE_INTEGER as f64).then_some(bits as u64)
}

const NUMBER: u8 = 0;
const BOOLEAN: u8 = 1;
const STRING: u8 = 2;
const OBJECT: u8 = 3;
const NULL: u8 = 5;
const UNDEFINED: u8 = 6;
const REFERENCE: u8 = 7;
const ECMA_ARRAY: u8 = 8;
const OBJECT_END: u8 = 9;
const STRICT_ARRAY: u8 = 10;
const DATE: u8 = 11;
const LONG_STRING: u8 = 12;

/// Read a marked AMF0 string.
fn string<'a>(body: &mut &'a [u8]) -> Option<&'a [u8]> {
	(body.try_get_u8().ok()? == STRING).then(|| short(body))?
}

/// Read an unmarked AMF0 string, as a property is named.
fn short<'a>(body: &mut &'a [u8]) -> Option<&'a [u8]> {
	let len = body.try_get_u16().ok()?;
	take(body, len.into())
}

fn take<'a>(body: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
	let (value, rest) = body.split_at_checked(len)?;
	*body = rest;
	Some(value)
}

/// Read properties up to their end marker, handing each number to `number`.
fn properties(body: &mut &[u8], depth: usize, mut number: impl FnMut(&[u8], f64)) -> Option<()> {
	loop {
		let name = short(body)?;
		if name.is_empty() && body.first() == Some(&OBJECT_END) {
			body.advance(1);
			return Some(());
		}
		if let Some(value) = value(body, depth)? {
			number(name, value);
		}
	}
}

/// Read one value, returning it if it is a number.
fn value(body: &mut &[u8], depth: usize) -> Option<Option<f64>> {
	if depth > MAX_DEPTH {
		return None;
	}
	match body.try_get_u8().ok()? {
		NUMBER => return Some(Some(body.try_get_f64().ok()?)),
		BOOLEAN => drop(take(body, 1)?),
		STRING => drop(short(body)?),
		OBJECT => properties(body, depth + 1, |_, _| {})?,
		NULL | UNDEFINED => {}
		REFERENCE => drop(take(body, 2)?),
		ECMA_ARRAY => {
			take(body, 4)?;
			properties(body, depth + 1, |_, _| {})?;
		}
		STRICT_ARRAY => {
			// Every element takes at least its marker, so the body bounds a lying count.
			for _ in 0..body.try_get_u32().ok()? {
				value(body, depth + 1)?;
			}
		}
		// Milliseconds and a time zone.
		DATE => drop(take(body, 10)?),
		LONG_STRING => {
			let len = body.try_get_u32().ok()?;
			take(body, usize::try_from(len).ok()?)?;
		}
		_ => return None,
	}
	Some(None)
}
