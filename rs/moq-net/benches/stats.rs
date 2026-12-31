//! Drain benchmark for the stats registry: [`stats::Registry::report`] refilling
//! one reused report, swept over broadcasts, tiers, labels, sessions and connections
//! so a cost that grows faster than the entries it reports shows up as a slope.
//!
//! The `write` benches time one payload bump through each kind of meter, and the `tracks`
//! benches tagged sessions subscribing to, fetching, and reading the tracks of one
//! broadcast, swept over sessions and tracks, with each session's tracks kept apart
//! ([`stats::Config::tracks`]) or not.
//!
//! Run with `cargo bench -p moq-net --bench stats`.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use std::fmt;

/// Two swept counts, named `<outer>x<inner>`.
#[derive(Clone, Copy)]
struct Case(usize, usize);

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}x{}", self.0, self.1)
	}
}

fn cases(outer: &[usize], inner: &'static [usize]) -> Vec<Case> {
	outer
		.iter()
		.flat_map(|&a| inner.iter().map(move |&b| Case(a, b)))
		.collect()
}

/// Labels, sessions per label, and connections per session, named
/// `<labels>x<sessions>/connections=<connections>`.
#[derive(Clone, Copy)]
struct Walk {
	labels: usize,
	sessions: usize,
	connections: usize,
}

impl fmt::Display for Walk {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}x{}/connections={}", self.labels, self.sessions, self.connections)
	}
}

fn walks() -> Vec<Walk> {
	[1, 100, 1_000]
		.into_iter()
		.flat_map(|labels| {
			[1, 10].into_iter().flat_map(move |sessions| {
				[0, 1, 4].map(|connections| Walk {
					labels,
					sessions,
					connections,
				})
			})
		})
		.collect()
}

mod stats {
	use futures_util::FutureExt;
	use moq_net::{origin, stats, transport};
	use swole::bench;

	use super::{Case, Walk, cases, walks};

	/// A registry holding one live announce entry per `(broadcast, tier)`, and the report it
	/// refills. The handles are held: dropping them would close the entries and prune them.
	struct Registry {
		registry: stats::Registry,
		report: stats::Report,
		_driver: origin::Driver,
		_publishers: Vec<origin::Route>,
		_cursors: Vec<origin::Routes>,
	}

	/// Every broadcast records under every tier.
	fn registry(Case(broadcasts, tiers): Case) -> Registry {
		let registry = stats::Registry::new(stats::Config::new().with_max_entries_per_prefix(broadcasts));
		let (producer, driver) = origin::Producer::new(origin::Config::default());
		let publishers = (0..broadcasts)
			.map(|i| {
				producer
					.route(format!("room/{i}"), moq_net::origin::RouteOptions::default())
					.unwrap()
			})
			.collect();
		let cursors = (0..tiers)
			.map(|t| {
				let session = registry
					.tier(stats::Tier::new(moq_net::Path::new(&format!("tier{t}")).unwrap()))
					.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root")));
				let mut cursor = producer.consume().with_stats(session).routes();
				// Each announce the cursor replays records under its tier.
				while cursor.next().now_or_never().flatten().is_some() {}
				cursor
			})
			.collect();
		let mut report = stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(
			report.traffic.len(),
			broadcasts * tiers,
			"one entry per broadcast and tier"
		);
		Registry {
			registry,
			report,
			_driver: driver,
			_publishers: publishers,
			_cursors: cursors,
		}
	}

	#[bench(args = [Case(100, 1), Case(1_000, 1), Case(100, 10), Case(1_000, 10)], setup = registry)]
	fn report(input: &mut Registry) {
		input.registry.report(&mut input.report, moq_net::clock::Instant::now())
	}

	/// A registry with a request context per root and tier, and the last tier's handle.
	struct Requests {
		_registry: stats::Registry,
		_contexts: Vec<stats::Session>,
		handle: stats::Handle,
		root: String,
	}

	fn requests(Case(roots, tiers): Case) -> Requests {
		let registry = stats::Registry::new(stats::Config::new().with_max_entries_per_prefix(roots));
		let mut contexts = Vec::new();
		for tier in 0..tiers {
			let handle = registry.tier(stats::Tier::new(moq_net::Path::new(&format!("tier{tier}")).unwrap()));
			for root in 0..roots {
				let path = moq_net::Path::new(&format!("room/{root}")).unwrap();
				contexts.push(handle.request(stats::SessionInfo::new(path.clone())));
			}
		}
		let handle = registry.tier(stats::Tier::new(
			moq_net::Path::new(&format!("tier{}", tiers - 1)).unwrap(),
		));
		Requests {
			_registry: registry,
			_contexts: contexts,
			handle,
			root: format!("room/{}", roots - 1),
		}
	}

	/// Drops the request context inside the call, as a request that ends does.
	#[bench(args = cases(&[1, 100, 1000], &[1, 10]), setup = requests)]
	fn request(input: &Requests) {
		let path = moq_net::Path::new(&input.root).unwrap();
		drop(std::hint::black_box(
			input.handle.request(stats::SessionInfo::new(path.clone())),
		));
	}

	mod write {
		use moq_net::{fuzz, stats};
		use swole::bench;

		fn path() -> (stats::Registry, fuzz::Meter) {
			let registry = stats::Registry::new(stats::Config::new());
			let meter = fuzz::path_meter(&registry, &stats::Tier::default(), "room/live");
			(registry, meter)
		}

		#[bench(setup = path)]
		fn path_bytes((_, meter): &(stats::Registry, fuzz::Meter)) {
			meter.bytes(1)
		}

		fn session() -> (stats::Registry, fuzz::Meter) {
			let registry = stats::Registry::new(stats::Config::new());
			let meter = fuzz::session_meter(&registry, stats::Tier::default(), "root", "room/live");
			(registry, meter)
		}

		#[bench(setup = session)]
		fn session_bytes((_, meter): &(stats::Registry, fuzz::Meter)) {
			meter.bytes(1)
		}

		fn track() -> (stats::Registry, fuzz::Meter) {
			let registry = stats::Registry::new(stats::Config::new().with_tracks(true));
			let meter = fuzz::track_meter(&registry, stats::Tier::default(), "root", "room/live", "video");
			(registry, meter)
		}

		/// A session's meter narrowed to one track, which also counts the track's bytes.
		#[bench(setup = track)]
		fn track_bytes((_, meter): &(stats::Registry, fuzz::Meter)) {
			meter.bytes(1)
		}
	}

	/// Tagged sessions reading tracks of one broadcast through the model, as a relay's
	/// egress does, swept over `<sessions>x<tracks>/tracks=<kept>`. With `kept`, each session
	/// counts each track it reads apart, so a cost that grows with either axis beyond the
	/// reads shows up as a slope; without, it is the default path every relay runs.
	mod tracks {
		use std::fmt;
		use std::hint::black_box;
		use std::task::Poll;

		use moq_net::{Timestamp, broadcast, frame::Frame, origin, stats, track};
		use swole::bench;

		use super::super::{Case, cases};

		/// Sessions and tracks, and whether each session keeps its tracks apart.
		#[derive(Clone, Copy)]
		struct Sweep {
			case: Case,
			kept: bool,
		}

		impl fmt::Display for Sweep {
			fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
				write!(f, "{}/tracks={}", self.case, self.kept)
			}
		}

		fn sweep() -> Vec<Sweep> {
			[false, true]
				.into_iter()
				.flat_map(|kept| {
					cases(&[1, 10, 100], &[1, 10, 100])
						.into_iter()
						.map(move |case| Sweep { case, kept })
				})
				.collect()
		}

		fn items(
			Sweep {
				case: Case(sessions, tracks),
				..
			}: Sweep,
		) -> usize {
			sessions * tracks
		}

		/// One broadcast of `tracks` tracks, each holding one finished group, and one
		/// tagged session per reader, each with its view of the broadcast.
		struct Tracks {
			_registry: stats::Registry,
			driver: origin::Driver,
			_route: origin::Route,
			tracks: Vec<track::Producer>,
			names: Vec<String>,
			sessions: Vec<stats::Session>,
			broadcasts: Vec<broadcast::Consumer>,
			waiter: kio::Waiter,
			/// The next group's key.
			next: u64,
		}

		fn setup(
			Sweep {
				case: Case(sessions, tracks),
				kept,
			}: Sweep,
		) -> Tracks {
			let registry = stats::Registry::new(stats::Config::new().with_tracks(kept));
			let (producer, driver) = origin::Producer::new(origin::Config::default());
			let route = producer.route("room", origin::RouteOptions::default()).unwrap();
			let names: Vec<String> = (0..tracks).map(|i| format!("track{i}")).collect();
			let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
			let tracks: Vec<_> = names
				.iter()
				.map(|name| {
					let track = route.broadcast().create_track(name.as_str(), info.clone()).unwrap();
					track
						.append_group(Frame::new(Timestamp::ZERO, &b"frame"[..]))
						.unwrap()
						.finish()
						.unwrap();
					track
				})
				.collect();
			route.announce().unwrap();
			let sessions: Vec<_> = (0..sessions)
				.map(|i| {
					registry.tier(stats::Tier::default()).session(stats::SessionInfo::new(
						moq_net::Path::new(&format!("session{i}")).unwrap(),
					))
				})
				.collect();
			let waiter = kio::Waiter::noop();
			let mut driver = driver;
			let broadcasts = sessions
				.iter()
				.map(|session| {
					let mut pending = producer.consume().with_stats(session.clone()).request("room", None);
					resolve(&mut driver, &waiter, &mut *pending).unwrap()
				})
				.collect();
			Tracks {
				_registry: registry,
				driver,
				_route: route,
				tracks,
				names,
				sessions,
				broadcasts,
				waiter,
				next: 1,
			}
		}

		/// Poll `pending` to its answer, running the origin's driver between polls.
		fn resolve<T: kio::Task>(driver: &mut origin::Driver, waiter: &kio::Waiter, pending: &mut T) -> T::Output {
			for _ in 0..10 {
				if let Poll::Ready(output) = pending.poll(waiter) {
					return output;
				}
				driver.poll(moq_net::clock::Instant::now(), waiter).unwrap();
			}
			panic!("a local request resolves once the driver runs");
		}

		impl Tracks {
			fn subscribe(&mut self, session: usize, track: usize) -> track::Subscriber {
				let mut pending = self.broadcasts[session]
					.track(&self.names[track])
					.unwrap()
					.subscribe(None);
				resolve(&mut self.driver, &self.waiter, &mut *pending).unwrap()
			}
		}

		/// Every session subscribes to every track and drops the subscription, as viewers
		/// joining and leaving do.
		#[bench(args = sweep(), setup = setup, items = items)]
		fn subscribe_churn(input: &mut Tracks) {
			for session in 0..input.broadcasts.len() {
				for track in 0..input.names.len() {
					black_box(input.subscribe(session, track));
				}
			}
		}

		/// Every session fetches each track's group, reads its frame, and drops it, one
		/// fetch after another.
		#[bench(args = sweep(), setup = setup, items = items)]
		fn fetch_churn(input: &mut Tracks) {
			for session in 0..input.broadcasts.len() {
				for track in 0..input.names.len() {
					let consumer = input.broadcasts[session].track(&input.names[track]).unwrap();
					let mut pending = consumer.fetch_group(0, None);
					let mut group = resolve(&mut input.driver, &input.waiter, &mut *pending).unwrap();
					let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&input.waiter) else {
						panic!("a finished group reads at once");
					};
					black_box(frame);
				}
			}
		}

		/// The sessions' subscriptions to every track, beside the broadcast they read.
		struct Fanout {
			tracks: Tracks,
			subscribers: Vec<track::Subscriber>,
		}

		fn fanout(sweep: Sweep) -> Fanout {
			let mut tracks = setup(sweep);
			let mut subscribers = Vec::new();
			for session in 0..tracks.broadcasts.len() {
				for track in 0..tracks.names.len() {
					let mut subscriber = tracks.subscribe(session, track);
					// The group from before the subscription, if it is handed out.
					while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&tracks.waiter) {}
					subscribers.push(subscriber);
				}
			}
			let room = moq_net::Path::from_static("room");
			let counted = tracks.sessions[0]
				.track(&room, &tracks.names[0])
				.map(|entry| entry.egress.subscriptions);
			let want = sweep.kept.then_some(1);
			assert_eq!(counted, want, "each session counts the tracks it reads, if kept apart");
			Fanout { tracks, subscribers }
		}

		/// One finished group on every track, read whole by every session's subscriber.
		#[bench(args = sweep(), setup = fanout, items = items)]
		fn fanout_group(input: &mut Fanout) {
			let at = Timestamp::from_millis(input.tracks.next).unwrap();
			input.tracks.next += 1;
			for track in &input.tracks.tracks {
				track
					.append_group(Frame::new(at, &b"frame"[..]))
					.unwrap()
					.finish()
					.unwrap();
			}
			let waiter = &input.tracks.waiter;
			for subscriber in &mut input.subscribers {
				let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(waiter) else {
					panic!("a finished group is handed out at once");
				};
				let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(waiter) else {
					panic!("a finished group reads at once");
				};
				black_box(frame);
			}
		}
	}

	/// A registry with sessions on every label, each with live connections, and the report
	/// it refills.
	struct Sessions {
		registry: stats::Registry,
		report: stats::Report,
		_contexts: Vec<stats::Session>,
		_wires: Vec<stats::Wire>,
	}

	fn sessions(walk: Walk) -> Sessions {
		let Walk {
			labels,
			sessions,
			connections,
		} = walk;
		let registry = stats::Registry::new(stats::Config::new().with_max_entries_per_prefix(labels));
		let handle = registry.tier(stats::Tier::default());
		let contexts: Vec<_> = (0..labels)
			.flat_map(|label| {
				let handle = handle.clone();
				(0..sessions).map(move |_| {
					handle.session(moq_net::stats::SessionInfo::new(
						moq_net::Path::new(&format!("project/key/{label}")).unwrap(),
					))
				})
			})
			.collect();
		let wires = contexts
			.iter()
			.flat_map(|session| {
				(0..connections).map(move |_| {
					let counters = transport::Wire::new();
					counters.set_sent_bytes(100);
					counters.set_received_bytes(200);
					session.wire(counters)
				})
			})
			.collect();
		let mut report = stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(report.sessions.len(), labels);
		for row in &report.sessions {
			assert_eq!(row.presence.sessions_started, sessions as u64);
			assert_eq!(row.presence.wire_tx, (sessions * connections * 100) as u64);
			assert_eq!(row.presence.wire_rx, (sessions * connections * 200) as u64);
		}
		Sessions {
			registry,
			report,
			_contexts: contexts,
			_wires: wires,
		}
	}

	/// Include the live transport walk, independently swept over labels, sessions and connections.
	#[bench(args = walks(), setup = sessions, items = |walk: Walk| walk.labels * walk.sessions)]
	fn session_report(input: &mut Sessions) {
		input.registry.report(&mut input.report, moq_net::clock::Instant::now())
	}

	/// Sessions on every label, the last label's moving.
	struct Retag {
		_registry: stats::Registry,
		tier: stats::Tier,
		_contexts: Vec<stats::Session>,
		moving: Vec<stats::Session>,
		labels: usize,
	}

	fn retagging(Case(labels, sessions): Case) -> Retag {
		let registry = stats::Registry::new(stats::Config::new());
		let tier = stats::Tier::default();
		let handle = registry.tier(tier.clone());
		let mut contexts: Vec<_> = (0..labels)
			.flat_map(|label| {
				let handle = handle.clone();
				(0..sessions).map(move |_| {
					handle.session(moq_net::stats::SessionInfo::new(
						moq_net::Path::new(&format!("project/key/{label}")).unwrap(),
					))
				})
			})
			.collect();
		let moving = contexts.split_off(contexts.len() - sessions);
		Retag {
			_registry: registry,
			tier,
			_contexts: contexts,
			moving,
			labels,
		}
	}

	/// Move every session on one label to another and back, as a revalidation that relabels
	/// a whole project does. Per-session cost should stay flat as sessions and labels grow.
	#[bench(args = cases(&[1, 100], &[1, 100, 10_000]), setup = retagging, items = |Case(_, sessions)| sessions * 2)]
	fn retag(input: &Retag) {
		for session in input.moving.iter().rev() {
			session.retag(input.tier.clone(), moq_net::Path::from_static("project/moved"), None);
		}
		for session in input.moving.iter().rev() {
			session.retag(
				input.tier.clone(),
				moq_net::Path::new(&format!("project/key/{}", input.labels - 1)).unwrap(),
				None,
			);
		}
	}
}

fn main() {
	swole::main();
}
