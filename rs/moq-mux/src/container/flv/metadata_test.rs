use super::metadata::Metadata;

fn string(value: &str) -> Vec<u8> {
	let mut out = vec![2];
	out.extend_from_slice(&property(value));
	out
}

fn property(name: &str) -> Vec<u8> {
	[&(name.len() as u16).to_be_bytes(), name.as_bytes()].concat()
}

fn number(value: f64) -> Vec<u8> {
	[&[0][..], &value.to_be_bytes()].concat()
}

/// `onMetaData` as ffmpeg writes it, an ECMA array, holding `fields`.
fn script(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
	let mut out = string("onMetaData");
	out.push(8);
	out.extend_from_slice(&(fields.len() as u32).to_be_bytes());
	for (name, value) in fields {
		out.extend_from_slice(&property(name));
		out.extend_from_slice(value);
	}
	out.extend_from_slice(&[0, 0, 9]);
	out
}

fn rates() -> Metadata {
	Metadata {
		framerate: Some(29.97),
		video_bitrate: Some(2_500_000),
		audio_bitrate: Some(128_000),
	}
}

/// The rates are read past every other kind of value, whichever container holds them, and with or
/// without the RTMP prefix.
#[test]
fn reads_the_rates_past_every_other_value() {
	let nested = [&[3][..], &property("framerate"), &number(1.0), &[0, 0, 9]].concat();
	let array = [&[10, 0, 0, 0, 2][..], &number(1.0), &string("x")].concat();
	let body = script(&[
		("duration", number(0.0)),
		("stereo", vec![1, 1]),
		("encoder", string("test")),
		("framerate", number(29.97)),
		("nested", nested),
		("keyframes", array),
		("date", [&[11][..], &[0; 10]].concat()),
		("none", vec![5]),
		("undefined", vec![6]),
		("long", [&[12, 0, 0, 0, 3][..], b"abc"].concat()),
		("videodatarate", number(2500.0)),
		("audiodatarate", number(128.0)),
	]);
	assert_eq!(Metadata::parse(&body), Some(rates()));
	assert_eq!(
		Metadata::parse(&[string("@setDataFrame"), body.clone()].concat()),
		Some(rates())
	);
	for len in 0..body.len() {
		assert_eq!(Metadata::parse(&body[..len]), None, "cut short at {len}");
	}
}

/// Rates an encoder left unset, or that mean nothing, are absent rather than published.
#[test]
fn meaningless_rates_are_absent() {
	for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
		let body = script(&[("framerate", number(value)), ("videodatarate", number(value))]);
		assert_eq!(Metadata::parse(&body), None, "{value}");
	}
	assert_eq!(Metadata::parse(&script(&[("videodatarate", number(1e300))])), None);
	assert_eq!(Metadata::parse(&string("onCuePoint")), None);
}

/// Nesting is bounded, so a hostile script can't exhaust the stack.
#[test]
fn deep_nesting_is_refused() {
	let deep: Vec<u8> = std::iter::repeat_n([10, 0, 0, 0, 1], 100_000).flatten().collect();
	assert_eq!(
		Metadata::parse(&script(&[("deep", deep), ("framerate", number(30.0))])),
		None
	);
}
