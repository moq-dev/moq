//! Live heap per reader of one track served through a front.
//!
//! A publisher session feeds a relay origin, whose front serves `readers` plain subscribers.
//! Prints the live bytes and allocations each reader adds, before and after it reads groups.
//!
//! With `READERS GROUPS` it only delivers that many groups, for `perf stat` to count.
//!
//! Run with `cargo run --release -p moq-net --features async --example front-memory`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

use moq_net::{Client, Server, Timestamp, Version, frame::Frame, origin, track, transport::memory};

struct Counting;

static BYTES: AtomicIsize = AtomicIsize::new(0);
static BLOCKS: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call forwards to `System` unchanged; the counters touch no allocation.
unsafe impl GlobalAlloc for Counting {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		BYTES.fetch_add(layout.size() as isize, Relaxed);
		BLOCKS.fetch_add(1, Relaxed);
		// SAFETY: the caller upholds `alloc`'s contract.
		unsafe { System.alloc(layout) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		BYTES.fetch_sub(layout.size() as isize, Relaxed);
		BLOCKS.fetch_sub(1, Relaxed);
		// SAFETY: the caller upholds `dealloc`'s contract.
		unsafe { System.dealloc(ptr, layout) }
	}
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live() -> (isize, isize) {
	(BYTES.load(Relaxed), BLOCKS.load(Relaxed))
}

fn origin(proxy: bool) -> origin::Producer {
	let mut config = origin::Config::default();
	config.proxy = proxy;
	let (origin, driver) = origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	origin
}

async fn settle() {
	for _ in 0..200 {
		tokio::task::yield_now().await;
	}
}

async fn measure(version: Version, readers: usize, groups: Option<u64>) {
	let (relay, publisher) = (origin(true), origin(false));
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (near, far) = memory::pair(config);
	let client = Client::new()
		.with_versions(version.into())
		.with_publisher(publisher.consume());
	let server = Server::new()
		.with_versions(version.into())
		.with_subscriber(relay.clone());
	let _sessions = futures::join!(
		async {
			let (session, driver) = client.connect(kio::clock::now(), near).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
		async {
			let (session, driver) = server.accept(kio::clock::now(), far).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		}
	);
	let route = publisher.route("room", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = route.broadcast().create_track("chat", info).unwrap();
	route.announce().unwrap();
	let room = relay
		.consume()
		.follow("room", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let chat = room.track("chat").unwrap();
	settle().await;

	// Reserved up front, so its growth is not counted as a reader's.
	let mut audience = Vec::with_capacity(readers + 1);
	let empty = live();
	audience.push(Box::new(chat.subscribe(None).await.unwrap()));
	settle().await;
	let front = live();
	for _ in 0..readers {
		audience.push(Box::new(chat.subscribe(None).await.unwrap()));
	}
	settle().await;
	let joined = live();
	for at in 0..groups.unwrap_or(8) {
		let at = Timestamp::from_millis(at * 10).unwrap();
		track
			.append_group(Frame::new(at, vec![0; 64]))
			.unwrap()
			.finish()
			.unwrap();
		for reader in &mut audience {
			let mut group = reader.recv_group().await.unwrap().unwrap();
			group.read_frame().await.unwrap().unwrap();
		}
	}
	if groups.is_some() {
		return;
	}
	settle().await;
	let reading = live();
	// What the groups themselves hold is the same for every reader count, so leaving frees
	// exactly the readers.
	audience.truncate(1);
	settle().await;
	let left = live();
	let per = |now: (isize, isize), was: (isize, isize)| {
		let readers = readers as isize;
		format!(
			"{} B in {:.1} blocks",
			(now.0 - was.0) / readers,
			(now.1 - was.1) as f64 / readers as f64
		)
	};
	println!(
		"{version} readers={readers}: first reader and front {} B, each reader joined {}, after 8 groups {}",
		front.0 - empty.0,
		per(joined, front),
		per(reading, left),
	);
}

fn main() {
	let args: Vec<u64> = std::env::args().skip(1).map(|arg| arg.parse().unwrap()).collect();
	println!("size_of track::Subscriber {}", size_of::<track::Subscriber>());
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap();
	if let [readers, groups] = args[..] {
		// The first reader is always there.
		let read = measure("moq-lite-06".parse().unwrap(), readers as usize - 1, Some(groups));
		return runtime.block_on(read);
	}
	for version in ["moq-lite-06", "moq-lite-07"] {
		for readers in [64, 512] {
			runtime.block_on(measure(version.parse().unwrap(), readers, None));
		}
	}
}
