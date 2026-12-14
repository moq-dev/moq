//! Frame codecs on their own, with no connection around them: ACK_RECEIVE_TIMESTAMPS and STREAM
//! frames, encoded into and decoded from a packet payload.

/// Packets acknowledged, each with a timestamp, up to what fits in an ACK's timestamp space.
mod frames_receive_timestamps {
	use bytes::Bytes;
	use kuic::fuzz::{ack_receive_timestamps, decode_frames};
	use swole::bench;

	/// Bytes of timestamps an ACK may carry, about what a full packet leaves after its other frames.
	const TIMESTAMP_SPACE: usize = 1024;

	const PACKETS: [u64; 3] = [8, 64, 512];

	struct Encoding {
		packets: u64,
		buf: Vec<u8>,
	}

	fn encoding(packets: u64) -> Encoding {
		Encoding {
			packets,
			buf: Vec::new(),
		}
	}

	#[bench(args = PACKETS, setup = encoding, items = |packets: u64| packets)]
	fn encode(state: &mut Encoding) {
		state.buf.clear();
		ack_receive_timestamps(&mut state.buf, state.packets, TIMESTAMP_SPACE);
	}

	fn encoded(packets: u64) -> Bytes {
		let mut encoded = Vec::new();
		ack_receive_timestamps(&mut encoded, packets, TIMESTAMP_SPACE);
		Bytes::from(encoded)
	}

	#[bench(args = PACKETS, setup = encoded, items = |packets: u64| packets)]
	fn decode(encoded: &Bytes) -> usize {
		decode_frames(encoded.clone())
	}
}

/// A 1200-byte payload of STREAM frames, from one full frame to many small ones.
mod frames_stream {
	use bytes::Bytes;
	use kuic::fuzz::{decode_frames, stream_frames};
	use swole::bench;

	const PAYLOAD: usize = 1200;

	const FRAMES: [usize; 3] = [1, 8, 64];

	/// Each frame's data: the frame spends a type byte, a two-byte offset at most, and a two-byte
	/// length.
	fn len(frames: usize) -> usize {
		PAYLOAD / frames - 6
	}

	fn encoded(frames: usize) -> Bytes {
		let mut encoded = Vec::new();
		stream_frames(&mut encoded, frames, len(frames));
		assert!(encoded.len() <= PAYLOAD);
		Bytes::from(encoded)
	}

	fn bytes(frames: usize) -> usize {
		encoded(frames).len()
	}

	struct Encoding {
		frames: usize,
		buf: Vec<u8>,
	}

	fn encoding(frames: usize) -> Encoding {
		Encoding {
			frames,
			buf: Vec::with_capacity(PAYLOAD),
		}
	}

	#[bench(args = FRAMES, setup = encoding, bytes = bytes)]
	fn encode(state: &mut Encoding) {
		state.buf.clear();
		stream_frames(&mut state.buf, state.frames, len(state.frames));
	}

	#[bench(args = FRAMES, setup = encoded, bytes = bytes)]
	fn decode(encoded: &Bytes) -> usize {
		decode_frames(encoded.clone())
	}
}

fn main() {
	swole::main();
}
