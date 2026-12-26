//! Tests for [`Passthrough`](super::Passthrough).
//!
//! The Kyrion captures are a hardware encoder's broadcast output: a dedicated PCR PID (33) beside
//! the PMT (32) and video (256), so they exercise clock discovery on real bytes. Everything the
//! captures don't carry (scrambling, several programs, a wrap, a flagged jump, oversized groups)
//! is built by [`Mux`].

pub(crate) use crate::test_support::ts_passthrough::*;

use super::fixture::{ACCESS, Flags, Mux, program};
use super::passthrough::{GROUP_BYTES_MAX, GROUP_OBJECTS_MAX};

#[tokio::test(start_paused = true)]
async fn a_long_gop_splits_at_the_byte_ceiling_between_objects() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0));
	mux.packet(0x100, ACCESS);
	// 100 packets per PCR, a microsecond apart: far past the ceiling in well under a second.
	let objects = GROUP_BYTES_MAX as usize * 5 / 2 / (100 * 188);
	for i in 1..=objects as u64 {
		mux.packet(0x100, Flags::pcr(i * 27));
		mux.fill(0x101, 99);
	}
	let data = mux.bytes();
	let imported = import(&data, 1 << 20, None).await.unwrap();
	assert_suffix(&data, &imported);
	let groups = imported.groups();
	assert_eq!(groups.len(), 3);
	for group in &groups {
		let bytes: usize = group.iter().map(|object| object.payload.len()).sum();
		assert!(bytes as u64 <= GROUP_BYTES_MAX, "{bytes}");
	}
	for group in &groups[1..] {
		assert!(header(&group[0].payload).pcr.is_some(), "the split falls on an object");
	}
	assert!(!imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn a_clock_in_every_packet_splits_at_the_object_ceiling() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0).random_access());
	for i in 1..(GROUP_OBJECTS_MAX as u64 * 2 + 10) {
		mux.packet(0x100, Flags::pcr(i * 27));
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let sizes: Vec<usize> = imported.groups().iter().map(Vec::len).collect();
	assert_eq!(sizes[..2], [GROUP_OBJECTS_MAX, GROUP_OBJECTS_MAX]);
	assert!(!imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn a_clock_that_stops_is_refused_once_a_group_would_overflow() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0));
	mux.packet(0x100, ACCESS);
	mux.fill(0x101, GROUP_BYTES_MAX as usize / 188 + 1);
	let data = mux.bytes();
	let err = match import(&data, 1 << 20, None).await {
		Ok(_) => panic!("an untimed run was accepted"),
		Err(err) => err,
	};
	assert!(
		matches!(
			err,
			crate::Error::Ts(crate::container::ts::Error::PcrGap { pid: 0x100, .. })
		),
		"{err:?}"
	);
}
