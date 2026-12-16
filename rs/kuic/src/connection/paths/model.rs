//! A path changes address while packets on either side of the migration may still
//! be acknowledged or lost. Recompute both flight counters from the packet ledger.

use super::*;
use crate::connection::{route::One, sent_packets::MAX_ACK_ONLY};
use kla::{Disabled, Explore, Machine};
use rand::{SeedableRng, rngs::StdRng};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Data,
	Padding,
	AckOnly,
	RemoveFirst,
	RemoveLast,
	Migrate,
	Discard,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct History(Vec<Event>);

impl Machine for History {
	type Event = Event;
	type Output = ();
	fn step(&mut self, e: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(e);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let now = Instant::ZERO;
		let mut rng = StdRng::seed_from_u64(0);

		let addr = SocketAddr::from(([127, 0, 0, 1], 443));
		let data = PathData::new(addr, true, Some(1400), 0, now, 0, &transport::Config::default());
		let mut path = Path::<One>::new(
			data,
			NumberSpaces::with_handshake(now),
			PacketNumberFilter::new(&mut rng),
			(),
		);
		let mut last = None;
		for &e in &self.0 {
			let space = &mut path.spaces[SpaceId::Data];
			match e {
				Event::Data | Event::Padding | Event::AckOnly => {
					let predicted = path.packet_number_filter.peek(space);
					let pn = path.packet_number_filter.allocate(&mut rng, space);
					assert_eq!(predicted, pn);
					assert!(last.is_none_or(|n| pn > n));
					last = Some(pn);
					path.sent(
						SpaceId::Data,
						pn,
						SentPacket {
							path_generation: path.data.generation(),
							time_sent: now,
							size: if e == Event::AckOnly { 0 } else { 1200 + pn as u16 },
							ack_eliciting: e == Event::Data,
							congestion: None,
							largest_acked: None,
							retransmits: Default::default(),
							stream_frames: Default::default(),
							bandwidth_probe: false,
							ecn: false,
						},
					);
				}
				Event::Migrate => {
					let new = PathData::from_previous(SocketAddr::from(([127, 0, 0, 2], 443)), &path.data, 1);
					assert!(!new.validated && new.challenge.is_none() && new.total_sent == 0 && new.total_recvd == 0);
					assert_eq!(new.current_mtu(), path.data.current_mtu());
					path.prev = Some(Box::new((
						ConnectionId::new(&[1]),
						std::mem::replace(&mut path.data, new),
					)));
				}
				Event::RemoveFirst | Event::RemoveLast => {
					let n = if e == Event::RemoveFirst {
						space.sent_packets.range(..).next().map(|(n, _)| n)
					} else {
						space.sent_packets.last()
					};
					if let Some(n) = n {
						let packet = space.sent_packets.remove(n).unwrap();
						assert!(space.sent_packets.remove(n).is_none());
						path.remove_in_flight(&packet);
					}
				}
				Event::Discard => {
					for packet in space.discard().into_values() {
						path.remove_in_flight(&packet);
					}
				}
			}
			let space = &path.spaces[SpaceId::Data];
			for data in path.prev.iter().map(|p| &p.1).chain([&path.data]) {
				let packets = space
					.sent_packets
					.range(..)
					.map(|(_, p)| p)
					.filter(|p| p.path_generation == data.generation());
				let (bytes, eliciting) = packets.fold((0, 0), |(b, a), p| {
					(b + u64::from(p.size), a + u64::from(p.ack_eliciting))
				});
				assert_eq!((data.in_flight.bytes, data.in_flight.ack_eliciting), (bytes, eliciting));
			}
			assert_eq!(
				space.has_in_flight(),
				space.sent_packets.range(..).any(|(_, p)| p.size > 0)
			);
		}
		Ok(())
	}
}

impl Explore for History {
	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		if self.0.len() < 5 {
			out.extend([Data, Padding, AckOnly, RemoveFirst, RemoveLast, Discard]);
			if !self.0.contains(&Migrate) {
				out.push(Migrate);
			}
		}
	}
	fn quiet(&self) -> Result<(), &'static str> {
		assert_eq!(self.0.len(), 5);
		Ok(())
	}
}

#[test]
fn migration_conserves_flight() {
	use Event::*;
	kla::checker(History::default()).check().unwrap();
	assert!(
		kla::checker(History::default())
			.find(|s, _| s.0 == [Data, Migrate, Padding, RemoveFirst, Discard])
			.unwrap()
			.is_some()
	);
}

/// An ACK padded to the MTU counts against its original address until
/// forgotten. The next address can fill the ACK-only ring before validation.
#[test]
fn forget_padded_ack_after_migration() {
	use Event::*;
	let mut history = vec![Padding, Migrate];
	history.extend(std::iter::repeat_n(AckOnly, MAX_ACK_ONLY));
	History(history).invariant().unwrap();
}

/// Check all ACK/loss sequences through the first three retries and subsequent
/// binary-search steps. A new path can inherit only the confirmed MTU.
#[test]
fn mtu_search_survives_migration() {
	use super::MtuDiscovery;
	let mut saw_growth = false;
	let mut saw_retry = false;
	for schedule in 0..1_u16 << 10 {
		let mut search = MtuDiscovery::new(1200, 1200, Default::default());
		search.on_peer_max_udp_payload_size_received(1397);
		let mut last_lost = None;
		for pn in 0..10 {
			let Some(size) = search.poll_transmit(Instant::ZERO) else {
				break;
			};
			let confirmed = search.current_mtu();
			assert!(confirmed < size && size <= 1397);
			saw_retry |= last_lost == Some(size);
			search.on_probe_sent(pn, size);
			assert_eq!(search.in_flight_mtu_probe(SpaceId::Data), Some(pn));
			assert!(!search.on_acked(SpaceId::Handshake, pn, size));
			let fork = search.fork();
			assert_eq!(fork.in_flight_mtu_probe(SpaceId::Data), None);
			assert_eq!(fork.current_mtu(), confirmed);
			if schedule & (1 << pn) == 0 {
				last_lost = Some(size);
				search.on_probe_lost();
				assert_eq!(search.current_mtu(), confirmed);
			} else {
				assert!(search.on_acked(SpaceId::Data, pn, size));
				assert_eq!(search.current_mtu(), size);
				last_lost = None;
				saw_growth = true;
			}
			assert_eq!(search.in_flight_mtu_probe(SpaceId::Data), None);
		}
	}
	assert!(saw_retry && saw_growth);
}
