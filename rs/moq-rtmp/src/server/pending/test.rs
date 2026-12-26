use std::net::Ipv4Addr;

use futures_channel::oneshot;
use futures_util::FutureExt;
use rand::RngExt;

use super::*;

/// A handshake that completes with what its sender sends, and fails when it is dropped.
type Client = oneshot::Sender<&'static str>;

fn connect(pending: &mut Pending<&'static str>, ip: IpAddr) -> Client {
	let (client, handshake) = oneshot::channel();
	pending.push(ip, async move { handshake.await.ok() });
	client
}

/// Reap every handshake that has ended, returning the successful ones.
fn drain(pending: &mut Pending<&'static str>) -> Vec<&'static str> {
	let mut done = Vec::new();
	while let Some(Some(outcome)) = pending.next().now_or_never() {
		done.extend(outcome);
	}
	assert_eq!(pending.handshakes.len(), pending.slots.len(), "a slot leaked");
	done
}

fn held(pending: &Pending<&'static str>, ip: IpAddr) -> usize {
	let source = source_key(ip);
	pending.slots.values().filter(|slot| slot.source == source).count()
}

fn host(index: usize) -> IpAddr {
	Ipv4Addr::from_bits(0x0a00_0000 + index as u32).into()
}

fn subnet(prefix: u128, index: usize) -> IpAddr {
	Ipv6Addr::from_bits((0x2001_0db8 << 96) | (prefix << 64) | index as u128).into()
}

/// Fill the table with eight sources at their cap.
fn fill(pending: &mut Pending<&'static str>) -> Vec<Client> {
	let sources = MAX_PENDING_REQUESTS / MAX_PENDING_PER_SOURCE;
	(0..MAX_PENDING_REQUESTS)
		.map(|index| connect(pending, host(index % sources)))
		.collect()
}

#[test]
fn sources_group_by_address_or_ipv6_subnet() {
	assert_eq!(source_key(subnet(1, 1)), source_key(subnet(1, 2)));
	assert_ne!(source_key(subnet(1, 1)), source_key(subnet(2, 1)));
	assert_ne!(source_key(host(1)), source_key(host(2)));
	assert_eq!(source_key("::ffff:10.0.0.1".parse().unwrap()), host(1));
}

#[test]
fn a_flooding_source_only_displaces_itself() {
	for flood in [|_| host(1), |index| subnet(1, index)] {
		let mut pending = Pending::new();
		let publisher = connect(&mut pending, host(0));
		let mut clients: Vec<Client> = (0..1000).map(|index| connect(&mut pending, flood(index))).collect();

		assert!(drain(&mut pending).is_empty());
		assert_eq!(held(&pending, flood(0)), MAX_PENDING_PER_SOURCE);
		let newest = clients.split_off(clients.len() - MAX_PENDING_PER_SOURCE);
		assert!(clients.iter().all(Client::is_canceled), "the oldest go first");
		assert!(!newest.iter().any(Client::is_canceled));

		publisher.send("publisher").unwrap();
		assert_eq!(drain(&mut pending), ["publisher"]);
	}
}

#[test]
fn a_full_table_admits_a_newcomer_over_the_heaviest_source() {
	let mut pending = Pending::new();
	let clients = fill(&mut pending);
	assert!(!clients.iter().any(Client::is_canceled));
	assert_eq!(pending.slots.len(), MAX_PENDING_REQUESTS);

	let publisher = connect(&mut pending, host(100));
	let second = connect(&mut pending, host(101));
	assert!(drain(&mut pending).is_empty());
	assert_eq!(pending.slots.len(), MAX_PENDING_REQUESTS);
	// Every source was tied, so the oldest handshake went, then the oldest of those still tied.
	assert!(clients[0].is_canceled() && clients[1].is_canceled());
	assert!(!clients[2..].iter().any(Client::is_canceled));

	publisher.send("publisher").unwrap();
	second.send("second").unwrap();
	assert_eq!(drain(&mut pending), ["publisher", "second"]);
}

#[test]
fn a_full_table_of_single_connections_evicts_the_oldest() {
	let mut pending = Pending::new();
	let clients: Vec<Client> = (0..MAX_PENDING_REQUESTS)
		.map(|index| connect(&mut pending, host(index)))
		.collect();

	// A second connection makes its source the heaviest, so it displaces its own first.
	let _second = connect(&mut pending, host(50));
	drain(&mut pending);
	assert!(clients[50].is_canceled());
	assert!(!clients[0].is_canceled());

	let _newcomer = connect(&mut pending, host(1000));
	drain(&mut pending);
	assert!(clients[0].is_canceled());
	assert_eq!(clients.iter().filter(|client| client.is_canceled()).count(), 2);
}

#[test]
fn an_ended_handshake_frees_its_slot() {
	let mut pending = Pending::new();
	let mut clients = fill(&mut pending);
	let failed = clients.pop().unwrap();
	let completed = clients.pop().unwrap();

	drop(failed);
	completed.send("completed").unwrap();
	assert_eq!(drain(&mut pending), ["completed"]);
	assert_eq!(held(&pending, host(7)), MAX_PENDING_PER_SOURCE - 1);
	assert_eq!(held(&pending, host(6)), MAX_PENDING_PER_SOURCE - 1);

	// Both sources fit another without displacing anyone.
	clients.push(connect(&mut pending, host(7)));
	clients.push(connect(&mut pending, host(6)));
	assert!(!clients.iter().any(Client::is_canceled));

	drop(clients);
	assert!(drain(&mut pending).is_empty());
	assert!(pending.is_empty());
}

/// Whatever the mix of arrivals and endings, a source only loses a handshake while no other
/// holds more.
#[test]
fn eviction_is_fair_under_churn() {
	kio::clock::sim::run(async {
		let mut rng = kio::clock::rng();
		let mut pending = Pending::new();
		let mut clients: Vec<(IpAddr, Client)> = Vec::new();
		let mut full = 0;
		for _ in 0..2_000 {
			if !clients.is_empty() && rng.random_range(0..8) == 0 {
				clients.swap_remove(rng.random_range(0..clients.len()));
				drain(&mut pending);
			}

			// Squaring skews the arrivals toward a few heavy sources.
			let index = rng.random_range(0..12usize).pow(2) + rng.random_range(0..4usize);
			let ip = host(index);
			full += usize::from(pending.slots.len() == MAX_PENDING_REQUESTS);
			clients.push((ip, connect(&mut pending, ip)));
			drain(&mut pending);

			assert!(pending.slots.len() <= MAX_PENDING_REQUESTS);
			assert!(held(&pending, ip) <= MAX_PENDING_PER_SOURCE);
			let evicted: Vec<IpAddr> = clients
				.extract_if(.., |(_, client)| client.is_canceled())
				.map(|(ip, _)| ip)
				.collect();
			assert!(evicted.len() <= 1);
			assert_eq!(clients.len(), pending.slots.len());
			for victim in evicted {
				let mut counts: HashMap<IpAddr, usize> = HashMap::new();
				for (ip, _) in &clients {
					*counts.entry(*ip).or_default() += 1;
				}
				let before = held(&pending, victim) + 1;
				assert!(counts.values().all(|count| *count <= before));
			}
		}
		assert!(full > 100, "the table was full for only {full} arrivals");
	});
}
