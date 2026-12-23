//! A lite-05/06 copy asked for a backlog asks its publisher where the live edge is, for the live
//! joins that wait on it. However that ends, they resolve.

use super::*;
use crate::transport::poll::{RecvStream as _, SendStream as _};
use track::{Range, Start};

/// The newest group, from which a reader may fall 30 seconds behind.
fn live() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::from_secs(30)),
	})])
}

struct Upstream {
	serve: TrackServe,
	serving: ServeLoop,
	peer: crate::transport::memory::Session,
	_broadcast: crate::broadcast::Producer,
}

type Bi = (
	<crate::transport::memory::Session as crate::transport::poll::Session>::SendStream,
	<crate::transport::memory::Session as crate::transport::poll::Session>::RecvStream,
);

impl Upstream {
	fn new(version: Version, config: crate::transport::memory::Config) -> Self {
		let (session, peer) = crate::transport::memory::pair(config);
		let subscriber = pipelining(crate::driver::Transport::new(session), version);
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
		Self {
			serve,
			serving,
			peer,
			_broadcast: broadcast,
		}
	}

	fn poll(&mut self) {
		assert!(self.serving.poll(&self.serve, &kio::Waiter::noop()).is_pending());
	}

	/// Run the serve loop for `time`, its timers included.
	async fn run(&mut self, time: Duration) {
		let (serve, serving) = (&self.serve, &mut self.serving);
		let driven = kio::wait(|waiter| serving.poll(serve, waiter).map(drop));
		assert!(kio::clock::timeout(time, driven).await.is_err(), "the feed goes on");
	}

	/// The next SUBSCRIBE the copy sent, and the stream to answer it on.
	async fn asked(&mut self) -> (lite::Subscribe<'static>, Bi) {
		let (send, mut recv) = kio::wait(|waiter| self.peer.poll_accept_bi(waiter)).await.unwrap();
		let mut wire = Vec::new();
		while let Poll::Ready(Ok(Some(chunk))) = recv.poll_read_chunk(&kio::Waiter::noop(), usize::MAX) {
			wire.extend_from_slice(&chunk);
		}
		let (msg, _) = sent_subscribe(&wire, self.serve.subscriber.version);
		(msg, (send, recv))
	}

	fn land(&self, key: u64) {
		let mut group = self.serving.serving.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
}

async fn answer(version: Version, send: &mut Bi, start: u64) {
	let start = encode_responses(
		version,
		[lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(start),
			largest: lite::Edge::Unknown,
		})],
	);
	kio::wait(|waiter| send.0.poll_write(waiter, &start)).await.unwrap();
}

fn next(reader: &mut track::Subscriber) -> Option<u64> {
	(reader.recv_group().now_or_never()).map(|group| group.unwrap().expect("the track is live").start)
}

/// A publisher that refuses the probe, ends it, or loses its group's stream still leaves the
/// join somewhere: at the start the probe was told, or else at the newest group held.
#[kio::test]
async fn a_join_resolves_however_its_probe_ends() {
	#[derive(Debug, Clone, Copy)]
	enum End {
		Refused,
		Finished,
		Lost,
	}
	for (end, want) in [(End::Refused, 2), (End::Finished, 9), (End::Lost, 9)] {
		let version = Version::Lite06;
		let mut upstream = Upstream::new(version, Default::default());
		let mut reader = upstream.serving.serving.subscribe(live());
		upstream.poll();
		let (probe, mut asked) = upstream.asked().await;
		assert_eq!(probe.max_delay, Some(Duration::ZERO), "the probe goes first");
		let (feed, _feed) = upstream.asked().await;
		assert_eq!(feed.max_delay, Some(Duration::from_secs(30)));

		for key in 0..=2 {
			upstream.land(key);
		}
		upstream.poll();
		assert_eq!(next(&mut reader), None, "{end:?}: a backlog is not the live edge");

		match end {
			End::Refused => asked.0.reset(crate::StreamError::Cancel.to_code()),
			End::Finished => {
				answer(version, &mut asked, 9).await;
				asked.0.finish().unwrap();
			}
			End::Lost => {
				answer(version, &mut asked, 9).await;
				upstream.poll();
				assert_eq!(next(&mut reader), None, "{end:?}: its group may still come");
				upstream.run(crate::ledger::GRACE * 2).await;
			}
		}
		upstream.poll();
		assert!(upstream.serving.probe.is_none(), "{end:?}");
		assert_eq!(
			upstream.serve.subscriber.subscribes.lock().len(),
			1,
			"{end:?}: only the feed"
		);
		if want == 9 {
			assert_eq!(next(&mut reader), None, "{end:?}: the edge has yet to land");
			upstream.land(9);
		}
		assert_eq!(next(&mut reader), Some(want), "{end:?}");
	}
}

/// A peer whose stream credit never comes back can't be asked, so the join takes what lands.
#[kio::test]
async fn a_join_gives_up_on_a_probe_without_stream_credit() {
	let mut upstream = Upstream::new(Version::Lite06, {
		let mut config = crate::transport::memory::Config::default();
		config.max_concurrent_bi_streams = Some(1);
		config
	});
	// The feed takes the only stream, for a reader that needs no edge.
	let mut history = upstream.serving.serving.subscribe(Range::ALL);
	upstream.poll();
	let (_, _feed) = upstream.asked().await;
	upstream.land(0);
	assert_eq!(next(&mut history), Some(0), "history waits on no probe");
	let mut reader = upstream.serving.serving.subscribe(live());
	assert_eq!(next(&mut reader), None);
	upstream.poll();
	assert!(upstream.serving.probe.is_some());

	upstream.run(crate::transport::open::STALL * 3).await;
	assert!(upstream.serving.probe.is_none(), "the probe gave up");
	assert_eq!(next(&mut reader), Some(0));
}

/// Only a live join on a feed that reaches back past the edge costs a probe.
#[kio::test]
async fn only_a_live_join_past_a_backlog_probes() {
	let within = |max| Range::from(Start::within(max));
	let max = Duration::from_secs(30);
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for (name, subscription, want) in [
			("latest", Subscription::default(), false),
			("backlog", within(max).into(), false),
			("history", Range::ALL.into(), false),
			// Lite-05 starts a feed that names no group at the latest one.
			("live", live(), version == Version::Lite06),
			(
				"live beside a named start",
				live().with_ranges([live().ranges[0], Range::from(Start::Time(3))]),
				version != Version::Lite07,
			),
		] {
			let mut upstream = Upstream::new(version, Default::default());
			let _reader = upstream.serving.serving.subscribe(subscription);
			upstream.poll();
			assert_eq!(upstream.serving.probe.is_some(), want, "{version}: {name}");
		}
	}
}

/// A reader leaving takes its probe along, and one coming back asks afresh.
#[kio::test]
async fn a_probe_leaves_with_its_reader() {
	let mut upstream = Upstream::new(Version::Lite06, Default::default());
	let reader = upstream.serving.serving.subscribe(live());
	upstream.poll();
	assert!(upstream.serving.probe.is_some());
	drop(reader);
	upstream.poll();
	assert!(upstream.serving.probe.is_none());
	assert!(upstream.serve.subscriber.subscribes.lock().is_empty());

	let _reader = upstream.serving.serving.subscribe(live());
	upstream.poll();
	assert!(upstream.serving.probe.is_some());
}
