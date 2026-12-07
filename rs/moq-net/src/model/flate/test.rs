use super::*;

/// Deterministic high-entropy bytes: they barely compress, so slices outgrow `CHUNK`.
fn noise(len: usize) -> Vec<u8> {
	let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
	(0..len)
		.map(|_| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			(state >> 56) as u8
		})
		.collect()
}

#[test]
fn frames_roundtrip_against_a_shared_window() {
	let frames: &[&[u8]] = &[b"the quick brown fox", b"", b"the quick brown dog", b"the lazy fox"];
	let mut enc = Encoder::new();
	let slices: Vec<Bytes> = frames.iter().map(|f| enc.frame(f)).collect();
	let mut dec = Decoder::new();
	for (frame, slice) in frames.iter().zip(&slices) {
		assert_eq!(dec.frame(slice, frame.len()).unwrap(), *frame);
	}
}

#[test]
fn a_repeat_frame_reuses_the_window() {
	let payload = b"Media over QUIC delivers real-time latency at massive scale.".repeat(6);
	let mut enc = Encoder::new();
	let first = enc.frame(&payload);
	let second = enc.frame(&payload);
	assert!(second.len() < first.len());
}

/// High-entropy frames straddling a block boundary still round-trip byte for byte, and
/// their slices outgrow the scratch buffer so both loops iterate.
#[test]
fn incompressible_frames_roundtrip() {
	let lens: Vec<usize> = (31 * 1024..32 * 1024 + 256).step_by(64).collect();
	let noise = noise(lens.iter().sum());
	let mut enc = Encoder::new();
	let mut dec = Decoder::new();
	let mut rest = noise.as_slice();
	for len in lens {
		let (frame, next) = rest.split_at(len);
		rest = next;
		let slice = enc.frame(frame);
		assert!(slice.len() > CHUNK);
		assert!(dec.frame(&slice, len).unwrap() == frame, "{len} byte frame corrupted");
	}
}

/// The declared size bounds the output both ways.
#[test]
fn the_declared_size_must_match() {
	let payload = vec![0u8; 1024];
	let slice = Encoder::new().frame(&payload);
	assert!(matches!(Decoder::new().frame(&slice, 512), Err(Error::WrongSize)));
	assert!(matches!(Decoder::new().frame(&slice, 2048), Err(Error::WrongSize)));
	assert!(matches!(Decoder::new().frame(b"", 1), Err(Error::WrongSize)));
}

/// A final block is malformed even when it inflates to the declared size.
#[test]
fn a_final_block_is_malformed() {
	let payload = b"the quick brown fox";
	let mut compress = Compress::new(flate2::Compression::new(LEVEL), false);
	let mut slice = Vec::with_capacity(64);
	let status = compress
		.compress_vec(payload, &mut slice, FlushCompress::Finish)
		.unwrap();
	assert!(matches!(status, Status::StreamEnd));
	assert!(matches!(
		Decoder::new().frame(&slice, payload.len()),
		Err(Error::MalformedTrack)
	));
}

#[test]
fn garbage_is_malformed() {
	assert!(matches!(
		Decoder::new().frame(b"not a deflate stream at all", 64),
		Err(Error::MalformedTrack)
	));
}
