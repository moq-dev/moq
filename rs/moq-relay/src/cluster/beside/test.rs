use std::time::Duration;

use bytes::Bytes;
use kixel_net::{
	Path,
	stream::{Claim, Dial, Error, RecvStream, RefuseCode, SendStream},
	transport::poll::{RecvStream as _, SendStream as _},
};

use super::*;
use crate::{
	cluster::{Config, Options},
	shutdown,
};

/// Fail rather than hang.
async fn within<T>(future: impl Future<Output = T>) -> T {
	kio::clock::timeout(Duration::from_secs(20), future)
		.await
		.expect("timed out")
}

/// A relay, which takes tunnels if `kixel` says so.
fn relay(kixel: bool, shutdown: Option<shutdown::Observer>) -> Cluster {
	let mut options = Options::new(Config::default());
	options.kixel.enabled = Some(kixel);
	options.shutdown = shutdown;
	Cluster::spawn(options).unwrap()
}

/// Link `old` to `new`, the relay replacing it, and return the old one's end.
fn link(old: &Cluster, new: &Cluster) -> tokio::task::JoinHandle<()> {
	let (ours, theirs) = UnixStream::pair().unwrap();
	tokio::spawn(new.clone().link_beside(theirs, Beside::Predecessor, None));
	tokio::spawn(old.clone().link_beside(ours, Beside::Successor, None))
}

/// Wait for a broadcast on `from` to reach `to`.
async fn routed(from: &Cluster, to: &Cluster, name: &str) {
	let _route = from.origin.route(name, Default::default()).unwrap();
	let mut follow = to.origin.consume().follow(name, None).unwrap();
	within(follow.available()).await.unwrap().unwrap();
}

/// Both ends of a tunnel: the dialer's, then the acceptor's.
type Tunnel = [(SendStream, RecvStream); 2];

/// Dial from one relay to the other, once the claim there gets here.
async fn tunnel(from: &Cluster, to: &Cluster, path: &str) -> Tunnel {
	let path = Path::new(path).unwrap();
	let accepts = to.kixel().unwrap().tunnels().accept(Claim::new(path.clone())).unwrap();
	let dial = async {
		loop {
			match from
				.kixel()
				.unwrap()
				.tunnels()
				.dial(Dial::new(path.clone()), None)
				.await
			{
				Ok(dialed) => return dialed,
				Err(Error::Refused(RefuseCode::UNROUTABLE)) => kio::clock::sleep(Duration::from_millis(1)).await,
				Err(err) => panic!("dial failed: {err}"),
			}
		}
	};
	let mut dialed = within(dial).await;
	let far = within(accepts.accept()).await.accept();
	let recv = within(dialed.answer.accepted()).await.unwrap();
	[(dialed.send, recv), far]
}

/// Send a word each way.
async fn talk([near, far]: &mut Tunnel) {
	for (send, recv) in [(&mut near.0, &mut far.1), (&mut far.0, &mut near.1)] {
		within(send.write_buf(&mut Bytes::from_static(b"word"))).await.unwrap();
		let heard = within(recv.read_chunk(usize::MAX)).await.unwrap();
		assert_eq!(heard.as_deref(), Some(b"word".as_ref()));
	}
}

/// The link carries broadcasts whichever of the two relays takes tunnels, and tunnels where
/// both do.
#[tokio::test]
async fn relays_agree_on_what_the_link_carries() {
	kio::clock::host_time(); // a real socket
	for (on_old, on_new) in [(false, false), (false, true), (true, false), (true, true)] {
		let (old, new) = (relay(on_old, None), relay(on_new, None));
		link(&old, &new);
		routed(&old, &new, "outward").await;
		routed(&new, &old, "inward").await;
		if on_old && on_new {
			talk(&mut tunnel(&old, &new, "svc/new").await).await;
			talk(&mut tunnel(&new, &old, "svc/old").await).await;
		}
	}
}

/// A drain with no session left keeps the link while a tunnel crosses it, then closes it.
#[tokio::test]
async fn a_drain_waits_for_the_last_tunnel() {
	kio::clock::host_time(); // a real socket
	let (trigger, observer) = shutdown::Observer::new(Duration::from_secs(600));
	let (old, new) = (relay(true, Some(observer.clone())), relay(true, None));
	let linked = link(&old, &new);
	let mut tunnel = tunnel(&new, &old, "svc").await;

	trigger.start();
	// Long enough for a drain that ignores tunnels to have closed the link.
	for _ in 0..100 {
		talk(&mut tunnel).await;
	}
	assert!(!linked.is_finished());

	for (send, _) in &mut tunnel {
		send.finish().unwrap();
	}
	for (_, recv) in &mut tunnel {
		assert!(within(recv.read_chunk(usize::MAX)).await.unwrap().is_none());
	}
	within(linked).await.unwrap();
	assert_eq!(within(observer.drained()).await.forced, 0);
}

/// A successor that takes long to start still links: the relay it replaces waits for it.
#[tokio::test(start_paused = true)]
async fn a_slow_successor_still_links() {
	let (old, new) = (relay(false, None), relay(false, None));
	let (ours, theirs) = UnixStream::pair().unwrap();
	let _old = tokio::spawn(old.clone().link_beside(ours, Beside::Successor, None));
	kio::clock::sleep(Duration::from_secs(60)).await;
	// From here a real socket carries the link, which a paused clock would outrun.
	kio::clock::host_time();
	tokio::time::resume();
	let _new = tokio::spawn(new.clone().link_beside(theirs, Beside::Predecessor, None));

	routed(&old, &new, "live").await;
}
