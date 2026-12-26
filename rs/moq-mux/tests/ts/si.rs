//! When the TS import publishes a service table's snapshots as its sub-tables come and go,
//! on the program clock and a simulated host clock.

use crate::support::psi;
use crate::support::ts_fixture::{Flags, Mux};
use moq_mux::container::ts as catalog;
use moq_mux::container::ts::Import;
use std::task::Poll;
use std::time::Duration;

/// The program clock's step, and one decode batch: 1/32 s, so a second is a whole number.
const SLOT: Duration = Duration::from_micros(31_250);

const SECOND: u64 = 32;

const PCR_PID: u16 = 0x1ff;

/// An import fed one batch per [`SLOT`], and a subscriber counting what it publishes.
struct Source {
	import: Import<catalog::Ext>,
	catalog: moq_mux::catalog::Producer<catalog::Ext>,
	broadcast: moq_net::broadcast::Consumer,
	reader: Option<moq_net::track::Subscriber>,
	mux: Mux,
	slot: u64,
	/// How long the host clock runs per slot: zero for a replay faster than real time.
	host: Duration,
}

impl Source {
	fn new(program: Option<u16>, host: Duration) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default()
				.with_catalog(moq_mux::catalog::hang::Catalog::<catalog::Ext>::default()),
		)
		.unwrap();
		let consumer = broadcast.consume();
		let mut import = Import::new(broadcast, catalog.reserve());
		if let Some(program) = program {
			import = import.with_program(program);
		}
		let mut mux = Mux::default();
		mux.pat(&[(1, 0x20)]).pmt(0x20, 1, PCR_PID, &[], 0);
		Self {
			import,
			catalog,
			broadcast: consumer,
			reader: None,
			mux,
			slot: 0,
			host,
		}
	}

	/// Decode one batch carrying `sections` on `pid`, then let its slot pass. Returns each
	/// snapshot it published of the PID's one table, as the `table_id_extension` of every
	/// sub-table copied into it.
	async fn step(&mut self, pid: u16, sections: impl IntoIterator<Item = Vec<u8>>) -> Vec<Vec<u16>> {
		let ticks = self.slot * SLOT.as_micros() as u64 * 27;
		self.mux.packet(PCR_PID, Flags::pcr(ticks));
		for section in sections {
			self.mux.section(pid, &section);
		}
		self.import.decode_at(&std::mem::take(&mut self.mux.out), None).unwrap();

		if self.reader.is_none()
			&& let Some(tables) = self.catalog.snapshot().ext.mpegts.si.get(&pid)
		{
			let name = &tables.values().next().unwrap().track;
			self.reader = Some(self.broadcast.track(name).unwrap().subscribe(None).await.unwrap());
		}
		let mut snapshots = Vec::new();
		if let Some(reader) = &mut self.reader {
			let waiter = kio::Waiter::noop();
			while let Poll::Ready(group) = reader.poll_recv_group(&waiter) {
				let mut group = group.unwrap().expect("the table's track stays open");
				let mut tables = Vec::new();
				while let Some(frame) = group.read_frame().await.unwrap() {
					// An empty snapshot is one frame holding no sections.
					if !frame.payload.is_empty() {
						tables.push(u16::from_be_bytes([frame.payload[3], frame.payload[4]]));
					}
				}
				snapshots.push(tables);
			}
		}
		self.slot += 1;
		kio::clock::sleep(self.host).await;
		snapshots
	}

	/// Run `slots` batches, each carrying the sections `input` schedules for it. Returns the
	/// slot and sub-tables of every snapshot.
	async fn run(&mut self, pid: u16, slots: u64, input: &[(u64, Vec<u8>)]) -> Vec<(u64, Vec<u16>)> {
		let mut log = Vec::new();
		for slot in 0..slots {
			let sections = input.iter().filter(|(at, _)| *at == slot).map(|(_, s)| s.clone());
			log.extend(self.step(pid, sections).await.into_iter().map(|tables| (slot, tables)));
		}
		log
	}
}

/// A NIT sub-table, whose maximum repetition interval is ten seconds.
fn nit(id: u16) -> Vec<u8> {
	psi::section(0x40, id, 0, 0, 0, &[0, 0, 0, 0])
}

/// An SDT actual sub-table listing `service`, repeated at least every two seconds.
fn sdt(id: u16, version: u8, service: u16) -> Vec<u8> {
	let [hi, lo] = service.to_be_bytes();
	psi::section(0x42, id, version, 0, 0, &[0, 1, 0xff, hi, lo, 0xfc, 0x80, 0])
}

/// Sub-tables whose expiries spread over four seconds publish one snapshot per second of host
/// time, and one as the last goes, however many there are.
#[kio::test]
async fn staggered_expiries_share_one_snapshot_per_debounce() {
	const SPREAD: u64 = 4 * SECOND;
	for host in [SLOT, Duration::ZERO] {
		for count in [1u64, 2, 16, 128, 1024] {
			let mut source = Source::new(None, host);
			let input: Vec<_> = (0..count).map(|id| (id * SPREAD / count, nit(id as u16))).collect();
			let log = source.run(0x10, 15 * SECOND, &input).await;
			let retractions: Vec<_> = log.iter().filter(|(slot, _)| *slot > 10 * SECOND).collect();
			let copied: usize = retractions.iter().map(|(_, tables)| tables.len()).sum();

			let per_slot = count.div_ceil(SPREAD);
			let expected = match (count, host.is_zero()) {
				(1, _) => (1, 0),
				(2, _) => (2, 1),
				// The first expiry, three more seconds, and the empty snapshot.
				(_, false) => (5, 4 * (count - per_slot) - (1 + 2 + 3) * count / 4),
				// No host time passes, so only the first expiry and the empty snapshot.
				(_, true) => (2, count - per_slot),
			};
			assert_eq!(
				(retractions.len(), copied as u64),
				expected,
				"{count} sub-tables, {host:?} per slot"
			);
			assert!(retractions.last().unwrap().1.is_empty());
			assert!(source.catalog.snapshot().ext.mpegts.si.is_empty());
		}
	}
}

/// Each kind of change keeps its own debounce: an update waits out any snapshot, a retraction
/// only another retraction, and one that empties the table waits for nothing.
#[kio::test]
async fn updates_and_retractions_debounce_apart() {
	let input = [(0, nit(1)), (16, nit(2)), (304, nit(3)), (328, nit(4))];
	let log = Source::new(None, SLOT).run(0x10, 22 * SECOND, &input).await;
	assert_eq!(
		log,
		[
			(0, vec![1]),
			// An addition within a second of the last snapshot waits it out.
			(32, vec![1, 2]),
			(304, vec![1, 2, 3]),
			// 1 expires, not held back by the addition just published.
			(321, vec![2, 3]),
			// 4 arrives and 2 expires within a second of that, and share the next.
			(353, vec![3, 4]),
			(625, vec![4]),
			// 4 expires within a second of 3, leaving nothing.
			(649, vec![]),
		]
	);
}

/// An import of one program publishes only the SDT sub-tables listing its service, so the last
/// of those to expire empties the table whatever else is held, and the others retract nothing.
#[kio::test]
async fn a_table_left_without_the_selected_service_empties_at_once() {
	let input = [(0, sdt(1, 0, 1)), (8, sdt(3, 0, 1)), (16, sdt(2, 0, 9))];
	let log = Source::new(Some(1), SLOT).run(0x11, 5 * SECOND, &input).await;
	assert_eq!(log, [(0, vec![1]), (32, vec![1, 3]), (65, vec![3]), (73, vec![])]);
}

/// A sub-table revised to stop listing the selected service no longer counts as one the
/// snapshot carries, so the last that does still empties the table at once.
#[kio::test]
async fn a_revision_without_the_selected_service_is_not_carried() {
	let input = [
		(0, sdt(1, 0, 1)),
		(8, sdt(3, 0, 1)),
		(12, sdt(4, 0, 1)),
		(16, sdt(3, 1, 9)),
	];
	let log = Source::new(Some(1), SLOT).run(0x11, 5 * SECOND, &input).await;
	assert_eq!(log, [(0, vec![1]), (32, vec![1, 4]), (65, vec![4]), (77, vec![])]);
}
