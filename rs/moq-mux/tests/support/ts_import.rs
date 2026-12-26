//! Helpers shared by the `import` tests here and the private ones in `src/container/ts/import_test.rs`.

use bytes::BytesMut;

/// A drift budget no test timeline comes close to, so the reader sees every group.
///
/// The media track's full max age, so a reader started after importing can
/// still read every fresh group. These tests import a whole file first, which the default
/// [`std::time::Duration::ZERO`](std::time::Duration::ZERO) budget collapses to the live edge:
/// completeness has to be asked for.
pub(crate) const RECORDING_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30);

/// Decode a whole TS buffer into a fresh broadcast and return the catalog.
pub(crate) fn import_ts(data: &[u8]) -> moq_mux::catalog::hang::Catalog {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut import = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
	let buf = BytesMut::from(data);
	import.decode_at(&buf, None).unwrap();
	let _finished = import.finish().unwrap();

	catalog.snapshot()
}

/// `data` with every PES PTS/DTS and PCR base moved `ticks` later on the 90 kHz clock, as an
/// encoder that had been running that much longer would stamp it.
pub(crate) fn shift_clock(data: &[u8], ticks: u64) -> Vec<u8> {
	const FIELD: u64 = (1 << 33) - 1;
	let mut out = data.to_vec();
	for pkt in out.as_chunks_mut::<188>().0 {
		assert_eq!(pkt[0], 0x47, "an aligned TS packet");
		let mut payload = 4;
		if pkt[3] & 0x20 != 0 {
			let len = pkt[4] as usize;
			if len >= 7 && pkt[5] & 0x10 != 0 {
				let pcr = &mut pkt[6..11];
				let base = (pcr[0] as u64) << 25
					| (pcr[1] as u64) << 17
					| (pcr[2] as u64) << 9
					| (pcr[3] as u64) << 1
					| (pcr[4] as u64) >> 7;
				let base = (base + ticks) & FIELD;
				pcr[0] = (base >> 25) as u8;
				pcr[1] = (base >> 17) as u8;
				pcr[2] = (base >> 9) as u8;
				pcr[3] = (base >> 1) as u8;
				pcr[4] = (pcr[4] & 0x7F) | ((base as u8 & 1) << 7);
			}
			payload += 1 + len;
		}
		// Only a payload-unit start with a payload can open a PES header.
		if pkt[1] & 0x40 == 0 || pkt[3] & 0x10 == 0 || payload + 9 > 188 {
			continue;
		}
		let pes = &mut pkt[payload..];
		if pes[..3] != [0, 0, 1] {
			continue;
		}
		let flags = pes[7] >> 6;
		let mut at = 9;
		for present in [flags & 0b10 != 0, flags == 0b11] {
			if !present {
				continue;
			}
			let t = &mut pes[at..at + 5];
			let v = ((t[0] as u64 >> 1) & 0x07) << 30
				| (t[1] as u64) << 22
				| (t[2] as u64 >> 1) << 15
				| (t[3] as u64) << 7
				| t[4] as u64 >> 1;
			let v = (v + ticks) & FIELD;
			t[0] = (t[0] & 0xF1) | (((v >> 30) as u8 & 0x07) << 1);
			t[1] = (v >> 22) as u8;
			t[2] = ((((v >> 15) & 0x7F) as u8) << 1) | 1;
			t[3] = (v >> 7) as u8;
			t[4] = (((v & 0x7F) as u8) << 1) | 1;
			at += 5;
		}
	}
	out
}

pub(crate) fn packet_pid(pkt: &[u8]) -> u16 {
	(u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2])
}
