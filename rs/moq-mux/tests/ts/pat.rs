//! What a program association table costs to read, through each public reader of a transport stream.

use crate::support::psi;
use crate::support::ts_fixture::{Flags, Mux};
use crate::support::ts_pat::*;
use moq_mux::container::ts::{Import, Programs};

/// A refused table is refused again whenever it comes round whole, so a caller that reads on past
/// an error keeps hearing of it, and one that may be followed is.
#[tokio::test(start_paused = true)]
async fn a_refused_table_is_refused_at_every_repetition() {
	for last in 0..=1u8 {
		// A table listing each program and its PMT PID in its first section, and nothing in any other.
		let table = |mux: &mut Mux, stream, version, programs: &[(u8, u16)]| {
			for number in 0..=last {
				let listed = if number == 0 { programs } else { &[] };
				let body: Vec<u8> = listed
					.iter()
					.flat_map(|&(n, pid)| [0, n, 0xe0 | (pid >> 8) as u8, pid as u8])
					.collect();
				mux.section(
					0,
					&psi::section(psi::PAT_TABLE_ID, stream, version, number, last, &body),
				);
			}
			std::mem::take(&mut mux.out)
		};
		let mut mux = Mux::default();
		let mut opening = table(&mut mux, 1, 0, &[(1, PMT)]);
		mux.pmt(PMT, 1, CLOCK, &[(0x02, VIDEO)], 0);
		mux.packet(CLOCK, Flags::pcr(27_000_000));
		opening.append(&mut mux.out);

		let (mut import, _catalog) = import(None);
		import.decode_at(&opening, None).unwrap();
		for _ in 0..3 {
			let err = import
				.decode_at(&table(&mut mux, 1, 1, &[(1, PMT), (2, PMT)]), None)
				.unwrap_err();
			assert!(
				matches!(err, moq_mux::container::ts::Error::MultiplePrograms { .. }),
				"{err}"
			);
		}
		import.decode_at(&table(&mut mux, 1, 2, &[(1, PMT)]), None).unwrap();

		let origin = crate::support::produce_origin();
		let mut programs = Programs::new(
			origin,
			moq_net::Path::from_static("multiplex"),
			moq_mux::catalog::Config::default(),
		);
		programs.decode_at(&opening, None).unwrap();
		for _ in 0..3 {
			let err = programs
				.decode_at(&table(&mut mux, 2, 0, &[(1, PMT)]), None)
				.unwrap_err();
			assert!(err.to_string().contains("transport_stream_id"), "{err}");
		}
		// The program refuses this one itself, as no PMT travels on the PAT's PID.
		for _ in 0..3 {
			let err = programs.decode_at(&table(&mut mux, 1, 1, &[(1, 0)]), None).unwrap_err();
			assert!(err.to_string().contains("invalid PMT PID"), "{err}");
		}
		programs.decode_at(&table(&mut mux, 1, 2, &[(1, PMT)]), None).unwrap();
	}
}

/// Importers sharing a catalog, one per program here, list no more streams than it can.
#[test]
fn pmts_listing_257_streams_are_refused() {
	let _clock = crate::support::mock();
	for (count, fits) in [(128, true), (129, false)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let open = |streams: u16| {
			let pids: Vec<(u8, u16)> = (0..streams).map(|i| (0x1b, 0x100 + i)).collect();
			let mut mux = Mux::default();
			mux.pat(&[(1, 0x20)]).pmt(0x20, 1, 0x100, &pids, 0);
			let mut import = Import::new(broadcast.clone(), catalog.reserve());
			import.decode_at(&mux.bytes(), None).map(|()| import)
		};
		let _first = open(128).unwrap();
		let second = open(count);
		match fits {
			true => drop(second.unwrap()),
			false => {
				let err = second.err().unwrap();
				assert!(
					matches!(&err, moq_mux::container::ts::Error::Mux(err) if matches!(**err, moq_mux::Error::Hang(::hang::Error::TooManyRenditions(256)))),
					"{err:?}"
				);
			}
		}
	}
}
