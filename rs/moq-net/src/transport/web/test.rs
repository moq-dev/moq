use std::{
	cell::RefCell,
	collections::BTreeSet,
	rc::Rc,
	sync::atomic::AtomicUsize,
	task::{Wake, Waker},
};

use bytes::Bytes;

use super::*;

/// More streams than one poll sorts.
const MANY: usize = 3 * SORT_BUDGET as usize;
const SESSION: u64 = 4;
const OWN_UNI: &[u8] = &[0x40, 0x54, 0x04, b'x'];
const OWN_BI: &[u8] = &[0x40, 0x41, 0x04, b'x'];

/// A stream's unread bytes, which the peer's half goes on writing.
#[derive(Default)]
struct Pipe {
	chunks: VecDeque<Bytes>,
	fin: bool,
	reset: bool,
	waiters: kio::WaiterList,
	/// How many times a lease was asked for.
	reads: usize,
	/// The peer writes more as soon as a read empties it.
	endless: bool,
}

struct MockRecv {
	id: usize,
	pipe: Rc<RefCell<Pipe>>,
	ended: bool,
	dropped: Rc<RefCell<BTreeSet<usize>>>,
}

impl Drop for MockRecv {
	fn drop(&mut self) {
		self.dropped.borrow_mut().insert(self.id);
	}
}

struct MockLease<'a> {
	recv: &'a mut MockRecv,
	chunks: VecDeque<Bytes>,
	fin: bool,
}

impl bytes::Buf for MockLease<'_> {
	fn remaining(&self) -> usize {
		self.chunks.iter().map(Bytes::len).sum()
	}
	fn chunk(&self) -> &[u8] {
		self.chunks.front().map_or(&[], |chunk| chunk)
	}
	fn advance(&mut self, mut n: usize) {
		while n > 0 {
			let chunk = self.chunks.front_mut().expect("advanced past the lease");
			let take = n.min(chunk.len());
			chunk.advance(take);
			n -= take;
			if chunk.is_empty() {
				self.chunks.pop_front();
			}
		}
	}
}

impl Lease for MockLease<'_> {
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.chunks.iter().map(|chunk| &chunk[..])
	}
	fn is_fin(&self) -> bool {
		self.fin
	}
	fn release(self) {
		self.recv.ended = self.fin && self.chunks.is_empty();
	}
}

impl Drop for MockLease<'_> {
	fn drop(&mut self) {
		self.recv.pipe.borrow_mut().chunks = std::mem::take(&mut self.chunks);
	}
}

impl Recv for MockRecv {
	type Id = usize;
	type Error = &'static str;
	type Lease<'a> = MockLease<'a>;

	fn id(&self) -> usize {
		self.id
	}
	fn is_ended(&self) -> bool {
		self.ended
	}
	fn poll_lease(&mut self, waiter: &Waiter, want: usize) -> Poll<Result<MockLease<'_>, &'static str>> {
		let (chunks, fin) = {
			let mut pipe = self.pipe.borrow_mut();
			pipe.reads += 1;
			if pipe.endless && pipe.chunks.is_empty() {
				pipe.chunks.push_back(Bytes::from_static(b"more"));
			}
			if pipe.reset {
				return Poll::Ready(Err("reset"));
			}
			if !pipe.fin && pipe.chunks.iter().map(Bytes::len).sum::<usize>() < want {
				waiter.register(&mut pipe.waiters);
				return Poll::Pending;
			}
			(std::mem::take(&mut pipe.chunks), pipe.fin)
		};
		Poll::Ready(Ok(MockLease {
			recv: self,
			chunks,
			fin,
		}))
	}
}

/// The peer's half of a stream.
struct Peer {
	id: usize,
	pipe: Rc<RefCell<Pipe>>,
}

impl Peer {
	fn write(&self, bytes: &[u8]) {
		let mut waiters = {
			let mut pipe = self.pipe.borrow_mut();
			pipe.chunks.push_back(Bytes::copy_from_slice(bytes));
			pipe.waiters.take()
		};
		waiters.wake();
	}
	/// Whether the reader took every byte written so far, which returns its credit.
	fn is_drained(&self) -> bool {
		self.pipe.borrow().chunks.is_empty()
	}
	fn finish(self) -> Self {
		self.pipe.borrow_mut().fin = true;
		self
	}
}

#[derive(Default)]
struct Mock {
	uni: RefCell<VecDeque<MockRecv>>,
	bi: RefCell<VecDeque<MockRecv>>,
	next: std::cell::Cell<usize>,
	closed: std::cell::Cell<bool>,
	dropped: Rc<RefCell<BTreeSet<usize>>>,
}

impl Mock {
	fn open(&self, queue: &RefCell<VecDeque<MockRecv>>, bytes: &[u8]) -> Peer {
		let id = self.next.replace(self.next.get() + 1);
		let pipe = Rc::<RefCell<Pipe>>::default();
		queue.borrow_mut().push_back(MockRecv {
			id,
			pipe: pipe.clone(),
			ended: false,
			dropped: self.dropped.clone(),
		});
		let peer = Peer { id, pipe };
		if !bytes.is_empty() {
			peer.write(bytes);
		}
		peer
	}
	fn uni(&self, bytes: &[u8]) -> Peer {
		self.open(&self.uni, bytes)
	}
	fn bi(&self, bytes: &[u8]) -> Peer {
		self.open(&self.bi, bytes)
	}
	fn poll<T>(&self, stream: Option<T>) -> Poll<Result<T, &'static str>> {
		match stream {
			Some(stream) => Poll::Ready(Ok(stream)),
			None if self.closed.get() => Poll::Ready(Err("closed")),
			None => Poll::Pending,
		}
	}
}

impl Connection for Mock {
	type Send = ();
	type Recv = MockRecv;
	type Error = &'static str;

	fn poll_accept_uni(&self, _: &Waiter) -> Poll<Result<MockRecv, &'static str>> {
		let stream = self.uni.borrow_mut().pop_front();
		self.poll(stream)
	}
	fn poll_accept_bi(&self, _: &Waiter) -> Poll<Result<((), MockRecv), &'static str>> {
		let stream = self.bi.borrow_mut().pop_front();
		self.poll(stream.map(|recv| ((), recv)))
	}
}

#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

/// Poll until ready, or pending without a wake, returning how many polls yielded first.
fn drive<T>(mut poll: impl FnMut(&Waiter) -> Poll<T>) -> (usize, Option<T>) {
	let mut yields = 0;
	loop {
		let wakes = Arc::new(Wakes::default());
		let waiter = Waiter::new(Waker::from(wakes.clone()));
		if let Poll::Ready(value) = poll(&waiter) {
			return (yields, Some(value));
		}
		if wakes.0.load(Ordering::SeqCst) == 0 {
			return (yields, None);
		}
		yields += 1;
	}
}

/// The least yields that sorting `streams` takes.
fn least(streams: usize) -> usize {
	(streams - 1) / SORT_BUDGET as usize
}

/// An accept skips a bounded number of streams per poll, then still finds the session's own.
#[test]
fn accepts_yield_between_skipped_streams() {
	for skipped in [&[0x40, 0x54, 0x08][..], &[0x40, 0x41, 0x08], &[0x21], &[]] {
		let conn = Mock::default();
		let mut sorter = Sorter::default();
		for _ in 0..MANY {
			conn.uni(skipped).finish();
			conn.bi(skipped).finish();
		}
		let (uni, bi) = (conn.uni(OWN_UNI), conn.bi(OWN_BI));

		let (yields, recv) = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter));
		assert_eq!(recv.unwrap().unwrap().id, uni.id);
		assert_eq!(yields, least(MANY + 1));
		let (yields, stream) = drive(|waiter| sorter.poll_accept_bi(&conn, SESSION, waiter));
		assert_eq!(stream.unwrap().unwrap().1.id, bi.id);
		assert_eq!(yields, least(MANY + 1));
		assert_eq!(sorter.critical().count(), 0);
	}
}

/// Ahead of SETTINGS, only streams that still hold their credit are kept, and only the first
/// QPACK stream of each type.
#[test]
fn control_keeps_only_streams_holding_credit() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let qpack = [conn.uni(&[0x02]), conn.uni(&[0x03])];
	for header in [&[0x02][..], &[0x03], &[0x21], &OWN_UNI[..3], &[]] {
		for _ in 0..MANY / 5 {
			conn.uni(header).finish();
		}
	}
	let partial = conn.uni(&[0x40]);
	let kept: Vec<_> = (0..MANY).map(|_| conn.uni(&[0x40, 0x54, 0x08, b'x']).id).collect();
	let own = conn.uni(OWN_UNI).finish();
	let control = conn.uni(&[0x00, 0x04]);

	let (yields, recv) = drive(|waiter| sorter.poll_control(&conn, waiter));
	let recv = recv.unwrap().unwrap();
	assert_eq!(recv.id, control.id);
	// Read past its type, and no further.
	assert_eq!(recv.pipe.borrow().chunks, [&[0x04][..]]);
	assert!(yields >= least(2 * MANY));
	assert_eq!(
		sorter.critical().collect::<BTreeSet<_>>(),
		[qpack[0].id, qpack[1].id, partial.id].into(),
		"the first of each, and what may yet be one"
	);
	assert!(kept.iter().all(|id| !conn.dropped.borrow().contains(id)));

	// The session skips a bounded number of those kept per poll too.
	let (yields, recv) = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter));
	assert_eq!(recv.unwrap().unwrap().id, own.id);
	assert_eq!(yields, least(MANY + 1));
	assert!(kept.iter().all(|id| conn.dropped.borrow().contains(id)));
}

/// One poll reads a bounded number of headers, even of streams it already accepted that are
/// still not complete.
#[test]
fn a_poll_reads_a_bounded_number_of_partial_headers() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let peers: Vec<_> = (0..MANY).map(|_| conn.uni(&[0x40])).collect();
	assert!(
		drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
			.1
			.is_none()
	);
	let reads = || peers.iter().map(|peer| peer.pipe.borrow().reads).sum::<usize>();

	for peer in &peers {
		peer.write(&[0x54]);
	}
	let before = reads();
	assert!(sorter.poll_accept_uni(&conn, SESSION, &Waiter::noop()).is_pending());
	// Each leases what arrived, then waits for the session.
	assert!(reads() - before <= 2 * SORT_BUDGET as usize);
	assert!(
		drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
			.1
			.is_none()
	);
	assert_eq!(reads() - before, 2 * MANY, "every header is read in the end");
	assert_eq!(sorter.critical().count(), MANY);
	// A byte left on its stream would keep the receive buffer it came in.
	assert!(peers.iter().all(Peer::is_drained));
}

/// The control and QPACK streams a session holds, with their peer's halves and the sorter's IDs
/// for them.
fn critical_streams(conn: &Mock, sorter: &mut Sorter<Mock>) -> [Peer; 3] {
	let peers = [conn.uni(&[0x02]), conn.uni(&[0x03]), conn.uni(&[0x00, 0x04])];
	let mut control = drive(|waiter| sorter.poll_control(conn, waiter))
		.1
		.expect("the control stream")
		.unwrap();
	assert!(sorter.poll_accept_uni(conn, SESSION, &Waiter::noop()).is_pending());
	// The transport reads the SETTINGS, however much else came with them.
	let Poll::Ready(Ok(mut lease)) = control.poll_lease(&Waiter::noop(), 1) else {
		panic!("no SETTINGS");
	};
	lease.advance(1);
	lease.release();
	sorter.keep_control(control);
	peers
}

/// Whatever the peer goes on sending on a critical stream wakes the accept, which discards it
/// without polling the others, or holding off the streams of the session.
#[test]
fn critical_streams_are_drained() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let peers = critical_streams(&conn, &mut sorter);
	let ids: BTreeSet<_> = peers.iter().map(|peer| peer.id).collect();
	let reads = || peers.each_ref().map(|peer| peer.pipe.borrow().reads);

	let wakes = Arc::new(Wakes::default());
	let waiter = Waiter::new(Waker::from(wakes.clone()));
	for _ in 0..3 {
		for (i, peer) in peers.iter().enumerate() {
			while sorter.poll_accept_uni(&conn, SESSION, &waiter).is_pending() && wakes.0.swap(0, Ordering::SeqCst) > 0
			{
			}
			let before = reads();
			peer.write(&[0; 1000]);
			peer.write(&[0; 1000]);
			assert!(wakes.0.load(Ordering::SeqCst) > 0, "the accept slept through it");
			let own = conn.uni(OWN_UNI);
			let Poll::Ready(Ok(recv)) = sorter.poll_accept_uni(&conn, SESSION, &waiter) else {
				panic!("a critical stream held off the session's");
			};
			assert_eq!(recv.id, own.id);
			assert!(peer.is_drained(), "a stream that keeps arriving held off the credit");
			let after = reads();
			for other in (0..peers.len()).filter(|other| *other != i) {
				assert_eq!(after[other], before[other], "nothing arrived there");
			}
		}
	}
	assert_eq!(sorter.critical().collect::<BTreeSet<_>>(), ids);
	assert!(ids.is_disjoint(&conn.dropped.borrow()));
}

/// One poll takes a bounded amount from a critical stream that never runs dry, and goes on
/// sorting.
#[test]
fn a_critical_flood_does_not_hold_the_poll() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let peers = critical_streams(&conn, &mut sorter);
	for peer in &peers {
		peer.pipe.borrow_mut().endless = true;
	}
	let skipped = MANY;
	for _ in 0..skipped {
		conn.uni(&[0x21]).finish();
	}
	let own = conn.uni(OWN_UNI);
	let mut polls = 0;
	let recv = loop {
		polls += 1;
		if let Poll::Ready(recv) = sorter.poll_accept_uni(&conn, SESSION, &Waiter::noop()) {
			break recv.unwrap();
		}
	};
	assert_eq!(recv.id, own.id);
	assert_eq!(polls, least(skipped + 1) + 1, "the flood cost the session polls");
}

/// A critical stream the peer ended is let go, and only its type may open again.
#[test]
fn an_ended_critical_stream_is_let_go() {
	for reset in [false, true] {
		let conn = Mock::default();
		let mut sorter = Sorter::default();
		let [encoder, decoder, control] = critical_streams(&conn, &mut sorter);
		let second = conn.uni(&[0x03]);
		encoder.write(b"last");
		encoder.pipe.borrow_mut().reset = reset;
		let encoder = encoder.finish();
		assert!(
			drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
				.1
				.is_none()
		);
		assert!(reset || encoder.is_drained());
		assert_eq!(*conn.dropped.borrow(), [encoder.id, second.id].into());

		let encoder = conn.uni(&[0x02, b'x']);
		assert!(
			drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
				.1
				.is_none()
		);
		assert!(encoder.is_drained());
		assert_eq!(
			sorter.critical().collect::<BTreeSet<_>>(),
			[encoder.id, decoder.id, control.id].into()
		);
	}
}

/// Each byte of a header is taken as it arrives, so one that stalls holds no credit.
#[test]
fn a_partial_header_leaves_nothing_unread() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let peer = conn.uni(&[]);
	let header = [0xc0, 0, 0, 0, 0, 0, 0, 0x54, 0xc0, 0, 0, 0, 0, 0, 0];
	for byte in header {
		peer.write(&[byte]);
		assert!(
			drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
				.1
				.is_none()
		);
		assert!(peer.is_drained());
	}
	peer.write(&[0x04]);
	let recv = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter)).1;
	assert_eq!(recv.unwrap().unwrap().id, peer.id);
}

/// A drain is ready only once every arrival is sorted, however many polls that takes.
#[test]
fn a_drain_is_not_ready_at_a_yield() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let mut own = BTreeSet::new();
	let peers: Vec<_> = (0..MANY).map(|_| conn.uni(&[0x40])).collect();
	assert!(
		drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter))
			.1
			.is_none()
	);
	for (i, peer) in peers.iter().enumerate() {
		let session = if i % 2 == 0 { 0x04 } else { 0x08 };
		peer.write(&[0x54, session]);
		if i % 2 == 0 {
			own.insert(peer.id);
		}
		own.insert(conn.bi(OWN_BI).id);
	}
	let partial = conn.bi(&[0x40]);

	let mut ended = BTreeSet::new();
	let (yields, done) = drive(|waiter| {
		sorter.poll_drain(&conn, SESSION, [waiter; 2], |_, recv| {
			ended.insert(recv.id);
		})
	});
	assert_eq!(done, Some(()));
	assert!(yields >= least(2 * MANY));
	assert_eq!(ended, own);
	assert_eq!(sorter.critical().collect::<Vec<_>>(), [partial.id]);
}

/// A header is found wherever its bytes are split, across chunks or arrivals, and whatever
/// length its varints take. Nothing past it is read.
#[test]
fn headers_decode_at_every_split() {
	let long = [0xc0, 0, 0, 0, 0, 0, 0, 0x54, 0xc0, 0, 0, 0, 0, 0, 0, 0x04, b'x'];
	for header in [OWN_UNI, &long] {
		for split in 1..header.len() {
			let (head, tail) = header.split_at(split);
			for arrived in [false, true] {
				let conn = Mock::default();
				let mut sorter = Sorter::default();
				let peer = conn.uni(head);
				if !arrived {
					let (_, recv) = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter));
					if let Some(recv) = recv {
						assert_eq!(split, header.len() - 1, "the whole header arrived");
						assert!(recv.unwrap().pipe.borrow().chunks.is_empty());
						continue;
					}
				}
				peer.write(tail);
				let (_, recv) = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter));
				let recv = recv.expect("complete").unwrap();
				assert_eq!(recv.pipe.borrow().chunks, [&b"x"[..]], "split at {split}");
			}
		}
	}
}

/// A stream cut short mid-header is dropped, and the connection's end is reported only after
/// everything it delivered.
#[test]
fn the_end_follows_every_stream() {
	let conn = Mock::default();
	let mut sorter = Sorter::default();
	let finished = conn.uni(&[0x40]).finish();
	let reset = conn.uni(&[0x40]);
	reset.pipe.borrow_mut().reset = true;
	let own = conn.uni(OWN_UNI);
	conn.closed.set(true);
	let recv = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter)).1;
	assert_eq!(recv.unwrap().unwrap().id, own.id);
	for id in [finished.id, reset.id] {
		assert!(conn.dropped.borrow().contains(&id));
	}
	for _ in 0..2 {
		let end = drive(|waiter| sorter.poll_accept_uni(&conn, SESSION, waiter)).1;
		assert_eq!(end.unwrap().err(), Some("closed"));
	}
}

/// The grace covers a closing peer's own, twice, and no RTT stretches it past its cap.
#[test]
fn gone_grace_is_bounded() {
	assert_eq!(gone_grace(Duration::ZERO), Duration::from_secs(2));
	assert_eq!(gone_grace(Duration::from_secs(1)), Duration::from_secs(6));
	assert_eq!(gone_grace(Duration::MAX), Duration::from_secs(10));
}
