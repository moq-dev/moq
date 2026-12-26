//! What a program association table costs to read, through each public reader of a transport stream.

use super::fixture::{Flags, Mux};
use super::{Ext, Import, Passthrough, Programs, psi};
use crate::allocation::measure;

const PMT: u16 = 0x20;
const CLOCK: u16 = 0x1ff;
const VIDEO: u16 = 0x100;
/// The packets measured once a table is in force.
const PACKETS: usize = 64;

/// A PAT of 256 sections naming program 1 on [`PMT`], and `entries` network PIDs in each section
/// after the first but the last, which is empty.
fn table(entries: usize) -> Vec<Vec<u8>> {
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
fn opening(entries: usize) -> Mux {
	let mut mux = Mux::default();
	for section in table(entries) {
		mux.section(0, &section);
	}
	mux.pmt(PMT, 1, CLOCK, &[(0x02, VIDEO)], 0);
	mux.packet(CLOCK, Flags::pcr(27_000_000));
	mux
}

/// [`PACKETS`] packets, each repeating the table's empty last section fifteen times.
fn repeats(mux: &mut Mux) -> Vec<u8> {
	mux.out.clear();
	let last = table(0).pop().unwrap().repeat(15);
	for _ in 0..PACKETS {
		mux.section(0, &last);
	}
	assert_eq!(mux.out.len(), PACKETS * 188);
	std::mem::take(&mut mux.out)
}

fn import(program: Option<u16>) -> (Import<Ext>, crate::catalog::Producer<Ext>) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default());
	let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	if let Some(program) = program {
		import = import.with_program(program);
	}
	(import, catalog)
}

/// [`repeats`], each behind a clock that steps back alone and ahead of one a second later, by when
/// no stream has stepped with it: the import reads the PAT ahead to judge each step.
fn stepping(mux: &mut Mux) -> Vec<u8> {
	let repeats = repeats(mux);
	for (at, packet) in repeats.as_chunks::<188>().0.iter().enumerate() {
		let clock = 270_000_000 * (PACKETS - at) as u64;
		mux.packet(CLOCK, Flags::pcr(clock));
		mux.out.extend_from_slice(packet);
		mux.packet(CLOCK, Flags::pcr(clock + 27_000_000));
	}
	std::mem::take(&mut mux.out)
}

/// The bytes each reader allocates over [`repeats`] of a table with `entries` in each section,
/// once a first run of them has given every buffer its size.
fn allocated(entries: usize) -> Vec<(&'static str, usize)> {
	let mut out = Vec::new();
	for (name, program, steps) in [
		("import", None, false),
		("selected", Some(1), false),
		("lookahead", None, true),
	] {
		let mut mux = opening(entries);
		let (mut import, _catalog) = import(program);
		import.decode_at(&mux.out, None).unwrap();
		import.decode_at(&repeats(&mut mux), None).unwrap();
		let data = if steps { stepping(&mut mux) } else { repeats(&mut mux) };
		let (_, usage) = measure(|| import.decode_at(&data, None).unwrap());
		out.push((name, usage.allocated));
	}

	let mut mux = opening(entries);
	let origin = crate::source::produce_origin();
	let mut programs = Programs::new(
		origin,
		moq_net::Path::from_static("multiplex"),
		crate::catalog::Config::default(),
	);
	programs.decode_at(&mux.out, None).unwrap();
	programs.decode_at(&repeats(&mut mux), None).unwrap();
	let data = repeats(&mut mux);
	let (_, usage) = measure(|| programs.decode_at(&data, None).unwrap());
	out.push(("programs", usage.allocated));

	let mut mux = opening(entries);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default());
	let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut passthrough = Passthrough::new(broadcast, catalog.reserve()).unwrap();
	passthrough.decode(&mux.out).unwrap();
	passthrough.decode(&repeats(&mut mux)).unwrap();
	let data = repeats(&mut mux);
	let (_, usage) = measure(|| passthrough.decode(&data).unwrap());
	out.push(("passthrough", usage.allocated));
	out
}

/// A packet repeating part of a table costs what the packet holds, not what the table does.
#[tokio::test(start_paused = true)]
async fn a_repeated_section_costs_the_same_whatever_the_table_holds() {
	assert_eq!(allocated(253), allocated(1));
}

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
			assert!(matches!(err, super::Error::MultiplePrograms { .. }), "{err}");
		}
		import.decode_at(&table(&mut mux, 1, 2, &[(1, PMT)]), None).unwrap();

		let origin = crate::source::produce_origin();
		let mut programs = Programs::new(
			origin,
			moq_net::Path::from_static("multiplex"),
			crate::catalog::Config::default(),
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
	let _clock = crate::clock::mock();
	for (count, fits) in [(128, true), (129, false)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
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
					matches!(&err, crate::container::ts::Error::Mux(err) if matches!(**err, crate::Error::Hang(hang::Error::TooManyRenditions(256)))),
					"{err:?}"
				);
			}
		}
	}
}
