//! A relay session serving a viewer skips the halves of its driver nothing woke. Every
//! short history of what can give those halves work is replayed through the real driver,
//! and at the end of each, reading them regardless must find nothing the gates hid.
//!
//! Two inputs notify nobody, so each has to disarm the supervisor's gate: a close sent from
//! inside one request, and a sample coming due for a PROBE stream.

use super::*;
use crate::session::{Drain, SamplerMode};
use crate::transport::{Liveness, memory, poll};
use crate::util::Idle;
use klaw::{Disabled, History};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::Poll;

/// What gives a session work, from its application, its peer, its transport or time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	/// The track the viewer watches gets a frame: the publisher half alone.
	Frame,
	/// One sampling interval, which is also the grace of an unconfirmed close.
	Tick,
	/// The application reads the session's stats.
	Stats,
	/// The viewer opens a PROBE stream.
	Probe,
	/// The application wants the receive estimate, so the session opens a PROBE stream.
	Receive,
	/// The application reserves send bandwidth, which moves the transport's probe target.
	Reserve,
	/// The transport reports the peer quiet.
	Stale,
	/// The application presents a token.
	Token,
	/// The session, or else its peer, sends a GOAWAY.
	Drain,
	PeerDrain,
	/// A local reader subscribes to what the peer publishes.
	Ingest,
	/// The peer appends a group.
	PeerGroup,
	/// The peer sends a datagram for a subscription nobody made.
	PeerDatagram,
	/// The peer sends a second SETUP, so one stream closes the session, which this side's
	/// transport never confirms.
	Violate,
	/// The application closes the session at once, after a drain, or by dropping it.
	Abort,
	Close,
	Leave,
}

use Event::*;

const EVENTS: [Event; 17] = [
	Frame,
	Tick,
	Stats,
	Probe,
	Receive,
	Reserve,
	Stale,
	Token,
	Drain,
	PeerDrain,
	Ingest,
	PeerGroup,
	PeerDatagram,
	Violate,
	Abort,
	Close,
	Leave,
];

/// What the inputs that notify nobody turn on: time, frames, and who samples or closes.
const QUIET: [Event; 5] = [Frame, Tick, Stats, Probe, Violate];

/// A disarm the driver leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mutant {
	None,
	/// A close from inside a request starts no grace.
	Closing,
	/// A sample coming due is forgotten.
	Sample,
}

/// The session's transport: the in-memory one, reporting an estimate, a sender and liveness,
/// and never confirming a close this side sent.
#[derive(Clone)]
struct Link {
	inner: memory::Session,
	probe: crate::transport::Probe,
	liveness: kio::Shared<Liveness>,
}

struct Rate;

impl crate::transport::Metrics for Rate {
	fn estimated_send_rate(&self) -> Option<crate::bandwidth::Rate> {
		Some(crate::bandwidth::Rate::from_bps(1_000_000))
	}
}

impl poll::Session for Link {
	type SendStream = memory::SendStream;
	type RecvStream = memory::RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		self.inner.poll_accept_uni(waiter)
	}
	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<poll::BiStreams<Self>, Self::Error>> {
		self.inner.poll_accept_bi(waiter)
	}
	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<Self::SendStream, Self::Error>> {
		self.inner.poll_open_uni(waiter, options)
	}
	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<poll::BiStreams<Self>, Self::Error>> {
		self.inner.poll_open_bi(waiter, options)
	}
	fn send_group(&self, priority: i64) -> Option<poll::Ungrouped> {
		self.inner.send_group(priority)
	}
	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		self.inner.send_datagram_buf(payload, options)
	}
	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<bytes::Bytes, Self::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}
	fn max_datagram_size(&self) -> usize {
		self.inner.max_datagram_size()
	}
	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}
	fn address(&self) -> crate::transport::Address {
		self.inner.address()
	}
	fn close(&self, _code: u32, _reason: &str) {}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		self.inner.poll_closed(waiter)
	}
	fn metrics(&self) -> impl crate::transport::Metrics {
		Rate
	}
	fn probe(&self) -> Option<crate::transport::Probe> {
		Some(self.probe.clone())
	}
	fn probes(&self) -> bool {
		true
	}
	fn poll_liveness(&self, waiter: &kio::Waiter, last: Liveness) -> Poll<Liveness> {
		self.liveness
			.poll(waiter, |now| match **now != last {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|now| *now)
	}
}

/// Whether a driver was woken since its last poll, passing the wake to the task running it, if any.
#[derive(Default)]
struct Wake {
	woken: AtomicBool,
	task: futures_util::task::AtomicWaker,
}

impl std::task::Wake for Wake {
	fn wake(self: Arc<Self>) {
		self.woken.store(true, Ordering::Relaxed);
		self.task.wake();
	}
}

/// Run a driver around the session, which only wakes once the session moved, counting its wakes.
/// `KIO_SIM_PROBE=1` also polls it unwoken, which counts nothing.
fn spawn_around<D: crate::clock::Driver + Unpin + 'static>(driver: D, wakes: Arc<AtomicUsize>) {
	let wake = Arc::new(Wake::default());
	let waker = wake.clone().into();
	let mut run = Box::pin(crate::clock::run(driver));
	drop(kio::clock::sim::spawn(std::future::poll_fn(move |cx| {
		wake.task.register(cx.waker());
		if wake.woken.swap(false, Ordering::Relaxed) {
			wakes.fetch_add(1, Ordering::Relaxed);
		}
		run.as_mut().poll(&mut std::task::Context::from_waker(&waker))
	})));
}

/// Everything a poll of the session can move.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
	around: usize,
	sampled: Option<crate::clock::Instant>,
	sampling: bool,
	grace: bool,
	draining: bool,
	supervised: bool,
	ended: bool,
	liveness: Option<Liveness>,
	target: crate::bandwidth::Rate,
}

/// The session's driver, polled by hand.
struct Subject {
	driver: crate::Driver,
	mutant: Mutant,
	link: Link,
	around: Arc<AtomicUsize>,
	wake: Arc<Wake>,
	park: kio::Park,
	deadline: Option<crate::clock::Instant>,
	done: bool,
}

impl Subject {
	fn poll(&mut self) {
		if self.done {
			return;
		}
		self.wake.woken.store(false, Ordering::Relaxed);
		if let Some(supervisor) = &mut self.driver.state().supervisor {
			supervisor.forgets = match self.mutant {
				Mutant::None => (false, false),
				Mutant::Closing => (true, false),
				Mutant::Sample => (false, true),
			};
		}
		let waker = self.wake.clone().into();
		let mut deadline = Ok(None);
		let _ = self.park.poll(&std::task::Context::from_waker(&waker), |waiter| {
			deadline = self.driver.poll(kio::clock::now(), waiter);
			Poll::<()>::Pending
		});
		self.done = deadline.is_err();
		self.deadline = deadline.unwrap_or(None);
	}

	/// Run everything until nothing is woken. Time only moves once every other task parked.
	async fn settle(&mut self) {
		for _ in 0..1000 {
			kio::clock::sleep(Duration::from_nanos(1)).await;
			let due = self.deadline.is_some_and(|at| at <= kio::clock::now());
			if self.done || !(due || self.wake.woken.load(Ordering::Relaxed)) {
				return;
			}
			self.poll();
		}
		panic!("the session never settles: {:?}", self.seen());
	}

	/// Have the next poll read every half, whatever its gate says.
	fn reread(&mut self) {
		let state = self.driver.state();
		Idle::disarm(&mut state.supervising);
		let crate::driver::Protocol::Lite(lite) = &mut state.protocol else {
			unreachable!("a lite session")
		};
		Idle::disarm(&mut lite.control);
		Idle::disarm(&mut lite.receiving);
	}

	fn seen(&mut self) -> Seen {
		let around = self.around.load(Ordering::Relaxed);
		let target = self.link.probe.target();
		let state = self.driver.state();
		let ended = state.result.is_some();
		let supervisor = state.supervisor.as_ref();
		Seen {
			around,
			sampled: supervisor.and_then(|supervisor| supervisor.sampled),
			sampling: supervisor.is_some_and(|supervisor| matches!(supervisor.mode, SamplerMode::Polling { .. })),
			grace: supervisor.is_some_and(|supervisor| supervisor.unconfirmed.is_some()),
			draining: supervisor.is_some_and(|supervisor| matches!(supervisor.drain, Drain::Waiting(_))),
			supervised: supervisor.is_some(),
			ended,
			liveness: supervisor.and_then(|supervisor| supervisor.liveness.as_ref().map(|liveness| *liveness.read())),
			target,
		}
	}
}

struct Observation {
	/// What one more poll sees, then what reading every half sees.
	gated: Seen,
	read: Seen,
	/// Sampled without a stats reader's timer.
	sampled_by_running: bool,
	/// How many groups the local reader got.
	ingested: usize,
}

struct Gates {
	mutant: Mutant,
	events: &'static [Event],
}

impl Gates {
	async fn run(&self, history: &[Event]) -> Observation {
		let around = Arc::new(AtomicUsize::new(0));
		let origin = |hop| {
			let config = crate::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
			let (origin, driver) = crate::origin::Producer::new(config);
			spawn_around(driver, around.clone());
			origin
		};
		let publish = |origin: &crate::origin::Producer, path| {
			let route = origin.route(path, crate::origin::RouteOptions::hidden()).unwrap();
			let track = route.broadcast().create_track("video", timed()).unwrap();
			route.announce().unwrap();
			(route, track)
		};
		// Read every group of `path`, counting them.
		let read = |origin: &crate::origin::Producer, path| {
			let mut follow = origin.consume().follow(path, None).unwrap();
			let groups = Arc::new(AtomicUsize::new(0));
			let count = groups.clone();
			drop(kio::clock::sim::spawn(async move {
				let Ok(Some(remote)) = follow.available().await else {
					return;
				};
				let Ok(mut track) = remote.track("video").unwrap().subscribe(None).await else {
					return;
				};
				while let Ok(Some(mut group)) = track.recv_group().await {
					count.fetch_add(1, Ordering::Relaxed);
					drop(kio::clock::sim::spawn(async move {
						while let Ok(Some(_)) = group.read_frame().await {}
					}));
				}
			}));
			groups
		};

		let (relay, ingress, peer, viewer) = (origin(1), origin(2), origin(3), origin(4));
		let (_media, track) = publish(&relay, "media");
		let (_cam, cam) = publish(&peer, "cam");

		let version: Version = "moq-lite-07".parse().unwrap();
		let (client, server) = memory::pair({
			let mut config = memory::Config::default();
			config.protocol = Some(version.alpn().to_string());
			config
		});
		let raw = client.clone();
		let link = Link {
			inner: server,
			probe: Default::default(),
			liveness: kio::Shared::new(Liveness::Live),
		};
		let dial = crate::Client::new()
			.with_versions(version.into())
			.with_publisher(peer.consume())
			.with_subscriber(viewer.clone());
		let serve = crate::Server::new()
			.with_versions(version.into())
			.with_publisher(relay.consume())
			.with_subscriber(ingress.clone());
		let (client, (session, driver)) = futures_util::future::join(
			async {
				let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
				spawn_around(driver, around.clone());
				session
			},
			async { serve.accept(kio::clock::now(), link.clone()).await.unwrap() },
		)
		.await;
		let mut session = Some(session);
		let mut subject = Subject {
			driver,
			mutant: self.mutant,
			link,
			around: around.clone(),
			wake: Default::default(),
			park: Default::default(),
			deadline: None,
			done: false,
		};
		let watched = read(&viewer, "media");
		let mut group = track.append_next().unwrap();
		subject.poll();
		subject.settle().await;

		// A group is keyed by its first frame's timestamp.
		let mut next = 0;
		let mut frame = |group: &mut crate::group::Producer| {
			let at = Timestamp::from_millis(group.start.max(next)).unwrap();
			next += 1;
			group
				.write_frame(crate::frame::Frame::new(at, b"x".as_slice()))
				.unwrap();
		};
		frame(&mut group);
		subject.settle().await;
		assert_eq!(watched.load(Ordering::Relaxed), 1, "the viewer watches");

		let (mut held, mut ingested) = (Vec::<Box<dyn std::any::Any>>::new(), None);
		let mut sampled_by_running = false;
		for &event in history {
			let before = subject.seen();
			match event {
				Frame => frame(&mut group),
				Tick => kio::clock::sleep(crate::session::Supervisor::POLL_INTERVAL).await,
				Stats => drop(session.as_ref().unwrap().stats()),
				Probe => held.push(Box::new(client.recv_bandwidth())),
				Receive => held.push(Box::new(session.as_ref().unwrap().recv_bandwidth())),
				Reserve => {
					let rate = crate::bandwidth::Rate::from_bps(5_000_000);
					let allocator = session.as_ref().unwrap().allocator();
					held.push(Box::new(allocator.reserve(&track.demand(), rate)));
				}
				Stale => *subject.link.liveness.lock() = Liveness::Stale,
				Token => held.push(Box::new(session.as_ref().unwrap().auth().add(&b"more"[..]).ok())),
				Drain => session.as_ref().unwrap().goaway(crate::goaway::Goaway::new()).unwrap(),
				PeerDrain => client.goaway(crate::goaway::Goaway::new()).unwrap(),
				Ingest => ingested = Some(read(&ingress, "cam")),
				PeerGroup => {
					let mut group = cam.append_next().unwrap();
					let at = Timestamp::from_millis(group.start).unwrap();
					group
						.write_frame(crate::frame::Frame::new(at, b"x".as_slice()))
						.unwrap();
					group.finish().unwrap();
				}
				PeerDatagram => {
					let mut payload = bytes::Bytes::from_static(&[9, 0, 0, b'x']);
					poll::Session::send_datagram_buf(&raw, &mut payload, Default::default()).unwrap();
				}
				Violate => {
					let waiter = &kio::Waiter::noop();
					let Poll::Ready(Ok(mut send)) = poll::Session::poll_open_uni(&raw, waiter, Default::default())
					else {
						panic!("no credit")
					};
					let setup = [crate::lite::DataType::Setup as u8];
					assert!(poll::SendStream::poll_write(&mut send, waiter, &setup).is_ready());
					held.push(Box::new(send));
				}
				Abort => session
					.as_ref()
					.unwrap()
					.abort(crate::Error::Session(crate::SessionError::Internal)),
				Close => session.as_ref().unwrap().start_close(),
				Leave => drop(session.take()),
			}
			subject.settle().await;
			let after = subject.seen();
			sampled_by_running |= event == Frame && !after.sampling && before.sampled != after.sampled;
		}

		// Work that notifies nobody waits for the next poll, such as the next frame's.
		subject.poll();
		subject.settle().await;
		let gated = subject.seen();
		subject.reread();
		subject.poll();
		subject.settle().await;
		Observation {
			gated,
			read: subject.seen(),
			sampled_by_running,
			ingested: ingested.map_or(0, |groups| groups.load(Ordering::Relaxed)),
		}
	}
}

impl History for Gates {
	type Event = Event;
	type Observation = Observation;

	fn events(&self, history: &[Event], _: &Observation, out: &mut Vec<Event>) {
		let closed = history
			.iter()
			.any(|event| matches!(event, Violate | Abort | Close | Leave));
		out.extend(self.events.iter().copied().filter(|event| match event {
			Frame | Tick => true,
			PeerGroup => !closed,
			event => !closed && !history.contains(event),
		}));
	}

	fn replay(&self, history: &[Event], _: &mut klaw::ReplayCx) -> Result<Observation, Disabled> {
		Ok(kio::clock::sim::run_seeded(0, Box::pin(self.run(history))))
	}

	fn invariant(&self, seen: &Observation) -> Result<(), &'static str> {
		match seen.gated == seen.read {
			true => Ok(()),
			false => Err("Stranded"),
		}
	}
}

fn gates(mutant: Mutant, events: &'static [Event]) -> Gates {
	Gates { mutant, events }
}

#[test]
#[cfg_attr(miri, ignore = "replays in-memory connections")]
fn no_gate_strands_a_wake() {
	klaw::history(gates(Mutant::None, &EVENTS))
		.up_to(2)
		.cover("a session ends", |_, seen| !seen.gated.supervised)
		.cover("a session drains", |_, seen| seen.gated.draining)
		.cover("the peer's groups arrive", |_, seen| seen.ingested > 0)
		.cover("the peer goes quiet", |_, seen| {
			seen.gated.liveness == Some(Liveness::Stale)
		})
		.check()
		.unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "replays in-memory connections")]
fn no_gate_strands_what_notifies_nobody() {
	klaw::history(gates(Mutant::None, &QUIET))
		.up_to(4)
		.cover("a frame samples for PROBE", |_, seen| seen.sampled_by_running)
		.cover("an inner close starts its grace", |_, seen| seen.gated.grace)
		.cover("the grace ends the session", |_, seen| !seen.gated.supervised)
		.check()
		.unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "replays in-memory connections")]
fn a_skipped_disarm_strands_work() {
	for (mutant, trace) in [(Mutant::Closing, &[Violate][..]), (Mutant::Sample, &[Stats, Tick][..])] {
		let Err(klaw::Error::Violation(broken)) = klaw::history(gates(mutant, &QUIET)).up_to(3).check() else {
			panic!("{mutant:?} strands nothing")
		};
		assert_eq!((broken.rule, &broken.trace()[..]), ("Stranded", trace), "{mutant:?}");
	}
}
