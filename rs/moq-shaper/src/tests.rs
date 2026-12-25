use super::*;

const LOCALHOST: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// A config from loopback to `target` that treats nothing.
fn config(target: SocketAddr) -> Config {
	Config {
		bind: LOCALHOST,
		target,
		seed: 3,
		up: Profile::default(),
		down: Profile::default(),
	}
}

/// A profile that only delays.
fn delayed(delay: Duration) -> Profile {
	Profile {
		delay,
		..Default::default()
	}
}

/// A profile that only limits the rate.
fn limited(bits_per_second: u64, burst: u64, queue: Duration) -> Profile {
	Profile {
		rate: Some(Rate {
			bits_per_second,
			burst,
			queue,
		}),
		..Default::default()
	}
}

/// An echo server, a shaper `setup` builds from a config aimed at it, and a
/// client dialing the shaper.
async fn shaped(setup: impl FnOnce(Config) -> Setup) -> (Shaper, UdpSocket) {
	let echo = UdpSocket::bind(LOCALHOST).await.unwrap();
	let target = echo.local_addr().unwrap();
	tokio::spawn(async move {
		let mut buf = vec![0u8; u16::MAX as usize];
		loop {
			let (size, from) = echo.recv_from(&mut buf).await.unwrap();
			echo.send_to(&buf[..size], from).await.unwrap();
		}
	});
	let shaper = Shaper::bind(setup(config(target))).await.unwrap();
	let client = UdpSocket::bind(LOCALHOST).await.unwrap();
	client.connect(shaper.addr()).await.unwrap();
	(shaper, client)
}

async fn setup(seed: u64, up: Profile, down: Profile) -> (Shaper, UdpSocket) {
	shaped(|config| {
		Config {
			seed,
			up,
			down,
			..config
		}
		.into()
	})
	.await
}

/// One link on its own, and what it queues to leave.
fn link(profile: &Profile, options: &Options, stream: u64) -> (Link, mpsc::UnboundedReceiver<Parcel>) {
	let (queue, parcels) = mpsc::unbounded_channel();
	(Link::new(profile, options, 7, stream, Instant::now(), queue), parcels)
}

/// How long after the run started a datagram of `size` bytes arriving at `at` leaves.
fn leaves(link: &mut Link, tally: &Tally, at: Duration, size: usize) -> Option<Duration> {
	let (depart, _) = link.treat(link.start.saturating_add(at), size, tally)?;
	Some(depart - link.start)
}

/// 1000 bytes a second, a kilobyte at once, and a second's queue: three kilobytes at one
/// instant overflow it.
fn narrow(loss: f64) -> Profile {
	Profile {
		loss,
		..limited(8000, 1000, Duration::from_secs(1))
	}
}

/// The gate opens once what the sender offers must overflow the bucket, whatever the gaps
/// between it and whatever loss drew for it: the gate holds the acknowledgments a sender needs
/// to replace a loss. Everything collected is accounted at one instant, on the same seeded
/// stream an ungated link draws from.
#[tokio::test(start_paused = true)]
async fn an_ingress_burst_opens_on_what_the_sender_offers() {
	let socket = Arc::new(UdpSocket::bind(LOCALHOST).await.unwrap());
	for (loss, gap) in [(0.0, 10u64), (1.0, 0), (0.25, 10)] {
		let (mut gated, mut received) = link(&narrow(loss), &Options::default(), 0);
		let (mut plain, _) = link(&narrow(loss), &Options::default(), 0);
		let burst = gated.ingress.arm().unwrap();
		assert!(gated.ingress.arm().is_err(), "armed twice");
		let (tally, ungated) = (Tally::default(), Tally::default());
		let start = gated.start;
		let at = |index| start.saturating_add(Duration::from_secs(index * gap));
		for index in 0..3 {
			assert!(received.try_recv().is_err(), "the gate leaked");
			gated.push(at(index), vec![0; 1000], &socket, LOCALHOST, &tally);
			plain.push(at(index), vec![0; 1000], &socket, LOCALHOST, &ungated);
		}
		burst.completed().await.unwrap();
		let counters = tally.snapshot();
		assert_eq!((counters.lost, counters.overflowed), (0, 1), "loss {loss}");
		for _ in 0..2 {
			assert_eq!(received.try_recv().unwrap().arrived, at(2));
		}
		assert!(received.try_recv().is_err());
		assert_eq!(gated.rng.random::<u64>(), plain.rng.random::<u64>());

		// Past the gate, loss acts again.
		if loss == 1.0 {
			gated.push(at(3), vec![0; 1000], &socket, LOCALHOST, &tally);
			assert_eq!(tally.snapshot().lost, 1);
			assert!(received.try_recv().is_err());
		}
	}
}

/// Dropping a burst releases what it held and lets another arm. One dropped after it selected a
/// datagram, before the gate held it, leaves that datagram to loss.
#[tokio::test(start_paused = true)]
async fn a_cancelled_ingress_burst_leaves_no_trace() {
	let socket = Arc::new(UdpSocket::bind(LOCALHOST).await.unwrap());
	let (mut clean, mut received) = link(&narrow(0.0), &Options::default(), 0);
	let burst = clean.ingress.arm().unwrap();
	let (start, holders) = (clean.start, Arc::strong_count(&socket));
	clean.push(start, vec![0; 1000], &socket, LOCALHOST, &Tally::default());
	assert_eq!(Arc::strong_count(&socket), holders + 1);
	assert!(received.try_recv().is_err());
	drop(burst);
	assert_eq!(Arc::strong_count(&socket), holders);
	clean.push(start, vec![0; 1000], &socket, LOCALHOST, &Tally::default());
	assert!(received.try_recv().is_ok());
	assert!(clean.ingress.arm().is_ok());

	let (mut lossy, mut received) = link(&narrow(1.0), &Options::default(), 0);
	let burst = lossy.ingress.arm().unwrap();
	let tally = Tally::default();
	let state = lossy.ingress.selected(lossy.stream).unwrap();
	drop(burst);
	lossy.gate(&state, start, vec![0; 1000], &socket, LOCALHOST, &tally);
	assert_eq!(tally.snapshot().lost, 1);
	assert!(received.try_recv().is_err(), "a datagram drawn for loss was forwarded");
}

/// A burst holds one flow of a direction with a rate limit, ends when its shaper drops, and is
/// never a chance for loss to act, so a run whose lossy traffic all went through it verifies.
#[tokio::test(start_paused = true)]
async fn an_ingress_burst_selects_one_flow_of_a_running_shaper() {
	let socket = Arc::new(UdpSocket::bind(LOCALHOST).await.unwrap());
	let (mut first, _held) = link(&narrow(0.0), &Options::default(), 0);
	let (mut other, mut received) = link(&narrow(0.0), &Options::default(), 2);
	other.ingress = first.ingress.clone();
	let burst = first.ingress.arm().unwrap();
	let start = first.start;
	first.push(start, vec![0; 1000], &socket, LOCALHOST, &Tally::default());
	other.push(start, vec![0; 1000], &socket, LOCALHOST, &Tally::default());
	assert!(received.try_recv().is_ok(), "another flow was held");
	drop(burst);

	let (shaper, client) = setup(42, narrow(1.0), Profile::default()).await;
	assert!(shaper.burst(ingress::Direction::Down).is_err());
	let burst = shaper.burst(ingress::Direction::Up).unwrap();
	for _ in 0..3 {
		client.send(&[0; 1000]).await.unwrap();
	}
	burst.completed().await.unwrap();
	let stats = shaper.verify().unwrap();
	assert_eq!((stats.up.packets, stats.up.lost), (3, 0));

	let burst = shaper.burst(ingress::Direction::Up).unwrap();
	drop(shaper);
	assert!(burst.completed().await.is_err());
}

/// Send `count` numbered datagrams, then collect whatever echoes back.
async fn round_trip(client: &UdpSocket, count: u32) -> Vec<u32> {
	for i in 0..count {
		client.send(&i.to_be_bytes()).await.unwrap();
	}
	let mut got = Vec::new();
	let mut buf = [0u8; 4];
	while let Ok(Ok(_)) = kio::clock::timeout(Duration::from_millis(200), client.recv(&mut buf)).await {
		got.push(u32::from_be_bytes(buf));
	}
	got
}

#[tokio::test(start_paused = true)]
async fn forwards_both_ways_untouched() {
	let (shaper, client) = setup(1, Profile::default(), Profile::default()).await;
	let got = round_trip(&client, 50).await;
	assert_eq!(got, (0..50).collect::<Vec<_>>());

	let stats = shaper.verify().expect("an empty profile has nothing to apply");
	assert_eq!(stats.up.packets, 50);
	assert_eq!(stats.down.packets, 50);
}

#[tokio::test(start_paused = true)]
async fn a_cut_path_drops_both_ways_until_restored() {
	// The delay holds the datagram already treated on its way up, so the
	// echo comes back while the path is cut.
	let delayed = Profile {
		delay: Duration::from_millis(10),
		..Default::default()
	};
	let (shaper, client) = setup(1, delayed, Profile::default()).await;
	client.send(b"held").await.unwrap();
	while shaper.stats().up.packets == 0 {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}

	let outage = shaper.cut();
	let got = round_trip(&client, 10).await;
	assert!(got.is_empty(), "a cut path delivered {got:?}");
	let stats = shaper.stats();
	assert_eq!(stats.up.packets, 1, "a cut path treated what arrived up: {stats}");
	assert_eq!(stats.down.packets, 0, "a cut path treated the echo: {stats}");

	drop(outage);
	let got = round_trip(&client, 10).await;
	assert_eq!(got, (0..10).collect::<Vec<_>>(), "the restored path lost datagrams");
}

/// On the paused clock, which the in-memory sockets keep from moving while a datagram is
/// in flight, so a quiet window passes only once everything sent was handled.
#[tokio::test(start_paused = true)]
async fn a_held_direction_delivers_in_order_on_release() {
	const TIMEOUT: Duration = Duration::from_secs(10);
	const QUIET: Duration = Duration::from_millis(50);

	/// The next `count` numbered datagrams.
	async fn receive(client: &UdpSocket, count: u32) -> Vec<u32> {
		let mut got = Vec::new();
		let mut buf = [0u8; 4];
		for _ in 0..count {
			kio::clock::timeout(TIMEOUT, client.recv(&mut buf))
				.await
				.expect("an echo timed out")
				.unwrap();
			got.push(u32::from_be_bytes(buf));
		}
		got
	}

	/// Anything that arrives within [`QUIET`].
	async fn leaked(client: &UdpSocket) -> Option<u32> {
		let mut buf = [0u8; 4];
		let leaked = kio::clock::timeout(QUIET, client.recv(&mut buf)).await.ok()?;
		leaked.unwrap();
		Some(u32::from_be_bytes(buf))
	}

	let (shaper, client) = setup(1, Profile::default(), Profile::default()).await;
	let hold = shaper.hold(ingress::Direction::Down);
	for i in 0..10u32 {
		client.send(&i.to_be_bytes()).await.unwrap();
	}
	assert_eq!(leaked(&client).await, None, "a held direction delivered");
	let stats = shaper.stats();
	assert_eq!(
		(stats.up.packets, stats.down.packets),
		(10, 10),
		"a hold still treats what arrives: {stats}"
	);

	// A second hold keeps the direction held past the first's release.
	let again = shaper.hold(ingress::Direction::Down);
	drop(hold);
	assert_eq!(leaked(&client).await, None, "released under a second hold");
	drop(again);
	assert_eq!(
		receive(&client, 10).await,
		(0..10).collect::<Vec<_>>(),
		"the release lost or reordered datagrams"
	);
	for i in 0..5u32 {
		client.send(&i.to_be_bytes()).await.unwrap();
	}
	assert_eq!(receive(&client, 5).await, (0..5).collect::<Vec<_>>());
	assert_eq!(leaked(&client).await, None, "the release duplicated datagrams");
}

#[tokio::test(start_paused = true)]
async fn a_retarget_moves_the_flow_and_ignores_the_old_target() {
	let first = UdpSocket::bind(LOCALHOST).await.unwrap();
	let second = UdpSocket::bind(LOCALHOST).await.unwrap();
	let shaper = Shaper::bind(Config {
		bind: LOCALHOST,
		target: first.local_addr().unwrap(),
		seed: 1,
		up: Profile::default(),
		down: Profile::default(),
	})
	.await
	.unwrap();
	let client = UdpSocket::bind(LOCALHOST).await.unwrap();
	client.connect(shaper.addr()).await.unwrap();
	let mut buf = [0u8; 8];

	client.send(b"before").await.unwrap();
	let (_, flow) = first.recv_from(&mut buf).await.unwrap();

	shaper.retarget(second.local_addr().unwrap()).unwrap();
	client.send(b"after").await.unwrap();
	let (size, from) = second.recv_from(&mut buf).await.unwrap();
	assert_eq!(&buf[..size], b"after");
	assert_eq!(from, flow, "the new target saw a different flow");

	// The old target answering late is no longer part of the path.
	first.send_to(b"stale", flow).await.unwrap();
	second.send_to(b"fresh", flow).await.unwrap();
	let size = client.recv(&mut buf).await.unwrap();
	assert_eq!(&buf[..size], b"fresh");

	let ipv6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 1);
	assert!(shaper.retarget(ipv6).is_err(), "retargeted where no flow can reach");
}

#[tokio::test(start_paused = true)]
async fn a_closed_target_loses_datagrams_until_a_retarget() {
	let dead = UdpSocket::bind(LOCALHOST).await.unwrap();
	let next = UdpSocket::bind(LOCALHOST).await.unwrap();
	let shaper = Shaper::bind(Config {
		bind: LOCALHOST,
		target: dead.local_addr().unwrap(),
		seed: 1,
		up: Profile::default(),
		down: Profile::default(),
	})
	.await
	.unwrap();
	let client = UdpSocket::bind(LOCALHOST).await.unwrap();
	client.connect(shaper.addr()).await.unwrap();
	let mut buf = [0u8; 8];

	client.send(b"before").await.unwrap();
	dead.recv_from(&mut buf).await.unwrap();

	// The flow sends to the closed port, drawing an error on its next receive.
	drop(dead);
	client.send(b"lost").await.unwrap();
	while shaper.stats().up.packets < 2 {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}

	shaper.retarget(next.local_addr().unwrap()).unwrap();
	client.send(b"after").await.unwrap();
	let (size, flow) = kio::clock::timeout(Duration::from_secs(1), next.recv_from(&mut buf))
		.await
		.expect("the retarget never forwarded")
		.unwrap();
	assert_eq!(&buf[..size], b"after");
	next.send_to(b"reply", flow).await.unwrap();
	let size = kio::clock::timeout(Duration::from_secs(1), client.recv(&mut buf))
		.await
		.expect("the reply never arrived")
		.unwrap();
	assert_eq!(&buf[..size], b"reply");
	shaper.verify().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_closed_client_leaves_the_others_forwarding() {
	let (shaper, client) = setup(1, Profile::default(), Profile::default()).await;

	// The echo returns to the closed port, drawing an error on the listening socket.
	let gone = UdpSocket::bind(LOCALHOST).await.unwrap();
	gone.connect(shaper.addr()).await.unwrap();
	gone.send(b"gone").await.unwrap();
	drop(gone);
	while shaper.stats().down.packets < 1 {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}

	let got = round_trip(&client, 10).await;
	assert_eq!(got, (0..10).collect::<Vec<_>>());
	shaper.verify().unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_undelayed_datagram_waits_for_no_timer() {
	let (_shaper, client) = setup(1, Profile::default(), Profile::default()).await;

	// Off a millisecond boundary, where a timer would round up to the next one.
	tokio::time::advance(Duration::from_micros(500)).await;
	let start = Instant::now();
	client.send(b"ping").await.unwrap();
	let mut buf = [0u8; 4];
	client.recv(&mut buf).await.unwrap();

	// A paused clock only moves when every task waits on a timer, so a round
	// trip that took any time slept on one.
	assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn reorder_and_jitter_overtake() {
	let shuffled = Profile {
		delay: Duration::from_millis(20),
		jitter: Duration::from_millis(10),
		reorder: 0.2,
		..Default::default()
	};
	let (shaper, client) = setup(3, shuffled, Profile::default()).await;
	let got = round_trip(&client, 100).await;

	let mut sorted = got.clone();
	sorted.sort();
	assert_eq!(sorted, (0..100).collect::<Vec<_>>(), "reordering lost datagrams");
	assert_ne!(got, sorted, "nothing arrived out of order");

	let stats = shaper.verify().unwrap();
	assert!(stats.up.reordered > 0, "{stats}");
}

#[tokio::test(start_paused = true)]
async fn the_rate_limit_queues_then_drops() {
	// 100 datagrams of 4 bytes is 3200 bits: at 8 kbit/s they need 400ms,
	// and the queue only holds 100ms of it.
	let narrow = Profile {
		rate: Some(Rate {
			bits_per_second: 8_000,
			burst: 8,
			queue: Duration::from_millis(100),
		}),
		..Default::default()
	};
	let (shaper, client) = setup(5, Profile::default(), narrow).await;
	let got = round_trip(&client, 100).await;

	let stats = shaper.verify().unwrap();
	assert!(stats.down.throttled > 0, "{stats}");
	assert!(stats.down.overflowed > 0, "{stats}");
	assert_eq!(got.len() as u64, 100 - stats.down.overflowed);
	// Queued, never reordered: the bottleneck is first in, first out.
	assert!(got.windows(2).all(|pair| pair[0] < pair[1]), "{got:?}");
}

#[test]
fn only_survivors_reach_delay_and_reorder_accounting() {
	for loss in [0.0, 1.0] {
		let profile = Profile {
			delay: Duration::from_millis(20),
			loss,
			reorder: 0.02,
			rate: Some(Rate {
				bits_per_second: 8_000,
				burst: 1,
				queue: Duration::ZERO,
			}),
			..Default::default()
		};
		let now = Instant::now();
		let (queue, _) = mpsc::unbounded_channel();
		let mut link = Link::new(&profile, &Options::default(), 7, 0, now, queue);
		let tally = Tally::default();
		let survivors = (0..1000).filter(|_| link.treat(now, 1, &tally).is_some()).count();
		assert_eq!(survivors, usize::from(loss == 0.0));
		let counts = tally.phases.lock().unwrap();
		assert_eq!(counts[&0].scheduled, survivors as u64);
		let stats = Stats {
			up: tally.snapshot(),
			down: Counters::default(),
			rebinds: 0,
		};
		assert!(unapplied(&phased(&profile, &[], &counts), &stats).is_empty());
	}
}

/// Push `count` numbered datagrams through one link, `spacing` apart, and
/// return each id with its departure, in the order they would be sent.
fn departures(profile: &Profile, options: &Options, count: u32, spacing: Duration) -> (Vec<(u32, Instant)>, Counters) {
	let (queue, _) = mpsc::unbounded_channel();
	let now = Instant::now();
	let mut link = Link::new(profile, options, 7, 0, now, queue);
	let tally = Tally::default();
	let mut sent: Vec<(u32, Instant)> = (0..count)
		.filter_map(|id| Some((id, link.treat(now.saturating_add(spacing * id), 4, &tally)?.0)))
		.collect();
	// Ties leave in arrival order, which is id order here.
	sent.sort_by_key(|&(id, at)| (at, id));
	(sent, tally.snapshot())
}

const GAUSSIAN: Options = Options {
	jitter_model: Jitter::Gaussian,
	batch: None,
	steps: Vec::new(),
};

/// Two clients take turns sending `count` numbered datagrams up the path
/// `setup` builds, and what reaches the target comes back, in order, with
/// how long after the first send it did.
async fn two_clients(setup: impl FnOnce(Config) -> Setup, count: u32) -> Vec<(u32, Duration)> {
	let target = UdpSocket::bind(LOCALHOST).await.unwrap();
	let config = config(target.local_addr().unwrap());
	let shaper = Shaper::bind(setup(config)).await.unwrap();

	let clients = [
		UdpSocket::bind(LOCALHOST).await.unwrap(),
		UdpSocket::bind(LOCALHOST).await.unwrap(),
	];
	let start = Instant::now();
	for id in 0..count {
		let client = &clients[id as usize % 2];
		client.send_to(&id.to_be_bytes(), shaper.addr()).await.unwrap();
	}

	let mut got = Vec::new();
	let mut buf = [0u8; 4];
	while let Ok(Ok(_)) = kio::clock::timeout(Duration::from_millis(500), target.recv_from(&mut buf)).await {
		got.push((u32::from_be_bytes(buf), start.elapsed()));
	}
	got
}

#[tokio::test(start_paused = true)]
async fn a_shared_path_keeps_the_order_across_clients() {
	let jittery = Profile {
		delay: Duration::from_millis(20),
		jitter: Duration::from_millis(10),
		..Default::default()
	};
	let order = |shared: bool| {
		let up = jittery.clone();
		async move {
			let got = two_clients(
				|config| Setup {
					shared,
					up: GAUSSIAN,
					..Config { up, ..config }.into()
				},
				200,
			)
			.await;
			got.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
		}
	};

	// Separate links keep each client's order, but not the order between them.
	let apart = order(false).await;
	let mut sorted = apart.clone();
	sorted.sort();
	assert_eq!(sorted, (0..200).collect::<Vec<_>>(), "a client lost datagrams");
	assert_ne!(
		apart, sorted,
		"separate links kept the order anyway, so this proves nothing"
	);
	for parity in 0..2 {
		assert!(apart.iter().filter(|&&id| id % 2 == parity).is_sorted());
	}

	assert_eq!(
		order(true).await,
		(0..200).collect::<Vec<_>>(),
		"a shared path reordered"
	);
}

/// Send `count` numbered datagrams `spacing` apart, and collect what echoes
/// back with when it did, alongside when each was sent.
async fn paced(client: &UdpSocket, count: u32, spacing: Duration) -> (Vec<Instant>, Vec<(u32, Instant)>) {
	let send = async {
		let mut sent = Vec::new();
		for id in 0..count {
			sent.push(Instant::now());
			client.send(&id.to_be_bytes()).await.unwrap();
			kio::clock::sleep(spacing).await;
		}
		sent
	};
	let receive = async {
		let mut got = Vec::new();
		let mut buf = [0u8; 4];
		while let Ok(Ok(_)) = kio::clock::timeout(Duration::from_millis(500), client.recv(&mut buf)).await {
			got.push((u32::from_be_bytes(buf), Instant::now()));
		}
		got
	};
	tokio::join!(send, receive)
}

fn batched(count: usize, window: Duration) -> Options {
	Options {
		batch: Some(Batch { count, window }),
		..Default::default()
	}
}

#[tokio::test(start_paused = true)]
async fn a_batch_releases_on_count_and_on_the_window() {
	let socket = Arc::new(UdpSocket::bind(LOCALHOST).await.unwrap());
	let ms = |ms| Duration::from_millis(ms);
	let now = Instant::now();
	let parcel = |at: Instant| Parcel {
		arrived: at,
		at,
		delayed: false,
		datagram: Vec::new(),
		socket: socket.clone(),
		dest: LOCALHOST,
	};
	let batch = Batch {
		count: 3,
		window: ms(160),
	};
	let tally = Tally::default();
	let mut held = Held::default();
	let mut ready = Vec::new();

	held.hold(batch, parcel(now), &mut ready, &tally);
	held.hold(batch, parcel(now.saturating_add(ms(10))), &mut ready, &tally);
	assert!(ready.is_empty(), "a partial batch leaked");
	assert_eq!(
		held.closes,
		Some(now.saturating_add(ms(160))),
		"the window counts from the first arrival"
	);

	held.hold(batch, parcel(now.saturating_add(ms(20))), &mut ready, &tally);
	let leaves: Vec<Instant> = ready.drain(..).map(|parcel| parcel.at).collect();
	assert_eq!(
		leaves,
		[now.saturating_add(ms(20)); 3],
		"a full batch leaves together, as the latest would"
	);
	assert_eq!(
		tally.snapshot().delayed,
		2,
		"the datagram that filled it waited for nothing"
	);

	// The window closes a batch that never fills, and nothing in it leaves sooner.
	held.hold(batch, parcel(now.saturating_add(ms(30))), &mut ready, &tally);
	let closes = held.closes.unwrap();
	assert_eq!(closes, now.saturating_add(ms(190)));
	held.release(closes, &mut ready, &tally);
	assert_eq!(ready.iter().map(|parcel| parcel.at).collect::<Vec<_>>(), [closes]);
	assert_eq!(tally.snapshot().delayed, 3);
	ready.clear();

	// A datagram that arrives after the window closed, before its timer fired,
	// starts the next batch rather than joining the closed one.
	held.hold(batch, parcel(now.saturating_add(ms(200))), &mut ready, &tally);
	let closes = held.closes.unwrap();
	held.hold(batch, parcel(closes.saturating_add(ms(1))), &mut ready, &tally);
	assert_eq!(ready.iter().map(|parcel| parcel.at).collect::<Vec<_>>(), [closes]);
	assert_eq!(held.parcels.len(), 1, "the late datagram joined the closed batch");
	assert_eq!(held.closes, Some(closes.saturating_add(ms(1)).saturating_add(ms(160))));
	assert_eq!(tally.snapshot().delayed, 4);
	assert_eq!(tally.batched.load(Ordering::Relaxed), 4);

	// Behind a delay longer than the window, a lone datagram leaves when the
	// delay says: the batch held nothing, whatever `delayed` counts.
	ready.clear();
	let mut held = Held::default();
	let tally = Tally::default();
	let late = Parcel {
		at: now.saturating_add(ms(1000)),
		delayed: true,
		..parcel(now)
	};
	held.hold(batch, late, &mut ready, &tally);
	held.release(held.closes.unwrap(), &mut ready, &tally);
	assert_eq!(ready[0].at, now.saturating_add(ms(1000)));
	assert_eq!(tally.batched.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn a_batch_releases_datagrams_together() {
	let (shaper, client) = shaped(|config| Setup {
		up: batched(7, Duration::from_millis(160)),
		..config.into()
	})
	.await;

	// Three full batches, each filled well inside its window.
	let (_, got) = paced(&client, 21, Duration::from_millis(10)).await;
	assert_eq!(
		got.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
		(0..21).collect::<Vec<_>>()
	);

	let batches: Vec<&[(u32, Instant)]> = got.chunks(7).collect();
	for batch in &batches {
		let spread = batch[6].1 - batch[0].1;
		assert!(
			spread < Duration::from_millis(15),
			"a batch arrived spread over {spread:?}"
		);
	}
	for pair in batches.windows(2) {
		let gap = pair[1][0].1 - pair[0][0].1;
		assert!(gap > Duration::from_millis(40), "two batches arrived {gap:?} apart");
	}

	let stats = shaper.verify().unwrap();
	assert_eq!(
		stats.up.delayed, 18,
		"every datagram but the last of each batch waits: {stats}"
	);
}

#[tokio::test(start_paused = true)]
async fn a_shared_batch_fills_from_every_client() {
	// Three datagrams from each of two clients, into batches of six: only a
	// shared path fills one, and separate links wait out the window.
	let window = Duration::from_millis(300);
	for shared in [true, false] {
		let got = two_clients(
			|config| Setup {
				shared,
				up: batched(6, window),
				..config.into()
			},
			6,
		)
		.await;
		assert_eq!(got.len(), 6);
		let last = got.iter().map(|&(_, after)| after).max().unwrap();
		assert_eq!(
			last < window / 2,
			shared,
			"shared {shared}: the batch left after {last:?}"
		);
	}
}

#[test]
fn a_batch_that_never_held_anything_is_unapplied() {
	let setup = Setup {
		up: batched(7, Duration::from_millis(160)),
		..config(LOCALHOST).into()
	};
	let quiet = |packets| Stats {
		up: Counters {
			packets,
			..Default::default()
		},
		..Default::default()
	};

	// (1/7)^2 is 2%: two datagrams through batches of seven prove nothing.
	assert!(!unbatched(&setup, &quiet(2), 0));
	// (1/7)^10 is 4e-9: ten datagrams a batch never held means no batch.
	assert!(unbatched(&setup, &quiet(10), 0));
	assert!(!unbatched(&setup, &quiet(10), 6));

	// A delay the profile gave is not a batch holding anything.
	let mut delayed = quiet(10);
	delayed.up.delayed = 10;
	assert!(unbatched(&setup, &delayed, 0));
}

fn stepped(steps: Vec<Step>) -> Options {
	Options {
		steps,
		..Default::default()
	}
}

#[tokio::test(start_paused = true)]
async fn a_live_rate_change_applies_from_then_on() {
	let ms = Duration::from_millis;
	let limited = Profile {
		rate: Some(Rate {
			bits_per_second: 8000,
			burst: 1000,
			queue: Duration::from_secs(10),
		}),
		..Default::default()
	};
	let (shaper, client) = setup(1, limited, Profile::default()).await;
	// How far apart two datagrams sent together arrive, the first taking the whole burst.
	let spacing = async || {
		kio::clock::sleep(Duration::from_secs(10)).await;
		let mut buf = [0u8; 1000];
		client.send(&buf).await.unwrap();
		client.send(&buf).await.unwrap();
		client.recv(&mut buf).await.unwrap();
		let first = Instant::now();
		client.recv(&mut buf).await.unwrap();
		first.elapsed()
	};

	assert_eq!(spacing().await, ms(1000));
	shaper.rerate(ingress::Direction::Up, 80_000).unwrap();
	assert!(
		shaper.verify().is_err(),
		"passed with no datagram since the rate changed"
	);
	assert_eq!(spacing().await, ms(100));
	shaper.rerate(ingress::Direction::Up, 8000).unwrap();
	assert_eq!(spacing().await, ms(1000));
	shaper.verify().unwrap();

	let refused = |direction, rate, why| {
		let err = format!("{:#}", shaper.rerate(direction, rate).expect_err(why));
		assert!(err.contains(why), "{err}");
	};
	kio::clock::sleep(ms(1)).await;
	refused(ingress::Direction::Up, 0, "a rate limit of zero passes nothing");
	refused(ingress::Direction::Up, 8000, "changes nothing");
	refused(
		ingress::Direction::Down,
		8000,
		"a rate limit the direction does not have",
	);
	assert!(
		shaper.burst(ingress::Direction::Up).is_err(),
		"burst a rate that changed"
	);
}

/// The rate limit counts the datagram itself against its burst, and one wider than the traffic
/// passes everything at once.
#[test]
fn a_rate_limit_holds_only_what_exceeds_its_burst() {
	let secs = Duration::from_secs;
	for (profile, expected, throttled) in [
		(limited(8000, 1000, secs(1)), [Some(secs(0)), Some(secs(1)), None], 1),
		(
			limited(8000, 2000, secs(1)),
			[Some(secs(0)), Some(secs(0)), Some(secs(1))],
			1,
		),
		(limited(1_000_000_000_000, 1 << 20, secs(0)), [Some(secs(0)); 3], 0),
	] {
		let (mut link, _) = link(&profile, &Options::default(), 0);
		let tally = Tally::default();
		let left = [(); 3].map(|()| leaves(&mut link, &tally, secs(0), 1000));
		assert_eq!(left, expected, "{profile:?}");
		assert_eq!(tally.snapshot().throttled, throttled, "{profile:?}");
	}
}

/// An impairment's silence only fails a run once it is implausible for the traffic it could
/// have acted on: loss is charged what was exposed to it, delay and reorder what survived it,
/// and each phase its own datagrams.
#[test]
fn silence_is_only_a_failure_once_it_is_implausible() {
	let quiet = Stats::default();
	let phases = |profile: &Profile, steps: &[Step], counts: &[(u64, u64)]| {
		let counts = counts
			.iter()
			.map(|&(exposed, scheduled)| Treated { exposed, scheduled })
			.enumerate()
			.collect();
		phased(profile, steps, &counts)
	};
	let lossy = |loss| Profile {
		loss,
		..Default::default()
	};
	let shuffled = Profile {
		loss: 0.05,
		reorder: 0.02,
		..delayed(Duration::from_millis(20))
	};
	let off = [Step {
		at: Duration::from_millis(100),
		loss: Some(0.0),
		..Default::default()
	}];
	for (phases, expected) in [
		// 0.95^20 is about a third, so proves nothing, and 0.95^1000 about 5e-23.
		(phases(&lossy(0.05), &[], &[(20, 20)]), &[][..]),
		(phases(&lossy(0.05), &[], &[(1000, 1000)]), &["loss"]),
		// A delay acts on every datagram, so one is enough.
		(phases(&delayed(Duration::from_millis(10)), &[], &[(1, 1)]), &["delay"]),
		// The loss stepped off for a thousand datagrams, or was on for them.
		(phases(&lossy(0.02), &off, &[(1, 1), (1000, 1000)]), &[]),
		(phases(&lossy(0.02), &off, &[(1000, 1000), (1, 1)]), &["loss"]),
	] {
		assert_eq!(unapplied(&phases, &quiet), expected);
	}
	let mut acted = quiet;
	acted.down.lost = 1;
	assert!(unapplied(&phases(&lossy(0.05), &[], &[(1000, 1000)]), &acted).is_empty());

	// Of 499 datagrams only the 436 survivors could skip the delay: 0.98^436 is above 1e-4.
	let mut survivors = phases(&shuffled, &[], &[(258, 209)]);
	survivors.extend(phases(&shuffled, &[], &[(241, 227)]));
	acted.down.delayed = 436;
	assert!(unapplied(&survivors, &acted).is_empty());
}

/// Whatever the delay, sigma and spacing, gaussian jitter only varies the spacing: nothing
/// leaves before it arrived or before the datagram in front, unless a reorder sends it ahead.
/// The same seed makes the same decisions.
#[test]
fn gaussian_jitter_is_a_queue() {
	let ms = Duration::from_millis;
	for delay in [ms(1), ms(5), ms(40)] {
		for jitter in [ms(1), ms(5), ms(50)] {
			for spacing in [ms(0), ms(5), ms(20)] {
				let label = format!("{delay:?} {jitter:?} {spacing:?}");
				let profile = Profile {
					jitter,
					..delayed(delay)
				};
				let (sent, counters) = departures(&profile, &GAUSSIAN, 500, spacing);
				assert!(sent.iter().map(|&(id, _)| id).eq(0..500), "{label}: reordered");
				assert_eq!((counters.reordered, counters.delayed), (0, 500), "{label}");
				let first = sent[0].1;
				let gaps: Vec<Duration> = sent.windows(2).map(|pair| pair[1].1 - pair[0].1).collect();
				assert!(gaps.iter().any(|&gap| gap > spacing), "{label}: nothing fell behind");
				if !spacing.is_zero() {
					assert!(gaps.iter().any(|&gap| gap < spacing), "{label}: nothing closed up");
					// The queue never runs ahead of the arrivals.
					let last = sent[499].1 - first;
					assert!(
						last.saturating_add(delay + jitter * 10) >= spacing * 499,
						"{label}: left early"
					);
				}

				let everything = Profile {
					loss: 0.05,
					reorder: 0.05,
					..profile
				};
				let run = || {
					let (sent, counters) = departures(&everything, &GAUSSIAN, 500, spacing);
					let start = sent.iter().map(|&(_, at)| at).min().unwrap();
					let offsets: Vec<_> = sent.iter().map(|&(id, at)| (id, at - start)).collect();
					(offsets, counters)
				};
				let (offsets, counters) = run();
				assert_eq!(
					(offsets.clone(), counters),
					run(),
					"{label}: the seed decided otherwise"
				);
				assert!(counters.lost > 0 && counters.reordered > 0, "{label}: {counters}");
				// A reorder leaves on arrival, so it passes only what is still held by then.
				if spacing < delay {
					assert!(
						!offsets.iter().map(|&(id, _)| id).is_sorted(),
						"{label}: a reorder never overtook"
					);
				}
			}
		}
	}
}

/// Loss and jitter act end to end: the seed picks which datagrams they hit, and only uniform
/// jitter overtakes.
#[tokio::test(start_paused = true)]
async fn the_seed_and_the_jitter_model_decide_what_arrives() {
	let lossy = |seed| async move {
		let profile = Profile {
			loss: 0.3,
			..Default::default()
		};
		let (shaper, client) = setup(seed, profile, Profile::default()).await;
		let got = round_trip(&client, 200).await;
		let stats = shaper.verify().unwrap();
		assert_eq!(got.len() as u64, 200 - stats.up.lost);
		(got, stats)
	};
	assert_eq!(
		lossy(7).await,
		lossy(7).await,
		"the same seed dropped different datagrams"
	);
	assert_ne!(lossy(7).await.0, lossy(8).await.0, "a different seed dropped the same");

	// The sigma is past the delay, which only the gaussian, clamped at zero, allows.
	for (options, jitter) in [(Options::default(), 10), (GAUSSIAN, 30)] {
		let model = options.jitter_model;
		let up = Profile {
			jitter: Duration::from_millis(jitter),
			..delayed(Duration::from_millis(20))
		};
		let (shaper, client) = shaped(|config| Setup {
			up: options,
			..Config { up, ..config }.into()
		})
		.await;
		let mut got = round_trip(&client, 100).await;
		assert_eq!(got.is_sorted(), model == Jitter::Gaussian, "{model:?}");
		got.sort();
		assert_eq!(got, (0..100).collect::<Vec<_>>(), "{model:?} lost datagrams");
		let stats = shaper.verify().unwrap();
		assert_eq!((stats.up.reordered, stats.up.delayed), (0, 100), "{model:?}");
	}
}

/// A setup that would impair nothing, or not what it says, is refused at startup.
#[tokio::test(start_paused = true)]
async fn unworkable_setups_are_refused() {
	let ms = Duration::from_millis;
	let jittery = |delay, jitter| Profile {
		jitter,
		..delayed(delay)
	};
	let step = |secs| Step {
		at: Duration::from_secs(secs),
		..Default::default()
	};
	let lossy = |secs| Step {
		loss: Some(0.1),
		..step(secs)
	};
	let clean = Profile::default;
	let undelayed = Profile {
		reorder: 0.1,
		..clean()
	};
	for (profile, options, why) in [
		(jittery(ms(5), ms(10)), Options::default(), "exceeds delay"),
		(undelayed, Options::default(), "needs a delay to overtake"),
		// With no delay, `verify` could never tell the jitter acted.
		(jittery(ms(0), ms(5)), GAUSSIAN, "needs a delay to vary"),
		(clean(), batched(0, ms(10)), "a batch of 0 never holds"),
		(clean(), batched(1, ms(10)), "a batch of 1 never holds"),
		(clean(), batched(7, ms(0)), "no window never holds"),
		(clean(), stepped(vec![lossy(60), lossy(30)]), "steps go in order"),
		(clean(), stepped(vec![lossy(0)]), "a step at zero"),
		(clean(), stepped(vec![step(30)]), "changes nothing"),
		// Restating the value already in force changes nothing either.
		(
			clean(),
			stepped(vec![lossy(30), lossy(60)]),
			"the step at 60s changes nothing",
		),
		(
			clean(),
			stepped(vec![Step {
				bits_per_second: Some(1_000_000),
				..step(30)
			}]),
			"a rate limit the direction does not have",
		),
		// Reached by a step rather than at the start.
		(
			delayed(ms(5)),
			stepped(vec![Step {
				jitter: Some(ms(10)),
				..step(30)
			}]),
			"exceeds delay",
		),
	] {
		let setup = Setup {
			down: options,
			..Config {
				down: profile,
				..config(LOCALHOST)
			}
			.into()
		};
		let err = Shaper::bind(setup)
			.await
			.err()
			.unwrap_or_else(|| panic!("accepted: {why}"));
		assert!(format!("{err:#}").contains(why), "{err:#}");
	}
}

/// Each step changes what it names from its own time on, until a later one puts it back.
#[test]
fn each_step_applies_at_its_own_time() {
	let ms = Duration::from_millis;
	let options = stepped(vec![
		Step {
			at: ms(100),
			delay: Some(ms(60)),
			..Default::default()
		},
		Step {
			at: ms(200),
			delay: Some(ms(5)),
			loss: Some(1.0),
			..Default::default()
		},
		Step {
			at: ms(300),
			loss: Some(0.0),
			..Default::default()
		},
		// Past what the clock can hold, so the run never reaches it.
		Step {
			at: Duration::MAX,
			delay: Some(ms(90)),
			..Default::default()
		},
	]);
	let (mut link, _) = link(&delayed(ms(5)), &options, 0);
	for (at, delay) in [
		(0, Some(5)),
		(99, Some(5)),
		(100, Some(60)),
		(199, Some(60)),
		(200, None),
		(299, None),
		(300, Some(5)),
		(1000, Some(5)),
	] {
		for _ in 0..100 {
			let left = leaves(&mut link, &Tally::default(), ms(at), 16);
			assert_eq!(left, delay.map(|delay| ms(at + delay)), "at {at}ms");
		}
	}
}

/// A rate step serves the new rate behind what is already queued: the bucket is empty once the
/// last queued datagram leaves, so the next refills from there and never overtakes it.
#[test]
fn a_rate_step_keeps_the_order_and_serves_the_new_rate() {
	let ms = Duration::from_millis;
	for (profile, to, arrivals) in [
		// 1000 bytes take a second, then two. The burst lets three out at once.
		(
			limited(8000, 3000, ms(6000)),
			4000,
			&[
				(0, Some(0)),
				(0, Some(0)),
				(0, Some(0)),
				(0, Some(1000)),
				(0, Some(2000)),
				(0, Some(3000)),
				(500, Some(5000)),
				// A 6.5s wait overflows the 6s queue.
				(500, None),
				(2000, Some(7000)),
			][..],
		),
		// Then half a second, behind the one leaving at 2s.
		(
			limited(8000, 1000, ms(10_000)),
			16_000,
			&[
				(0, Some(0)),
				(0, Some(1000)),
				(0, Some(2000)),
				(500, Some(2500)),
				(500, Some(3000)),
			],
		),
	] {
		let options = stepped(vec![Step {
			at: ms(500),
			bits_per_second: Some(to),
			..Default::default()
		}]);
		let (mut link, _) = link(&profile, &options, 0);
		let tally = Tally::default();
		for &(at, expected) in arrivals {
			let left = leaves(&mut link, &tally, ms(at), 1000);
			assert_eq!(left, expected.map(ms), "to {to} at {at}ms");
		}
	}
}

/// A run verifies only once some datagram saw the profile before the first step and after each.
#[tokio::test(start_paused = true)]
async fn a_phase_no_datagram_saw_is_unapplied() {
	let ms = Duration::from_millis;
	const PHASES: [&str; 3] = [
		"the up profile before its step at 100ms",
		"the up step at 100ms",
		"the up step at 200ms",
	];
	for (sent, unseen) in [
		(&[0, 110, 210][..], &[][..]),
		(&[0, 110], &[2]),
		(&[0, 250], &[1]),
		(&[250], &[0, 1]),
	] {
		let to = |at, delay| Step {
			at: ms(at),
			delay: Some(ms(delay)),
			..Default::default()
		};
		let (shaper, client) = shaped(|config| Setup {
			up: stepped(vec![to(100, 60), to(200, 5)]),
			..Config {
				up: delayed(ms(5)),
				..config
			}
			.into()
		})
		.await;
		let start = Instant::now();
		for &at in sent {
			kio::clock::sleep_until(start.saturating_add(ms(at))).await;
			client.send(&[0]).await.unwrap();
			client.recv(&mut [0]).await.unwrap();
			let took = start.elapsed() - ms(at);
			assert_eq!(took >= ms(60), at == 110, "at {at}ms: took {took:?}");
		}
		let verdict = shaper.verify().map_err(|err| format!("{err:#}"));
		assert_eq!(verdict.is_ok(), unseen.is_empty(), "{sent:?}: {verdict:?}");
		let err = verdict.err().unwrap_or_default();
		for (index, phase) in PHASES.iter().enumerate() {
			assert_eq!(err.contains(phase), unseen.contains(&index), "{sent:?}: {err}");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_live_rate_change_ahead_of_a_step_is_refused() {
	let (shaper, _client) = shaped(|config| Setup {
		up: stepped(vec![Step {
			at: Duration::from_secs(60),
			bits_per_second: Some(4000),
			..Default::default()
		}]),
		..Config {
			up: narrow(0.0),
			..config
		}
		.into()
	})
	.await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	let err = shaper.rerate(ingress::Direction::Up, 16_000).expect_err("out of order");
	assert!(format!("{err:#}").contains("steps go in order"), "{err:#}");
	kio::clock::sleep(Duration::from_secs(60)).await;
	shaper.rerate(ingress::Direction::Up, 16_000).unwrap();
}

/// The window releases a batch that never fills, counted from its first arrival.
#[tokio::test(start_paused = true)]
async fn the_window_releases_a_batch_that_never_fills() {
	let window = Duration::from_millis(80);
	let (shaper, client) = shaped(|config| Setup {
		up: batched(100, window),
		..config.into()
	})
	.await;
	let (sent, got) = paced(&client, 3, Duration::ZERO).await;
	assert_eq!(got.len(), 3);
	assert!(got[0].1 - sent[0] >= window);
	assert_eq!(shaper.verify().unwrap().up.delayed, 3);
}
