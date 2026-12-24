use super::*;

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

/// A link whose descriptor could not be sent costs only the link: the sockets still arrive.
#[tokio::test]
async fn a_link_that_could_not_be_sent_leaves_the_sockets() {
	use std::os::fd::AsFd;
	for sent in [true, false] {
		let (old, new) = tokio::net::UnixStream::pair().unwrap();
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
	let old = Sockets::open(&config).await.unwrap().finish().unwrap().unwrap();
	let window = std::time::Duration::from_secs(10);
	let (handed, mut took) = tokio::sync::watch::channel(false);
	let (drain, mut shutdown) = crate::shutdown::Observer::new(window);
	let (cluster, _driver) = crate::cluster::Cluster::new(Default::default()).unwrap();
	let events = Events {
		cluster,
		handed,
		alone: None,
		drain,
		left: Some(signal(SignalKind::user_defined2()).unwrap()),
		window,
	};
	tokio::select! {
		result = old.run(events) => panic!("handoff stopped: {result:?}"),
		() = async {
			let hung = Sockets::open(&config).await.unwrap();
			let left = kio::clock::Instant::now();
			// SAFETY: raise has no memory-safety preconditions.
			assert_eq!(unsafe { libc::raise(libc::SIGUSR2) }, 0);
			tokio::select! {
				_ = shutdown.started() => {}
				() = kio::clock::sleep(window * 2) => panic!("the hung successor held up the drain"),
			}
			assert!(left.elapsed() >= window, "drained before the window passed");
			assert!(!*took.borrow());

			hung.finish().unwrap().unwrap().took().await;
			took.wait_for(|took| *took).await.unwrap();
		} => {}
	}
}
