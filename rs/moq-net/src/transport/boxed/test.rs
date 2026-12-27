use super::*;
use crate::lite::test_transport::{PendingRecv, SinkSession};

/// A session whose peer opens streams, over a transport with these windows that cannot shape
/// credit.
fn windowed(connection: Option<u64>, stream: u64) -> Session {
	let gate = kio::Producer::new(true);
	let window = ReceiveWindow::new(connection.and_then(std::num::NonZeroU64::new), stream);
	Session::new(SinkSession::accepted_bi(gate.consume()).with_receive_window(window))
}

/// [`windowed`] over a transport that reports no window.
fn windowless() -> Session {
	let gate = kio::Producer::new(true);
	Session::new(SinkSession::accepted_bi(gate.consume()))
}

fn accept(session: &Session) -> RecvStream {
	let Poll::Ready(Ok((_, recv))) = poll::Session::poll_accept_bi(session, &kio::Waiter::noop()) else {
		panic!("the sink accepts at once");
	};
	recv
}

/// On a transport that cannot shape credit, each paused stream reserves its stream window,
/// and the session pauses no more than fit in half the connection window; a stream
/// resuming or dropped returns its share.
#[test]
fn paused_streams_hold_at_most_half_the_connection_window() {
	let session = windowed(Some(100), 20);
	let mut streams: Vec<_> = (0..3).map(|_| accept(&session)).collect();
	assert!(streams[0].pause());
	assert!(streams[0].pause(), "a paused stream reserves once");
	assert!(streams[1].pause());
	assert!(!streams[2].pause(), "a third would hold 60 of 100");

	streams[0].resume();
	assert!(streams[2].pause(), "a resumed stream returned its share");
	drop(streams.remove(1));
	assert!(accept(&session).pause(), "so did a dropped one");

	// Without a connection window nothing is shared, so every stream may pause.
	let session = windowed(None, u64::MAX);
	let mut streams: Vec<_> = (0..3).map(|_| accept(&session)).collect();
	assert!(streams.iter_mut().all(|stream| stream.pause()));
}

/// A stream that records each window it is set to.
struct Shaping<T> {
	stream: T,
	windows: Arc<Mutex<Vec<u64>>>,
}

impl<T: poll::RecvStream> poll::RecvStream for Shaping<T> {
	type Error = T::Error;
	type Lease<'a> = T::Lease<'a>;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>> {
		self.stream.poll_lease(waiter, want)
	}

	fn set_priority(&mut self, priority: i64) {
		self.stream.set_priority(priority)
	}

	fn stop(&mut self, code: u32) {
		self.stream.stop(code)
	}

	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		self.stream.poll_reset(waiter)
	}

	fn set_window(&mut self, window: u64) -> Option<u64> {
		self.windows.lock().unwrap().push(window);
		Some(window)
	}
}

/// The windows set on a stream from [`shaped`], whose session lives as long.
pub(crate) struct Windows {
	windows: Arc<Mutex<Vec<u64>>>,
	_session: Session,
}

impl Windows {
	/// Whether the stream is paused, granting its peer nothing.
	pub(crate) fn paused(&self) -> bool {
		self.windows.lock().unwrap().last() == Some(&0)
	}
}

/// Box `stream` as if its transport shaped its credit.
pub(crate) fn shaped(stream: impl poll::RecvStream + Send + Sync) -> (RecvStream, Windows) {
	let session = shaping_session();
	let windows = Arc::new(Mutex::new(Vec::new()));
	let stream = Shaping {
		stream,
		windows: windows.clone(),
	};
	let stream = RecvStream::budgeted(stream, session.budget());
	(
		stream,
		Windows {
			windows,
			_session: session,
		},
	)
}

const CONNECTION: u64 = 128 * 1024;
const STREAM: u64 = 64 * 1024;
/// What a session's paused streams may hold together in these tests.
const CAP: u64 = CONNECTION / 2;

fn shaping_session() -> Session {
	windowed(Some(CONNECTION), STREAM)
}

fn shaping(session: &Session) -> (RecvStream, Arc<Mutex<Vec<u64>>>) {
	let windows = Arc::new(Mutex::new(Vec::new()));
	let stream = Shaping {
		stream: PendingRecv,
		windows: windows.clone(),
	};
	(RecvStream::budgeted(stream, session.budget()), windows)
}

/// A stream on a transport that shapes credit lets the peer send what its group has room
/// for plus the allowance of its slot.
#[test]
fn a_shaped_stream_is_granted_its_room() {
	let session = shaping_session();
	let (mut first, first_windows) = shaping(&session);
	let (mut stream, windows) = shaping(&session);
	assert_eq!(
		stream.window(),
		2 * STREAM,
		"its group holds what the transport does not"
	);
	// The first to shape takes the first slot, the next the second: a sixth of the cap.
	first.shape(None, 0);
	assert!(first_windows.lock().unwrap().is_empty(), "already at its full credit");
	let allowance = CAP / 6;
	stream.shape(Some(10_000), 0);
	stream.shape(Some(9_800), 0);
	stream.shape(Some(100), 2_000);
	stream.shape(Some(100), 2_100);
	stream.shape(None, 0);
	assert_eq!(
		*windows.lock().unwrap(),
		[STREAM, 10_000 + allowance, 9_800 + allowance, 2_000 + allowance, STREAM,],
		"asked once, then a smaller window always applies, a larger only past half an allowance, and never short of the segment's rest"
	);

	// Out of room, each keeps its allowance: the first a half of the cap, the second a sixth.
	first.shape(Some(0), 0);
	stream.shape(Some(0), 0);
	assert_eq!(*first_windows.lock().unwrap(), [CAP / 2]);
	assert_eq!(windows.lock().unwrap().last(), Some(&allowance));
}

/// A zero window marks a stream paused, so one still being read never shapes to it, however
/// little its slot allows.
#[test]
fn a_stream_being_read_never_shapes_to_zero() {
	let shaper = Shaper {
		active: true,
		stream: STREAM,
		allowance: 0,
		current: STREAM,
	};
	assert_eq!(shaper.window(Some(0), 0), Some(1));
}

/// A parked stream grants nothing until it is next read, which restores its full credit, as
/// widened since; parking twice, or a transport that cannot shape, changes nothing.
#[test]
fn a_parked_stream_reopens_once_read() {
	let session = shaping_session();
	let (mut stream, windows) = shaping(&session);
	stream.park();
	stream.park();
	assert_eq!(*windows.lock().unwrap(), [0]);
	let waiter = &kio::Waiter::noop();
	assert!(poll::RecvStream::poll_reset(&mut stream, waiter).is_pending());
	assert_eq!(*windows.lock().unwrap(), [0], "watching for a reset reads nothing");
	assert!(poll::RecvStream::poll_lease(&mut stream, waiter, 1).is_pending());
	assert!(poll::RecvStream::poll_lease(&mut stream, waiter, 1).is_pending());
	assert_eq!(*windows.lock().unwrap(), [0, STREAM]);

	// Reading by chunk reopens it too, and it keeps its slot.
	stream.shape(Some(0), 0);
	stream.park();
	assert!(poll::RecvStream::poll_read_chunk(&mut stream, waiter, 1).is_pending());
	assert_eq!(*windows.lock().unwrap(), [0, STREAM, CAP / 2, 0, STREAM]);

	let unshaped = windowed(Some(100), 20);
	let mut stream = accept(&unshaped);
	stream.park();
	assert_eq!(stream.window(), 20, "still paces at its credit");
	assert!(stream.pause());
}

/// However many streams run out of room at once, and however they arrive, what they are still
/// granted fits: the allowances of any number of slots add up to under the cap, and a stream
/// that ends gives its slot, and so its allowance, to the next.
#[test]
fn any_number_of_shaped_streams_fit_the_cap() {
	// Streams past this many round their allowance down to the byte that keeps one being read.
	const STREAMS: usize = 200;
	let session = shaping_session();
	let mut streams: Vec<_> = (0..STREAMS).map(|_| shaping(&session)).collect();
	for (stream, _) in &mut streams {
		stream.shape(Some(0), 0);
	}
	let held = streams.iter().map(|(_, w)| *w.lock().unwrap().last().unwrap());
	assert!(held.sum::<u64>() <= CAP, "within the cap");

	// The lowest free slot goes first: a new stream takes the one just given back.
	let (_, windows) = streams.remove(2);
	let allowance = *windows.lock().unwrap().last().unwrap();
	let (mut stream, windows) = shaping(&session);
	stream.shape(Some(0), 0);
	assert_eq!(*windows.lock().unwrap(), [allowance]);
}

/// A stream paces at the credit its session grants it, so a hop holds about what its
/// peer can have in flight; a transport without windows takes the cap, half the live tail. One
/// accepted while the connection window was held back, such as one buffered before admission,
/// paces at the window in force once ingest reads it.
#[test]
fn a_stream_paces_at_its_credit() {
	use crate::model::pace::AHEAD;

	assert_eq!(accept(&windowed(Some(100), 20)).window(), 20);
	assert_eq!(accept(&windowed(None, u64::MAX)).window(), AHEAD);
	assert_eq!(accept(&windowless()).window(), AHEAD);

	let session = windowed(Some(10), 20);
	let mut early = accept(&session);
	let mut limits = Limits::default();
	limits.receive_window = std::num::NonZeroU64::new(100);
	session.set_limits(limits).unwrap();
	assert_eq!(early.window(), 20);
}

fn open_group(session: &Session, options: SendOptions<'_, Group>) -> SendStream {
	let Poll::Ready(Ok(stream)) = session.poll_open_group(&mut Open::default(), &kio::Waiter::noop(), options, 1)
	else {
		panic!("the transport opens at once");
	};
	stream
}

fn ranks(session: &Session) -> Vec<open::Rank> {
	session.open_streams().into_iter().map(|(rank, _)| rank).collect()
}

fn ungrouped(priority: i64) -> SendOptions<'static, Group> {
	SendOptions { group: None, priority }
}

/// Group streams are listed lowest ranked first, following a moved priority, until they
/// finish, reset, or drop; other streams are never listed.
#[test]
fn group_streams_are_listed_until_they_end() {
	let (a, _b) = super::super::memory::pair(Default::default());
	let session = Session::new(a);
	let mut first = open_group(&session, ungrouped(1));
	let mut second = open_group(&session, ungrouped(3));
	let _control = session
		.poll_open_uni(&mut Open::default(), &kio::Waiter::noop(), ungrouped(0))
		.map(Result::unwrap);
	let third = open_group(&session, ungrouped(2));
	let rank = |stream| open::Rank::Ungrouped { stream };
	assert_eq!(ranks(&session), [rank(1), rank(2), rank(3)]);

	poll::SendStream::set_priority(&mut second, 0);
	assert_eq!(ranks(&session), [rank(0), rank(1), rank(2)]);

	poll::SendStream::finish(&mut first).unwrap();
	poll::SendStream::reset(&mut second, 1);
	assert_eq!(ranks(&session), [rank(2)]);
	drop(third);
	assert!(session.open_streams().is_empty());
}

/// A stream that counts written bytes as its offset and reports them acknowledged up to
/// a mark, to check the boxed layer carries its offset through and back, and records the
/// offset of its reset.
struct Acking {
	written: u64,
	acked: u64,
	reset: std::sync::Arc<std::sync::Mutex<Option<Reset>>>,
}

/// The offset a reset kept bytes below, if any, and its code.
type Reset = (Option<u64>, u32);

impl poll::SendStream for Acking {
	type Error = super::super::memory::Error;
	type Group = poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.written
	}

	fn poll_acked(&self, _: &kio::Waiter, offset: &u64) -> Poll<Result<(), Self::Error>> {
		match *offset <= self.acked {
			true => Poll::Ready(Ok(())),
			false => Poll::Pending,
		}
	}

	fn poll_write(&mut self, _: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.written += buf.len() as u64;
		Poll::Ready(Ok(buf.len()))
	}

	fn set_priority(&mut self, _: i64) {}

	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}

	fn reset(&mut self, code: u32) {
		*self.reset.lock().unwrap() = Some((None, code));
	}

	fn reset_at(&mut self, offset: &u64, code: u32) {
		*self.reset.lock().unwrap() = Some((Some(*offset), code));
	}

	fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Poll::Pending
	}
}

/// A boxed stream hands back the transport's own offset, and a transport without
/// acknowledgments answers at once, listed or not.
#[test]
fn a_boxed_stream_forwards_acknowledgment() {
	let waiter = kio::Waiter::noop();
	let mut stream = SendStream::new(Acking {
		written: 0,
		acked: 3,
		reset: Default::default(),
	});
	assert!(matches!(
		poll::SendStream::poll_write(&mut stream, &waiter, b"abc"),
		Poll::Ready(Ok(3))
	));
	let three = poll::SendStream::offset(&stream);
	assert!(matches!(
		poll::SendStream::poll_write(&mut stream, &waiter, b"de"),
		Poll::Ready(Ok(2))
	));
	let five = poll::SendStream::offset(&stream);
	assert!(matches!(
		poll::SendStream::poll_acked(&stream, &waiter, &three),
		Poll::Ready(Ok(()))
	));
	assert!(poll::SendStream::poll_acked(&stream, &waiter, &five).is_pending());

	let session = Session::new(SinkSession::new(Default::default()));
	let listed = open_group(&session, ungrouped(0));
	let offset = poll::SendStream::offset(&listed);
	assert!(matches!(
		poll::SendStream::poll_acked(&listed, &waiter, &offset),
		Poll::Ready(Ok(()))
	));
}

/// A held stream's reset still delivers what it held, whether its writer resets it or the
/// session preempts it, and the stream reads as acknowledged once the peer took that much.
#[test]
fn a_held_stream_resets_after_what_it_held() {
	let waiter = kio::Waiter::noop();
	for preempt in [false, true] {
		let (a, b) = super::super::memory::pair(Default::default());
		let session = Session::new(a);
		let mut stream = open_group(&session, ungrouped(0));
		assert!(!stream.held_acked(), "nothing is held yet");
		assert!(matches!(
			poll::SendStream::poll_write(&mut stream, &waiter, b"group"),
			Poll::Ready(Ok(5))
		));
		stream.hold();
		assert!(matches!(
			poll::SendStream::poll_write(&mut stream, &waiter, b"frames"),
			Poll::Ready(Ok(6))
		));
		match preempt {
			true => assert!(session.open_streams()[0].1.preempt()),
			false => poll::SendStream::reset(&mut stream, 2),
		}
		assert!(!stream.held_acked());
		assert_eq!(stream.preempted(), preempt);

		let Poll::Ready(Ok(mut recv)) = poll::Session::poll_accept_uni(&b, &waiter) else {
			panic!("the peer accepts the stream");
		};
		let Poll::Ready(Ok(Some(held))) = poll::RecvStream::poll_read_chunk(&mut recv, &waiter, 16) else {
			panic!("the held bytes arrive");
		};
		assert_eq!(held, "group", "preempt: {preempt}");
		let Poll::Ready(Err(err)) = poll::RecvStream::poll_read_chunk(&mut recv, &waiter, 16) else {
			panic!("the reset follows them");
		};
		let code = match preempt {
			true => 1,
			false => 2,
		};
		assert_eq!(super::super::Error::stream_error(&err), Some(code));
		assert!(stream.held_acked(), "the peer took what was held");
	}
}

/// A listed stream reads as acknowledged once the peer has everything written to it.
#[test]
fn a_listed_stream_reports_its_acknowledgement() {
	let (a, b) = super::super::memory::pair(Default::default());
	let session = Session::new(a);
	let mut stream = open_group(&session, ungrouped(0));
	let acknowledged = || session.open_streams()[0].1.acknowledged();
	assert!(acknowledged(), "nothing written is all acknowledged");

	let waiter = kio::Waiter::noop();
	assert!(matches!(
		poll::SendStream::poll_write(&mut stream, &waiter, b"group"),
		Poll::Ready(Ok(5))
	));
	assert!(!acknowledged());

	let Poll::Ready(Ok(mut recv)) = poll::Session::poll_accept_uni(&b, &waiter) else {
		panic!("the peer accepts the stream");
	};
	assert!(matches!(
		poll::RecvStream::poll_read_chunk(&mut recv, &waiter, 16),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(acknowledged());
}

/// A grouped stream ranks by its group's current priority, and follows a move to another
/// group; a transport that cannot see acknowledgements reports its bytes acknowledged.
#[test]
fn a_listed_stream_ranks_by_its_group() {
	let session = Session::new(SinkSession::new(Default::default()).with_groups());
	let mut low = poll::Session::send_group(&session, 1).expect("the sink opens groups");
	let high = poll::Session::send_group(&session, 5).expect("the sink opens groups");
	let mut stream = open_group(
		&session,
		SendOptions {
			group: Some(&low),
			priority: 2,
		},
	);
	let grouped = |session: &Session| match session.open_streams()[0].0 {
		open::Rank::Grouped { group, stream, .. } => (group, stream),
		open::Rank::Ungrouped { .. } => panic!("the stream is in a group"),
	};
	assert_eq!(grouped(&session), (1, 2));

	poll::SendGroup::set_priority(&mut low, 3);
	assert_eq!(grouped(&session), (3, 2));
	poll::SendStream::set_group(&mut stream, &high);
	assert_eq!(grouped(&session), (5, 2));
	assert!(session.open_streams()[0].1.acknowledged());
}

/// A transport that reports no window never pauses a stream, since nothing bounds what
/// it would hold; nor does a stream that outlived its session.
#[test]
fn an_unbounded_stream_never_pauses() {
	assert!(!accept(&windowless()).pause());

	let session = windowed(Some(100), 20);
	let mut stream = accept(&session);
	drop(session);
	assert!(!stream.pause());
}

#[test]
fn final_write_leaves_the_preemption_list_only_when_drained() {
	use bytes::Buf;
	let waiter = kio::Waiter::noop();
	for interrupt in [true, false] {
		let session = Session::new(SinkSession::default());
		let mut send = open_group(&session, ungrouped(1));
		let listed = session.open_streams().pop().unwrap().1;
		let mut data = (&b"abc"[..]).chain(&b"def"[..]);
		assert!(matches!(
			poll::SendStream::poll_write_buf_fin(&mut send, &waiter, &mut data),
			Poll::Ready(Ok(3))
		));
		assert_eq!(ranks(&session).len(), 1);
		if interrupt {
			assert!(listed.preempt());
			assert!(send.preempted());
		} else {
			assert!(matches!(
				poll::SendStream::poll_write_buf_fin(&mut send, &waiter, &mut data),
				Poll::Ready(Ok(3))
			));
			assert!(ranks(&session).is_empty());
			assert!(!listed.preempt(), "a stale scheduler snapshot cannot reset FIN");
			assert!(!send.preempted());
		}
	}
}

/// The FIN and a preemption take the stream's lock in turn, and whoever closes the stream learns
/// which won, with what a reset left the peer.
#[test]
fn a_preemption_and_a_fin_settle_on_one_outcome() {
	use crate::coding::{StreamFate, Writer};
	let waiter = kio::Waiter::noop();
	for preempted in [true, false] {
		for (held, acked) in [(false, false), (true, false), (true, true)] {
			let (a, b) = super::super::memory::pair(Default::default());
			let session = Session::new(a);
			let mut writer = Writer::new(open_group(&session, ungrouped(1)), crate::lite::Version::Lite07);
			writer.buffer_raw(b"header");
			assert!(matches!(writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
			if held {
				writer.hold();
			}
			// Kept until the outcome is read: dropping it would stop the writer.
			let _recv = acked.then(|| {
				let Poll::Ready(Ok(mut recv)) = poll::Session::poll_accept_uni(&b, &waiter) else {
					panic!("the peer accepts the stream");
				};
				assert!(matches!(
					poll::RecvStream::poll_read_chunk(&mut recv, &waiter, 16),
					Poll::Ready(Ok(Some(_)))
				));
				recv
			});
			writer.buffer_raw(b"frames");
			assert!(matches!(writer.poll_flush(&waiter), Poll::Ready(Ok(()))));

			// The scheduler picked the stream while it was still open.
			let listed = session.open_streams().pop().unwrap().1;
			let fate = StreamFate {
				held,
				held_acked: acked,
				preempted,
			};
			if preempted {
				assert!(listed.preempt());
				let Err((_, lost)) = writer.closing_tracked() else {
					panic!("the preemption came first");
				};
				assert_eq!(lost, fate);
			} else {
				let Ok(closing) = writer.closing_tracked() else {
					panic!("the FIN came first");
				};
				assert!(!listed.preempt(), "a stale scheduler snapshot cannot reset the FIN");
				assert_eq!(closing.fate(), fate);
			}
		}
	}
}

/// A peer stopping a finished stream says no more than whether it had what the stream held.
#[test]
fn a_stopped_closing_says_whether_the_peer_has_what_it_held() {
	use crate::coding::{StreamFate, Writer};
	let waiter = kio::Waiter::noop();
	for acked in [false, true] {
		let (a, b) = super::super::memory::pair(Default::default());
		let session = Session::new(a);
		let mut writer = Writer::new(open_group(&session, ungrouped(1)), crate::lite::Version::Lite07);
		writer.buffer_raw(b"header");
		assert!(matches!(writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
		writer.hold();
		writer.buffer_raw(b"frames");
		assert!(matches!(writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
		let Ok(mut closing) = writer.closing_tracked() else {
			panic!("nothing ended the stream");
		};
		assert!(closing.poll_tracked(&waiter).is_pending());

		let Poll::Ready(Ok(mut recv)) = poll::Session::poll_accept_uni(&b, &waiter) else {
			panic!("the peer accepts the stream");
		};
		if acked {
			assert!(matches!(
				poll::RecvStream::poll_read_chunk(&mut recv, &waiter, 6),
				Poll::Ready(Ok(Some(_)))
			));
		}
		poll::RecvStream::stop(&mut recv, crate::StreamError::Evicted.to_code());
		let Poll::Ready(Err((err, fate))) = closing.poll_tracked(&waiter) else {
			panic!("the peer stopped the stream");
		};
		assert_eq!(err.stream(), Some(&crate::StreamError::Evicted));
		assert_eq!(
			fate,
			StreamFate {
				held: true,
				held_acked: acked,
				preempted: false,
			}
		);
		assert!(
			matches!(closing.poll_tracked(&waiter), Poll::Ready(Ok(()))),
			"let go of already"
		);
	}
}

#[test]
fn lease_model_budget() {
	use crate::model::pace::budget;
	for connection in [2u8, 4, 8] {
		for stream in 1..=3u8 {
			let pacing = Pacing::new(Some(ReceiveWindow::new(
				std::num::NonZeroU64::new(connection.into()),
				stream.into(),
			)));
			for slot in 0..3u8 {
				let allowance = budget::allowance(connection, stream, slot);
				assert_eq!(pacing.allowance(slot.into()), u64::from(allowance));
				for current in 0..=stream {
					let shaper = Shaper {
						active: true,
						stream: stream.into(),
						allowance: allowance.into(),
						current: current.into(),
					};
					for room in (0..=4u8).map(Some).chain([None]) {
						for rest in 0..=3u8 {
							assert_eq!(
								shaper.window(room.map(u64::from), rest.into()),
								budget::window(stream, current, allowance, room, rest).map(u64::from),
							);
						}
					}
				}
			}
		}
	}
}
