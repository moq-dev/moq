use super::*;

fn round_trip(msg: &Probe, version: Version) -> Probe {
	let mut buf = Vec::new();
	msg.encode(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	let mut slice = &buf[..];
	let got = crate::coding::decode_buf(&mut slice, version, |r, v| Probe::decode(r, v)).unwrap();
	assert!(bytes::Buf::remaining(&slice) == 0, "trailing bytes after decode");
	got
}

/// Both fields use 0 for unknown, independently, so a publisher that can
/// measure only one still has a legal message to send.
#[test]
fn each_field_is_independently_unknown() {
	for (bitrate, rtt) in [
		(Some(1_000_000), Some(40)),
		(None, Some(40)),
		(Some(1_000_000), None),
		(None, None),
	] {
		let msg = Probe { bitrate, rtt };
		let got = round_trip(&msg, Version::Lite05);
		assert_eq!(got.bitrate, bitrate);
		assert_eq!(got.rtt, rtt);
	}
}

/// A measured zero is indistinguishable from unknown on the wire, so it rounds
/// up to the smallest value that still reads as a measurement.
#[test]
fn measured_zero_rounds_up() {
	let got = round_trip(
		&Probe {
			bitrate: Some(0),
			rtt: Some(0),
		},
		Version::Lite05,
	);
	assert_eq!(got.bitrate, Some(1));
	assert_eq!(got.rtt, Some(1));
}

/// Lite03 predates the RTT field; the bitrate half still round-trips.
#[test]
fn lite03_carries_bitrate_only() {
	let got = round_trip(
		&Probe {
			bitrate: Some(1_000_000),
			rtt: Some(40),
		},
		Version::Lite03,
	);
	assert_eq!(got.bitrate, Some(1_000_000));
	assert_eq!(got.rtt, None);
}
