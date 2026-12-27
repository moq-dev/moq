//! What [`Datagrams::poll_ready`] tells a sender that queues its own datagrams

use super::*;

const PAYLOAD: usize = 1000;

fn options(group: &send::Group) -> send::Options<'_> {
	send::Options {
		group: Some(group),
		priority: 0,
	}
}

/// Send in `group` while it is ready, returning how many datagrams that took.
fn fill(pair: &mut Pair, ch: ConnectionHandle, group: &send::Group, waiter: &kio::Waiter) -> usize {
	let mut sent = 0;
	while let Poll::Ready(res) = pair.client_datagrams(ch).poll_ready(waiter, options(group)) {
		res.unwrap();
		let payload = Bytes::from(vec![0; PAYLOAD]);
		pair.client_datagrams(ch).send(payload, options(group)).unwrap();
		sent += 1;
	}
	sent
}

/// A full group waits for its own datagrams to leave, not for those of another, and hears of it
/// once, or of the connection's loss.
#[test]
fn a_waiter_hears_of_room_and_of_loss() {
	let mut pair = Pair::default();
	let (ch, server) = pair.connect();
	let group = pair.client_conn_mut(ch).send_groups().open(0);
	let other = pair.client_conn_mut(ch).send_groups().open(0);

	// However much another group queues.
	let space = pair.client_datagrams(ch).send_buffer_space();
	for _ in 0..2 * space / PAYLOAD {
		let payload = Bytes::from(vec![0; PAYLOAD]);
		pair.client_datagrams(ch).send(payload, options(&other)).unwrap();
	}
	assert!(pair.client_datagrams(ch).send_buffer_space() < 2 * PAYLOAD);
	let parked = Counter::new();
	let sent = fill(&mut pair, ch, &group, &parked);
	assert!((1..=space / PAYLOAD / 2).contains(&sent), "{sent} datagrams");
	assert_eq!(parked.wakes(), 0);

	pair.drive();
	assert_eq!(parked.wakes(), 1);
	let mut received = 0;
	while pair.server_datagrams(server).recv().is_some() {
		received += 1;
	}
	assert!(received > sent);

	let parked = Counter::new();
	assert!(fill(&mut pair, ch, &group, &parked) > 0);
	let now = pair.time;
	pair.client_conn_mut(ch).close(now, VarInt::from_u32(0), String::new());
	assert_eq!(parked.wakes(), 1);
	assert_matches!(
		pair.client_datagrams(ch).poll_ready(&parked, options(&group)),
		Poll::Ready(Err(ConnectionError::LocallyClosed { .. }))
	);
}

/// A sender that waits for room fills a slow link all the same, with a few milliseconds queued.
#[test]
fn waiting_for_room_keeps_a_link_full() {
	const RATE: u64 = 1_000_000;
	let mut pair = Pair::default();
	let (ch, server) = pair.connect();
	let rate = Some(crate::Rate::BytesPerSecond(NonZeroU64::new(RATE).unwrap()));
	let limits = crate::Limits {
		send_rate: rate,
		..Default::default()
	};
	pair.client_conn_mut(ch).set_limits(limits).unwrap();
	let group = pair.client_conn_mut(ch).send_groups().open(0);
	let empty = pair.client_datagrams(ch).send_buffer_space();

	let start = pair.time;
	let end = start.saturating_add(Duration::from_secs(5));
	let (mut received, mut queued) = (0, 0);
	let mut parked = Counter::new();
	fill(&mut pair, ch, &group, &parked);
	while pair.time < end {
		pair.drive_client();
		// Only when woken: a lost wake leaves the link idle.
		if parked.wakes() > 0 {
			parked = Counter::new();
			fill(&mut pair, ch, &group, &parked);
		}
		queued = queued.max(empty - pair.client_datagrams(ch).send_buffer_space());
		pair.drive_server();
		while pair.server_datagrams(server).recv().is_some() {
			received += PAYLOAD as u64;
		}
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup()];
		let step = pair.time.saturating_add(Duration::from_millis(1));
		let next = next.into_iter().flatten().chain([step]).min().unwrap();
		pair.time = pair.time.max(next);
	}
	assert!(received >= RATE * 5 * 9 / 10, "received {received}");
	assert!(queued as u64 <= RATE * 8 / 1000, "queued {queued}");
}
