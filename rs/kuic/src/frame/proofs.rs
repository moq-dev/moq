use super::*;
use crate::coding::Codec;

#[kani::proof]
#[kani::unwind(4)]
fn validated_ack_blocks_are_iterable() {
	let bytes: [u8; 5] = kani::any();
	let largest = kani::any_where(|&n| n <= VarInt::MAX.into_inner());
	let extra = kani::any();
	if let Ok(len) = scan_ack_blocks(&bytes, largest, extra) {
		let mut count = 0;
		for range in AckIter::new(largest, &bytes[..len]) {
			assert!(!range.is_empty() && *range.end() <= largest);
			count += 1;
		}
		assert_eq!(count, extra + 1);
	}
}

#[kani::proof]
#[kani::unwind(3)]
fn validated_timestamps_are_iterable() {
	let bytes: [u8; 4] = kani::any();
	let largest = kani::any_where(|&n| n <= VarInt::MAX.into_inner());
	if let Ok((len, expected)) = scan_receive_timestamps(&bytes, largest) {
		let mut data = &bytes[..len];
		let timestamps = ReceiveTimestamps {
			largest,
			ranges: data.get_var().unwrap(),
			data,
			left: 0,
			packet: 0,
			time: None,
		};
		let mut count = 0;
		for (packet, _) in timestamps {
			assert!(packet <= largest);
			count += 1;
		}
		assert_eq!(count, expected);
	}
}

#[kani::proof]
#[kani::unwind(10)]
fn frame_type_varints_are_bounded() {
	let bytes: [u8; 9] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut input = &bytes[..len];
	let _ = FrameType::decode(&mut input);
	assert!(input.len() <= len);
}

#[kani::proof]
#[kani::unwind(2)]
fn reset_stream_at_round_trip() {
	let var = || VarInt::from(kani::any::<u8>() & 63);
	let reset = ResetStream {
		id: var().into(),
		error_code: var(),
		final_offset: var(),
		reliable_size: Some(var()),
	};
	let mut bytes = [0; 5];
	reset.encode(&mut bytes.as_mut_slice());
	let mut frames = Iter::new(Bytes::from_static(Box::leak(Box::new(bytes))), false).unwrap();
	let Some(Ok(Frame::ResetStream(actual))) = frames.next() else {
		panic!()
	};
	assert_eq!(actual.id, reset.id);
	assert_eq!(actual.error_code, reset.error_code);
	assert_eq!(actual.final_offset, reset.final_offset);
	assert_eq!(actual.reliable_size, reset.reliable_size);
	assert!(frames.into_rest().is_empty());
}

// Fix the layout, vary the payload. Otherwise each read branches over
// every VarInt width, even when the enclosing frame cannot fit.
#[kani::proof]
#[kani::unwind(4)]
fn frame_families() {
	let x = kani::any::<u8>() & 63;
	let payload: u8 = kani::any();
	let bytes: &'static [u8] = match kani::any::<u8>() % 8 {
		0 => Box::leak(Box::new([0x40, 0xaf, x, 1, 2, 3])),
		1 => Box::leak(Box::new([0x31, 1, payload])),
		2 => Box::leak(Box::new([0x06, x, 1, payload])),
		3 => Box::leak(Box::new([0x1c, x, 0, 0])),
		4 => Box::leak(Box::new([0x3e, x, 5, 0, 1, 0, 0, 1])),
		5 => Box::leak(Box::new([0x02, 5, x, 1, 0, 0, 1])),
		6 => Box::leak(Box::new([0x0f, 0, x, 1, payload])),
		_ => Box::leak(Box::new([0x06, x, 2, payload])),
	};
	let mut frames = Iter::new(Bytes::from_static(bytes), true).unwrap();
	let (frame, used) = frames.next_with_size().unwrap();
	assert_eq!(used, bytes.len());
	assert!(frames.into_rest().is_empty());
	match (bytes[0], frame) {
		(0x40, Ok(Frame::AckFrequency(f))) => assert_eq!(f.sequence, VarInt::from(x)),
		(0x31, Ok(Frame::Datagram(f))) => assert_eq!(f.data[0], payload),
		(0x06, Ok(Frame::Crypto(f))) => {
			assert_eq!(bytes[2], 1);
			assert_eq!(f.offset, u64::from(x));
			assert_eq!(f.data[0], payload);
		}
		(0x06, Err(_)) => assert_eq!(bytes[2], 2),
		(0x1c, Ok(Frame::Close(Close::Connection(f)))) => assert!(f.reason.is_empty()),
		(0x3e, Ok(Frame::PathAck(f))) => {
			assert_eq!(f.path, VarInt::from(x));
			assert!(Ack::from(f).iter().eq([5..=5, 2..=3]));
		}
		(0x02, Ok(Frame::Ack(f))) => {
			assert_eq!(f.delay, u64::from(x));
			assert!(f.iter().eq([5..=5, 2..=3]));
		}
		(0x0f, Ok(Frame::Stream(f))) => {
			assert_eq!(f.offset, u64::from(x));
			assert_eq!(f.data[0], payload);
			assert!(f.fin);
		}
		_ => panic!(),
	}
}
