use super::*;

/// Inflate `slice` as one stored buffer, returning the frame in one.
fn inflate(dec: &mut Decoder, slice: &[u8], size: usize) -> Result<Bytes> {
	let slice = Payload::from(Bytes::copy_from_slice(slice));
	dec.frame(&slice, size).map(|frame| frame.contiguous(0))
}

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
		assert_eq!(inflate(&mut dec, slice, frame.len()).unwrap(), *frame);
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
		assert!(
			inflate(&mut dec, &slice, len).unwrap() == frame,
			"{len} byte frame corrupted"
		);
	}
}

/// The declared size bounds the output both ways.
#[test]
fn the_declared_size_must_match() {
	let payload = vec![0u8; 1024];
	let slice = Encoder::new().frame(&payload);
	assert!(matches!(
		inflate(&mut Decoder::new(), &slice, 512),
		Err(Error::WrongSize)
	));
	assert!(matches!(
		inflate(&mut Decoder::new(), &slice, 2048),
		Err(Error::WrongSize)
	));
	let error = inflate(&mut Decoder::new(), b"", 1).unwrap_err();
	assert_eq!(crate::StreamError::from(&error).to_code(), 0x37);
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
		inflate(&mut Decoder::new(), &slice, payload.len()),
		Err(Error::MalformedTrack)
	));
}

#[test]
fn garbage_is_malformed() {
	assert!(matches!(
		inflate(&mut Decoder::new(), b"not a deflate stream at all", 64),
		Err(Error::MalformedTrack)
	));
}

/// A frame past one segment inflates from a segmented slice into full segments, the
/// last one short.
#[test]
#[cfg_attr(miri, ignore = "inflates several MiB, past Miri's time budget")]
fn a_large_frame_inflates_into_segments() {
	let size = 3 * SEGMENT + 5;
	// Half noise so the slice spans segments too, half repetition so it compresses.
	let mut frame = noise(size / 2);
	frame.extend(super::super::frame::pattern(7, size - frame.len()));
	let slice = Encoder::new().frame(&frame);
	assert!(slice.len() > SEGMENT, "the slice spans segments");
	let segments: Vec<Bytes> = slice.chunks(SEGMENT).map(Bytes::copy_from_slice).collect();
	let slice = Payload::from_segments(segments);
	assert!(matches!(slice, Payload::Chain(_)));

	let out = Decoder::new().frame(&slice, size).unwrap();
	let Payload::Chain(chain) = &out else {
		panic!("a frame past one segment is a chain");
	};
	assert_eq!(chain.len(), size);
	let mut at = 0;
	while at < size {
		let chunk = out.chunk_at(at);
		assert_eq!(chunk.len(), SEGMENT.min(size - at), "segment at {at}");
		assert!(chunk == frame[at..at + chunk.len()], "segment at {at} corrupted");
		at += chunk.len();
	}
}

/// A slice declaring a large frame commits memory as it produces output, not up front:
/// one that produces nothing leaves only a `CHUNK` of room, which doubles as it fills.
#[test]
fn output_grows_with_what_is_produced() {
	let mut out = Output::new(32 << 20);
	assert_eq!(out.spare().unwrap().len(), CHUNK);
	out.advance(CHUNK).unwrap();
	assert_eq!(out.spare().unwrap().len(), CHUNK);
	assert_eq!(out.open.len(), 2 * CHUNK);

	// A short frame's only segment is no longer than the frame.
	let mut out = Output::new(5);
	assert_eq!(out.spare().unwrap().len(), 5);
}

/// A segment holds no capacity past its length, even where growth clamps short of doubling.
#[test]
fn output_capacity_matches_its_length() {
	let size = SEGMENT + 600 * 1024;
	let mut out = Output::new(size);
	while let Some(room) = out.spare().map(|room| room.len()) {
		assert_eq!(out.open.capacity(), out.open.len());
		out.advance(room).unwrap();
	}
	assert_eq!(out.open.capacity(), 600 * 1024);
	assert_eq!(out.finish().unwrap().len(), size);
}

/// A bomb stops inflating at its declared size: past it, the decoder produces at most
/// the one-byte probe, so no output is allocated beyond the declaration.
#[test]
fn a_bomb_stops_at_its_declaration() {
	let real = if cfg!(miri) { 1 << 16 } else { 64 << 20 };
	let declared = 3 * real / 64 + 1;
	let slice = Encoder::new().frame(&vec![0; real]);
	assert!(slice.len() < real / 512, "zeros compress");
	let mut dec = Decoder::new();
	let result = dec.frame(&Payload::from(slice), declared);
	assert!(matches!(result, Err(Error::WrongSize)));
	assert!(
		dec.0.total_out() <= declared as u64 + 1,
		"inflated {} bytes for a {declared} byte declaration",
		dec.0.total_out()
	);
}

/// A slice falling short of its declaration fails without growing to it.
#[test]
fn a_short_slice_is_the_wrong_size() {
	let slice = Encoder::new().frame(&noise(1000));
	let mut dec = Decoder::new();
	assert!(matches!(
		dec.frame(&Payload::from(slice), 4 * SEGMENT),
		Err(Error::WrongSize)
	));
}

/// Every slice fits [`bound`] of its frame, compressible or not, from a cold or warm
/// window, at sizes around zlib's 16 KiB stored blocks and past a segment.
#[test]
fn slices_fit_the_bound() {
	let big = if cfg!(miri) { 1 << 14 } else { 2 * SEGMENT + 3 };
	let mut sizes = vec![1, 2, 13, 255, 4096, 16383, 16384, 16385, 65535, 65536, 65537, big];
	if cfg!(miri) {
		sizes.retain(|size| *size <= big);
	}
	let noisy = noise(big);
	// The default encoder, and the smallest window at the fastest and smallest levels.
	let encoders = [
		Encoder::new(),
		Encoder(Box::new(Compress::new_with_window_bits(
			flate2::Compression::new(1),
			false,
			9,
		))),
		Encoder(Box::new(Compress::new_with_window_bits(
			flate2::Compression::new(9),
			false,
			9,
		))),
	];
	for mut enc in encoders {
		for &size in &sizes {
			for frame in [noisy[..size].to_vec(), vec![7; size], noisy[big - size..].to_vec()] {
				let slice = enc.frame(&frame);
				assert!(
					slice.len() as u64 <= bound(size as u64),
					"a {size} byte frame encoded to {} bytes, past its bound {}",
					slice.len(),
					bound(size as u64)
				);
			}
		}
	}
}
