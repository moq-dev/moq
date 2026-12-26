//! What a program association table costs to read, through each public reader of a transport stream.

use super::fixture::{Flags, Mux};
use super::{Ext, Passthrough, Programs};
use crate::allocation::measure;
pub(crate) use crate::test_support::ts_pat::*;

/// The packets measured once a table is in force.
const PACKETS: usize = 64;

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
