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
