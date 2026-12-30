use std::{os::fd::AsFd as _, time::Duration};

use futures_util::FutureExt as _;
use tokio::net::UnixStream;

use super::*;
use crate::{
	cluster::{Cluster, beside::Beside},
	shutdown::Observer,
};

/// A handed-on socket's address serves the listener configured for it, and an
/// ephemeral port takes whatever the old relay resolved.
#[test]
fn a_held_socket_serves_the_same_address() {
	let held: SocketAddr = "127.0.0.1:4443".parse().unwrap();
	assert!(serves(held, "127.0.0.1:4443".parse().unwrap()));
	assert!(serves(held, "127.0.0.1:0".parse().unwrap()));
	assert!(!serves(held, "127.0.0.1:443".parse().unwrap()));
	assert!(!serves(held, "[::]:4443".parse().unwrap()));
}

/// A relay from before the link sends none, so its successor waits for none.
#[test]
fn a_hello_from_before_the_link_offers_none() {
	let hello: Hello = serde_json::from_str(r#"{"version":1,"sockets":[]}"#).unwrap();
	assert_eq!(hello.version, VERSION);
	assert!(!hello.link);
}

/// Keep both workers' generators across the real descriptor transfer. Neither may reset
/// the other's IDs, even before the successor announces that it serves.
#[tokio::test]
async fn reset_ownership_follows_the_handoff() {
	use kuic::{CidGenerator as _, RandomConnectionIdGenerator};

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let config = Config {
		socket: Some(dir.path().join("handoff.sock")),
		..Default::default()
	};
	let start = |mut sockets: Sockets| {
		let mut group = sockets
			.group("127.0.0.1:0".parse().unwrap(), 1.try_into().unwrap())
			.unwrap()
			.unwrap();
		let shard = group.member().unwrap().unwrap().shard();
		let mut cids = RandomConnectionIdGenerator::default();
		cids.set_shard(shard.index(), shard.count(), shard.handoff());
		let handoff = sockets.finish().unwrap().unwrap();
		(handoff, cids, group)
	};
	let events = |handed| Events {
		cluster: cluster(false),
		handed,
		drain: Observer::new(crate::DEFAULT_DRAIN_TIMEOUT).0,
		left: None,
		window: crate::DEFAULT_DRAIN_TIMEOUT,
	};

	let (old, old_cids, old_group) = start(Sockets::open(&config, Default::default()).await.unwrap());
	old.steer_here().unwrap();
	let old_id = old_cids.generate_cid();
	let mut stale = old_id;
	stale[0] ^= 1; // One member in each of two generations.
	assert!(old_cids.validate(stale));
	let (handed, mut took) = tokio::sync::watch::channel(false);
	let (new, new_cids, _new_group) = tokio::select! {
		result = old.run(events(handed)) => panic!("handoff stopped: {result:?}"),
		new = async {
			let (mut new, new_cids, group) = start(Sockets::open(&config, Default::default()).await.unwrap());
			let new_id = new_cids.generate_cid();
			assert!(!old_cids.validate(new_id));
			assert!(!new_cids.validate(old_id));
			new.steer_here().unwrap();
			new.took(Observer::disabled()).await;
			took.wait_for(|took| *took).await.unwrap();
			assert!(!old_cids.validate(new_id));
			assert!(!new_cids.validate(old_id));
			(new, new_cids, group)
		} => new,
	};
	drop(old_group);
	// The predecessor's socket closing wakes the handoff driver. That poll
	// must take back ownership of the old generation's IDs.
	let mut serving = std::pin::pin!(new.run(events(tokio::sync::watch::channel(false).0)));
	std::future::poll_fn(|cx| {
		assert!(serving.as_mut().poll(cx).is_pending());
		match new_cids.validate(old_id) {
			true => std::task::Poll::Ready(()),
			false => std::task::Poll::Pending,
		}
	})
	.await;
}

/// A link whose descriptor could not be sent costs only the link: the sockets still arrive.
#[tokio::test]
async fn a_link_that_could_not_be_sent_leaves_the_sockets() {
	for sent in [true, false] {
		let (old, new) = UnixStream::pair().unwrap();
		let (socket, link) = std::os::unix::net::UnixStream::pair().unwrap();
		let hello = Hello {
			version: VERSION,
			link: true,
			sockets: vec![Entry {
				role: Role::Control,
				addr: None,
				path: None,
				group: None,
				fds: 1,
			}],
			..Default::default()
		};
		let body = serde_json::to_vec(&hello).unwrap();
		imp::send(&old, &imp::frame(&body), &[]).await.unwrap();
		imp::send(&old, &[BATCH], &[socket.as_fd()]).await.unwrap();
		let link = [link.as_fd()];
		imp::send(&old, &[LINK], if sent { &link } else { &[] }).await.unwrap();

		let (_, sockets, link) = imp::receive(&new).await.unwrap();
		assert_eq!(sockets.len(), 1);
		assert_eq!(link.is_some(), sent);
	}
}

/// A successor that takes the sockets and then hangs does not stop a relay its stand-in
/// left from draining once the window passes, and can still take over after that.
#[tokio::test(start_paused = true)]
async fn a_successor_that_hangs_does_not_hold_up_the_drain() {
	use tokio::signal::unix::{SignalKind, signal};

	let dir = tempfile::tempdir().unwrap();
	let config = Config {
		socket: Some(dir.path().join("handoff.sock")),
		..Default::default()
	};
	let old = Sockets::open(&config, Default::default())
		.await
		.unwrap()
		.finish()
		.unwrap()
		.unwrap();
	let window = Duration::from_secs(10);
	let (handed, mut took) = tokio::sync::watch::channel(false);
	let (drain, mut shutdown) = Observer::new(window);
	let (cluster, _driver) = Cluster::new(Default::default()).unwrap();
	let events = Events {
		cluster,
		handed,
		drain,
		left: Some(signal(SignalKind::user_defined2()).unwrap()),
		window,
	};
	tokio::select! {
		result = old.run(events) => panic!("handoff stopped: {result:?}"),
		() = async {
			let hung = Sockets::open(&config, Default::default()).await.unwrap();
			let left = kio::clock::Instant::now();
			// SAFETY: raise has no memory-safety preconditions.
			assert_eq!(unsafe { libc::raise(libc::SIGUSR2) }, 0);
			tokio::select! {
				_ = shutdown.started() => {}
				() = kio::clock::sleep(window * 2) => panic!("the hung successor held up the drain"),
			}
			assert!(left.elapsed() >= window, "drained before the window passed");
			assert!(!*took.borrow());

			hung.finish().unwrap().unwrap().took(Observer::disabled()).await;
			took.wait_for(|took| *took).await.unwrap();
		} => {}
	}
}

/// The relay a new one replaces, played by the test: its end of the handoff connection, and
/// its end of the link, which it has yet to answer.
struct Old {
	stream: UnixStream,
	link: UnixStream,
}

impl Old {
	/// Whether the new relay told this one to drain, without waiting for it.
	fn told(&self) -> bool {
		match self.stream.try_read(&mut [0; 1]) {
			Ok(read) => read == 1,
			Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => false,
			Err(err) => panic!("the new relay left: {err}"),
		}
	}
}

/// Start `new` as the relay replacing the returned one, linked to it but not yet answered.
async fn replace(new: &Cluster) -> (Old, Handoff) {
	let dir = tempfile::tempdir().unwrap();
	let config = Config {
		socket: Some(dir.path().join("handoff.sock")),
		..Default::default()
	};
	let listener = tokio::net::UnixListener::bind(config.socket.as_ref().unwrap()).unwrap();
	let offer = async {
		let (stream, _) = listener.accept().await.unwrap();
		let (ours, theirs) = UnixStream::pair().unwrap();
		let hello = Hello {
			version: VERSION,
			link: true,
			..Default::default()
		};
		let body = serde_json::to_vec(&hello).unwrap();
		imp::send(&stream, &imp::frame(&body), &[]).await.unwrap();
		imp::send(&stream, &[LINK], &[theirs.as_fd()]).await.unwrap();
		Old { stream, link: ours }
	};
	let (old, sockets) = tokio::join!(offer, Sockets::open(&config, Default::default()));
	// The real old relay hands its control socket on; this one leaves the new one to bind it.
	drop(listener);
	let mut handoff = sockets.unwrap().finish().unwrap().unwrap();
	handoff.link(new);
	(old, handoff)
}

/// A cluster that takes tunnels if `kixel` says so.
fn cluster(kixel: bool) -> Cluster {
	let mut options = crate::cluster::Options::new(Default::default());
	options.kixel.enabled = Some(kixel);
	Cluster::spawn(options).unwrap()
}

/// The old relay drains only once the new one has its routes, however late the link brings
/// them: its cluster peers move to the new one as it drains, and cut off whoever reads a
/// broadcast they do not find there.
#[tokio::test]
async fn the_old_relay_drains_once_the_new_one_has_its_routes() {
	kio::clock::host_time(); // a real socket
	for kixel in [false, true] {
		let (old_cluster, new_cluster) = (cluster(kixel), cluster(kixel));
		let names: Vec<_> = (0..100).map(|index| format!("live/{index:02}")).collect();
		let _routes: Vec<_> = names
			.iter()
			.map(|name| old_cluster.origin.route(name.as_str(), Default::default()).unwrap())
			.collect();

		let (old, mut handoff) = replace(&new_cluster).await;
		let mut took = handoff.took(Observer::disabled());
		// Every chance to tell the old relay while the link has brought nothing.
		for _ in 0..100 {
			assert!((&mut took).now_or_never().is_none(), "did not wait for the link");
			tokio::task::yield_now().await;
		}
		assert!(!old.told(), "drains the old relay before the link is up");

		let _link = tokio::spawn(old_cluster.clone().link_beside(old.link, Beside::Successor, None));
		took.await;
		let mut routes = new_cluster.origin.consume().routes();
		let mut found: Vec<_> = std::iter::from_fn(|| routes.try_next())
			.map(|route| route.announce.prefix.to_string())
			.collect();
		found.sort();
		assert_eq!(found, names, "drains the old relay without its routes");
		old.stream.readable().await.unwrap();
		assert_eq!(old.stream.try_read(&mut [0; 8]).unwrap(), 1);
	}
}

/// A link that never answers holds up the old relay's drain only for `drain_timeout`, one that
/// ends does not at all, and neither does the new relay's own shutdown.
#[tokio::test(start_paused = true)]
async fn a_link_without_routes_does_not_hold_up_the_drain() {
	let window = Duration::from_secs(5);
	let started = kio::clock::now();
	let new = cluster(false);

	let (old, mut handoff) = replace(&new).await;
	handoff.took(Observer::new(window).1).await;
	assert_eq!(started.elapsed(), window);
	assert!(old.told());

	let (Old { stream, link }, mut handoff) = replace(&new).await;
	drop(link);
	handoff.took(Observer::new(window).1).await;
	assert_eq!(started.elapsed(), window, "waited for a link that ended");
	assert_eq!(stream.try_read(&mut [0; 8]).unwrap(), 1);

	let (old, mut handoff) = replace(&new).await;
	let (trigger, shutdown) = Observer::new(window);
	let took = handoff.took(shutdown);
	trigger.start();
	took.await;
	assert_eq!(started.elapsed(), window, "waited though this relay is stopping");
	assert!(old.told());
}

/// The Unix listener opens to every user, as one bound without handoff does, while the
/// handoff socket keeps the mode the umask gave it.
#[tokio::test]
async fn a_fresh_unix_listener_is_open_to_every_user() {
	use std::os::unix::fs::PermissionsExt as _;

	let dir = tempfile::tempdir().unwrap();
	let control = dir.path().join("handoff.sock");
	let config = Config {
		socket: Some(control.clone()),
		..Default::default()
	};
	let mut sockets = Sockets::open(&config, Default::default()).await.unwrap();
	let path = dir.path().join("relay.sock");
	let _listener = sockets.unix(Role::Unix, &path).unwrap().unwrap();
	let _handoff = sockets.finish().unwrap().unwrap();
	let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
	assert_eq!(mode(path), 0o666);
	assert_ne!(mode(control), 0o666);
}
