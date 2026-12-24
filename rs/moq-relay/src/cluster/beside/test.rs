use std::time::Duration;

use super::*;
use crate::cluster::{Config, Options};

/// A successor that takes long to start still links: the relay it replaces waits for it.
#[tokio::test(start_paused = true)]
async fn a_slow_successor_still_links() {
	let new_cluster = || Cluster::spawn(Options::new(Config::default())).unwrap();
	let (old, new) = (new_cluster(), new_cluster());
	let (ours, theirs) = UnixStream::pair().unwrap();
	let _old = tokio::spawn(old.clone().link_beside(ours, Beside::Successor));
	kio::clock::sleep(Duration::from_secs(60)).await;
	// From here a real socket carries the link, which a paused clock would outrun.
	kio::clock::host_time();
	tokio::time::resume();
	let _new = tokio::spawn(new.clone().link_beside(theirs, Beside::Predecessor));

	let _route = (old.origin)
		.route("live", moq_net::origin::RouteOptions::default())
		.unwrap();
	let consumer = new.origin.consume();
	let mut follow = consumer.follow("live", None).unwrap();
	kio::clock::timeout(Duration::from_secs(5), follow.available())
		.await
		.expect("no link")
		.unwrap()
		.unwrap();
}
