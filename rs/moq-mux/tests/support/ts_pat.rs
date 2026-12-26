//! Helpers shared by the `pat` tests here and the private ones in `src/container/ts/pat_test.rs`.

use super::psi;
use super::ts_fixture::{Flags, Mux};
use moq_mux::container::ts::{Ext, Import};

pub(crate) const PMT: u16 = 0x20;

pub(crate) const CLOCK: u16 = 0x1ff;

pub(crate) const VIDEO: u16 = 0x100;

/// A PAT of 256 sections naming program 1 on [`PMT`], and `entries` network PIDs in each section
/// after the first but the last, which is empty.
pub(crate) fn table(entries: usize) -> Vec<Vec<u8>> {
	(0..=255u8)
		.map(|number| {
			let body = match number {
				0 => vec![0, 1, 0xe0, PMT as u8],
				255 => Vec::new(),
				_ => [0, 0, 0xe0, 0x10].repeat(entries),
			};
			psi::section(psi::PAT_TABLE_ID, 1, 0, number, 255, &body)
		})
		.collect()
}

/// A stream putting that table in force, with a program on it.
pub(crate) fn opening(entries: usize) -> Mux {
	let mut mux = Mux::default();
	for section in table(entries) {
		mux.section(0, &section);
	}
	mux.pmt(PMT, 1, CLOCK, &[(0x02, VIDEO)], 0);
	mux.packet(CLOCK, Flags::pcr(27_000_000));
	mux
}

pub(crate) fn import(program: Option<u16>) -> (Import<Ext>, moq_mux::catalog::Producer<Ext>) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<Ext>::default());
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	if let Some(program) = program {
		import = import.with_program(program);
	}
	(import, catalog)
}
