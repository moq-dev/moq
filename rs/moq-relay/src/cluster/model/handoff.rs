//! Rotate the dial's token over a live simulated peer. Race shutdown with
//! replacement SETUP and with retirement of the predecessor.
use crate::{
	cluster::{Cluster, DialTarget, token::Credential},
	shutdown::Observer,
	sim,
};
use futures_util::{FutureExt, StreamExt};
use kio::clock::sim::{idle, run_seeded, spawn};
use klaw::{Disabled, Fair, Fairness, Machine, Property};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Event {
	Rotate,
	Accept,
	Start,
	Settle,
}
use Event::*;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Handoff {
	history: Vec<Event>,
	retired: bool,
	drained: bool,
}

impl Handoff {
	async fn replay(&self) -> (bool, bool) {
		let net = sim::Net::new();
		let origin = sim::origin();
		let _route = origin.route("room/live", Default::default()).unwrap();
		let mut links = net.listen("b");
		let mut setup = async || {
			let (link, version) = links.next().await.unwrap();
			let closer = link.closer();
			let server = moq_net::Server::new()
				.with_versions(version.into())
				.with_publisher(origin.consume())
				.with_subscriber(sim::origin());
			let handshake = server.handshake(moq_net::clock::Instant::now(), link).await.unwrap();
			(handshake, closer)
		};
		let accept = async |handshake: moq_net::server::Handshake| {
			let (session, driver) = handshake.ok().await.unwrap();
			drop(spawn(moq_net::clock::run(driver)));
			session
		};
		let (trigger, shutdown) = Observer::new(Duration::from_secs(1));
		let mut options = net.options("a", &[]);
		options.shutdown = Some(shutdown.clone());
		let (cluster, driver) = Cluster::new(options).unwrap();
		drop(spawn(async move { driver.run().await.unwrap() }));
		let cluster = cluster.with_connect(Default::default(), Default::default());
		let target = DialTarget::parse(&net.url("b")).unwrap();
		let key = target.key.clone();
		let own = tokio::sync::watch::Sender::new(DialTarget {
			token: Some("old".to_owned()),
			..target
		});
		let credential = Credential::new(own.subscribe(), &tokio::sync::watch::Sender::new(None).subscribe());
		let nodes = &cluster.shared.nodes;
		let dial = nodes.dial(&key);
		let supervisor = spawn(cluster.clone().supervise_remote(credential, dial));
		let old = accept(setup().await.0).await;
		idle().await;
		let connections = || {
			cluster.peers().snapshot().peers[0]
				.connections
				.iter()
				.map(|c| c.id)
				.collect::<Vec<_>>()
		};
		let visible = || {
			let mut routes = cluster.origin.consume().routes();
			std::iter::from_fn(|| routes.try_next())
				.any(|r| r.announce.prefix.as_str() == "room/live" && r.announce.route.available())
		};
		let initial = connections();
		assert_eq!(initial.len(), 1);
		assert!(visible());
		// Removing the only token requires a fresh connection on every version.
		let mut events = self.history.iter().copied().peekable();
		assert_eq!(events.next(), Some(Rotate));
		own.send_modify(|target| target.token = None);
		let (pending, link) = setup().await;
		assert!(!link.is_closed());
		// Keep the unanswered handshake alive through drain so the server
		// cannot close the transport on the dialer's behalf.
		let replacement = if events.next_if_eq(&Accept).is_some() {
			Some(accept(pending).await)
		} else {
			None
		};
		for event in events {
			match event {
				Rotate | Accept => unreachable!(),
				Start => trigger.start(),
				Settle => {
					// Run all woken tasks and advance to every armed timer. No event
					// closes a session or drops a route on the supervisor's behalf.
					idle().await;
					assert_eq!(net.accepted("b"), 2);
					assert!(old.closed().now_or_never().is_some());
					let started = shutdown.deadline().is_some();
					let ids = connections();
					assert!(!ids.contains(&initial[0]));
					assert_eq!(ids.len(), usize::from(!started));
					assert_eq!(visible(), !started);
					assert_eq!(link.is_closed(), started);
					if let Some(session) = &replacement {
						assert_eq!(session.closed().now_or_never().is_some(), started);
					}
				}
			}
		}
		let retired = old.closed().now_or_never().is_some();
		let drained =
			supervisor.now_or_never().transpose().unwrap().is_some() && shutdown.drained().now_or_never().is_some();
		(retired, drained)
	}
}

impl Machine for Handoff {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if self.drained
			|| match event {
				Accept => self.history.as_slice() != [Rotate],
				Rotate => !self.history.is_empty(),
				Start => self.history.is_empty() || self.history.contains(&Start),
				Settle => !matches!(self.history.last(), Some(Accept | Start)),
			} {
			return Err(Disabled);
		}
		let next = cx.mutate();
		next.history.push(event);
		(next.retired, next.drained) = run_seeded(0, next.replay());
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Rotate, Accept, Start, Settle]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		(self.retired && self.drained).then_some(()).ok_or("handoff stranded")
	}
}

impl Fair for Handoff {
	type Class = Event;

	fn fairness(&self, event: &Event, _: &Self, out: &mut Vec<Fairness<Event>>) {
		// The peer eventually answers unless shutdown interrupts SETUP.
		if matches!(event, Accept | Settle) {
			out.push(Fairness::Weak(*event));
		}
	}
}

#[test]
fn dial_replacement_and_shutdown() {
	// The full relay futures need the same stack as the other simulated dial tests.
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(|| {
			klaw::checker(Handoff::default())
				.live(&[
					Property::<Handoff>::leads_to("old session leaves", |s| s.history.contains(&Rotate), |s| s.retired),
					Property::<Handoff>::leads_to(
						"dial supervisor and drain finish",
						|s| s.history.contains(&Start),
						|s| s.drained,
					),
				])
				// Render the trace before panicking: Debug reruns the simulator.
				.map_err(|err| format!("{err:?}"))
				.unwrap();
			for events in [
				&[Rotate, Start, Settle][..],
				&[Rotate, Accept, Start, Settle],
				&[Rotate, Accept, Settle, Start, Settle],
			] {
				let mut walk = klaw::walk(Handoff::default());
				let handoff = walk
					.run(events.iter().copied())
					.map_err(|err| format!("{err:?}"))
					.unwrap();
				assert!(handoff.retired && handoff.drained, "{events:?}");
			}
		})
		.unwrap()
		.join()
		.unwrap();
}
