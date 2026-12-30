use std::time::Duration;

use super::*;

/// A packet on PID 0x100 carrying the PCR `ms`.
fn pcr(ms: u64) -> [u8; 188] {
	let base = ms * 90;
	let mut packet = [0xff; 188];
	packet[..6].copy_from_slice(&[0x47, 0x01, 0x00, 0x20, 183, 0x10]);
	packet[6..10].copy_from_slice(&((base >> 1) as u32).to_be_bytes());
	packet[10] = ((base & 1) << 7) as u8 | 0x7e;
	packet[11] = 0;
	packet
}

/// A replacement's first object waits out the switch, and keeps the arrival its deadline counts from.
#[tokio::test(start_paused = true)]
async fn an_object_delivered_before_the_switch_keeps_its_arrival() {
	let old = Clock::default();
	tokio::time::advance(Duration::from_secs(1)).await;
	let arrived = kio::clock::now();
	tokio::time::advance(Duration::from_secs(2)).await;

	let mut clock = old.renewed();
	clock.declare(Some(0x100), None).unwrap();
	let payload = [pcr(0), pcr(25), pcr(50)].concat();
	let frame = Frame::new(moq_net::Timestamp::ZERO, payload).with_keyframe(true);
	clock.push(frame, arrived, false, Delivered::default()).unwrap();

	let timed = clock.next(true).unwrap().expect("the run is clocked");
	assert_eq!(timed.arrived, arrived);
	assert_eq!(timed.read, kio::clock::now());
}
