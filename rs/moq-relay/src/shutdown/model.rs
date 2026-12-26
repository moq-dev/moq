//! Replay each bounded schedule on fresh handles. Cloning the handles for klaw
//! would otherwise share the watches, admission permits and peer table across branches.
//! Here disconnects are external inputs to the observer. cluster::model::handoff
//! checks the dial supervisor that produces them.

use super::Observer;
use crate::{
	auth::Granted,
	cluster::{Cluster, Options, PeerKey},
	session,
};
use futures_util::FutureExt;
use klaw::{Disabled, Explore, Fair, Machine, Property};
use moq_tokio::connection::Observation;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Event {
	Replace,
	Retire,
	Start,
	Deadline,
	Close,
	Report,
	/// The HTTP response in flight when the drain starts ends.
	Respond,
	Leave,
}

use Event::*;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Drain {
	history: Vec<Event>,
	drained: bool,
}

impl Drain {
	fn saw(&self, event: Event) -> bool {
		self.history.contains(&event)
	}

	fn replay(&self) -> bool {
		let window = Duration::from_secs(1);
		let clock = kio::clock::Installed::current().unwrap();
		let (trigger, observer) = Observer::new(window);
		let (cluster, _driver) = Cluster::new(Options {
			shutdown: Some(observer.clone()),
			// The default cache reads host memory, once per replay.
			cache: Some(crate::cache::Cache::unbounded()),
			..Default::default()
		})
		.unwrap();
		let grant = moq_auth::Grant::new(moq_auth::Prefixes::new(), moq_auth::Prefixes::all());
		let tenant = cluster
			.subscriber(&Granted::new("room", &grant).unwrap())
			.unwrap()
			.consume();
		let nodes = &cluster.shared.nodes;
		let peer = PeerKey::canonicalize("https://peer.example/");
		let connect = |id| {
			let dial = nodes.dial(&peer);
			dial.observe(
				id,
				&Observation::connected(moq_tokio::Transport::Quic, moq_net::Version::ALL[0]),
			);
			let link = cluster.peer_link(moq_auth::Link::Peer);
			let route = link
				.subscriber()
				.route(format!("room/{id}"), Default::default())
				.unwrap();
			let sibling = link
				.subscriber()
				.route(format!("room2/{id}"), Default::default())
				.unwrap();
			(dial, route, sibling, link)
		};
		let mut old = Some(connect(1));
		let mut new = None;
		let mut client = Some(observer.serve());
		let mut response = Some(observer.serve_http());
		let registry = session::Registry::new();
		let mut registration =
			Some(registry.register(moq_auth::Request::new("relay", moq_auth::Transport::Quic, "room")));
		let mut drain = std::pin::pin!(observer.drained());
		assert!(drain.as_mut().now_or_never().is_none());

		for event in &self.history {
			match event {
				Replace => new = Some(connect(2)),
				Retire => old = None,
				Start => trigger.start(),
				Deadline => {
					let deadline = observer.deadline();
					clock.advance(window).unwrap();
					trigger.start();
					assert_eq!(observer.deadline(), deadline);
					let late = observer.serve();
					assert!(matches!(late.count, super::Count::Uncounted));
				}
				Close => {
					let guard = client.as_mut().unwrap();
					guard.closed();
					guard.closed();
					registration.as_ref().unwrap().closed();
				}
				Report => {
					client = None;
					registration = None;
				}
				Respond => drop(response.take()),
				Leave => new = None,
			}
		}

		let snapshot = cluster.peers().snapshot();
		let [node] = snapshot.peers.as_slice() else {
			panic!("dial history lost")
		};
		let ids: Vec<_> = node.connections.iter().map(|connection| connection.id).collect();
		let expected: Vec<_> = [old.as_ref().map(|_| 1), new.as_ref().map(|_| 2)]
			.into_iter()
			.flatten()
			.collect();
		assert_eq!(ids, expected);
		let mut routes = tenant.routes();
		let mut visible: Vec<_> = std::iter::from_fn(|| routes.try_next())
			.map(|route| route.announce.prefix.to_string())
			.collect();
		visible.sort();
		assert_eq!(visible, expected.iter().map(u64::to_string).collect::<Vec<_>>());
		assert!(node.last_connected.is_some());
		let listed = registry.list(&session::Filter::default());
		assert_eq!(listed.len(), usize::from(client.is_some()));
		if let Some(entry) = listed.first() {
			assert_eq!(entry.closed.is_some(), self.saw(Close));
		}
		let accepted = !self.saw(Close);
		// Nothing closes a response at the deadline: the drain just stops waiting for it.
		let responding = !self.saw(Respond) && !self.saw(Deadline);
		let serving = accepted || responding;
		assert_eq!(observer.wait_accepted(false).now_or_never().is_some(), !serving);
		assert_eq!(observer.wait_accepted(true).now_or_never().is_some(), serving);
		assert_eq!(observer.tally().open, ids.len() + usize::from(accepted));
		assert_eq!(
			observer.tally().ending,
			usize::from(self.saw(Close) && !self.saw(Report))
		);

		let result = drain.as_mut().now_or_never();
		if let Some(result) = result {
			assert!(self.saw(Start) && client.is_none() && ids.is_empty() && !responding);
			let before = |a, b| self.history.iter().position(|e| *e == a) < self.history.iter().position(|e| *e == b);
			assert_eq!(
				result.ending,
				usize::from(self.saw(Deadline) && before(Close, Deadline) && before(Deadline, Report))
			);
		}
		result.is_some()
	}
}

impl Machine for Drain {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		if self.drained || self.saw(event) {
			return Err(Disabled);
		}
		match event {
			Start if !self.saw(Replace) => return Err(Disabled),
			Deadline if !self.saw(Start) => return Err(Disabled),
			Report if !self.saw(Close) => return Err(Disabled),
			Leave if !self.saw(Start) || !(self.saw(Close) && self.saw(Respond) || self.saw(Deadline)) => {
				return Err(Disabled);
			}
			_ => {}
		}
		self.history.push(event);
		self.drained = self.replay();
		Ok(())
	}
}

impl Explore for Drain {
	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Replace, Retire, Start, Deadline, Close, Report, Respond, Leave]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		self.drained.then_some(()).ok_or("drain stranded")
	}
}

impl Fair for Drain {
	type Class = Event;

	// The runtime advances time and services dial cancellation, close and end
	// reporting. A client need never leave voluntarily before the deadline, and a
	// stalled response need never end.
	fn fairness(&self, event: &Event) -> Option<Event> {
		(*event != Respond && (*event != Close || self.saw(Deadline))).then_some(*event)
	}

	fn strong(_: &Event) -> bool {
		false
	}
}

#[test]
fn replacement_and_drain() {
	// Poll outside a Tokio task. Otherwise unrelated branches spend the
	// same cooperative budget and wait_for can yield on an already true predicate.
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let _entered = runtime.enter();
	kio::clock::Manual::new().install(runtime.handle());
	klaw::checker(Drain::default())
		.exact()
		.live(&[Property::<Drain>::leads_to(
			"shutdown completes",
			|s| s.saw(Start),
			|s| s.drained,
		)])
		.unwrap();
	// Replay complete witnesses directly to avoid searching the graph a
	// second time for each ordering.
	for schedule in [
		&[Replace, Start, Deadline, Leave, Retire, Close, Report][..],
		&[Retire, Replace, Start, Close, Deadline, Report, Leave][..],
		&[Replace, Retire, Start, Close, Report, Respond, Leave][..],
		&[Replace, Retire, Start, Respond, Close, Leave, Report][..],
	] {
		let mut drain = Drain::default();
		for &event in schedule {
			drain.step(event, &mut Vec::new()).unwrap();
		}
		assert!(drain.drained, "{schedule:?}");
	}
}
