use std::time::Duration;

use super::*;

/// An origin whose viewers are followed, scoped to `prefix` as the producer scopes it.
fn setup(prefix: &str) -> (moq_net::origin::Producer, Inputs) {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let viewers = origin.consume().scope(prefix, &moq_net::Prefixes::all()).unwrap();
	let inputs = Inputs::default();
	let followed = inputs.clone();
	tokio::spawn(async move { follow_viewers(&viewers, &followed).await });
	(origin, inputs)
}

/// A viewer's broadcast and its control track, as the element publishes them.
struct Viewer {
	route: moq_net::origin::Route,
	controls: moq_json::snapshot::Producer<serde_json::Value>,
	at: u64,
}

impl Viewer {
	fn new(origin: &moq_net::origin::Producer, path: &str) -> Self {
		let route = origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO);
		let track = route.broadcast().create_track("control", info).unwrap();
		let config = moq_json::snapshot::Config::default().with_deltas(false);
		Self {
			route,
			controls: moq_json::snapshot::Producer::new(track, config),
			at: 0,
		}
	}

	async fn send(&mut self, value: serde_json::Value) {
		self.at += 1;
		let at = moq_net::Timestamp::from_micros(self.at).unwrap();
		self.controls.update(&value, at).unwrap();
		settle().await;
	}

	async fn control(&mut self, sequence: u32, keys: &[&str], pointer: [i32; 2]) {
		self.send(serde_json::json!({ "sequence": sequence, "keys": keys, "pointer": pointer }))
			.await;
	}
}

/// Let everything in flight arrive, on the paused clock.
async fn settle() {
	clock::sleep(Duration::from_millis(100)).await;
}

fn names(inputs: &Inputs) -> Vec<String> {
	inputs.take().into_iter().map(|input| input.viewer).collect()
}

#[test]
fn only_control_keys_are_kept() {
	let keys: Keys = ["KeyW", "Escape", "ArrowLeft", "KeyW", "keyw"].into_iter().collect();
	assert_eq!(keys.axes(), [0.0, 1.0, -1.0, 0.0]);
	assert_eq!(Keys::from_iter(Keys::CODES).axes(), [0.0; 4]);
}

#[test]
fn a_viewer_is_one_bounded_segment() {
	let id = |path: &str| viewer_id(&moq_net::Path::new(path).unwrap()).map(str::to_string);
	assert_eq!(id("abc").as_deref(), Some("abc"));
	assert_eq!(
		id(r"a\/b").as_deref(),
		Some(r"a\/b"),
		"an escaped slash is still one segment"
	);
	assert_eq!(id(""), None);
	assert_eq!(id("gpu1/abc"), None);
	assert_eq!(id(&"a".repeat(MAX_VIEWER_ID)).map(|id| id.len()), Some(MAX_VIEWER_ID));
	assert_eq!(id(&"a".repeat(MAX_VIEWER_ID + 1)), None);
}

/// A viewer of a nested world never steers the default one.
#[tokio::test(start_paused = true)]
async fn nested_worlds_are_isolated() {
	let (origin, inputs) = setup("viewer/world");
	let mut nested = Viewer::new(&origin, "viewer/world/gpu1/abc");
	let mut direct = Viewer::new(&origin, "viewer/world/abc");
	nested.control(1, &["KeyW"], [0; 2]).await;
	direct.control(1, &["KeyS"], [0; 2]).await;
	let input = inputs.take();
	assert_eq!(input.len(), 1);
	assert_eq!(input[0].viewer, "abc");
	assert_eq!(input[0].keys, Keys::from_iter(["KeyS"]));
}

/// A viewer attaching mid-drag turns nothing until it drags further, and coalesced snapshots keep
/// the whole distance.
#[tokio::test(start_paused = true)]
async fn the_first_snapshot_is_the_pointer_baseline() {
	let (origin, inputs) = setup("");
	let mut viewer = Viewer::new(&origin, "a");
	viewer.control(1, &[], [500, -300]).await;
	assert_eq!(inputs.take()[0].drag, [0, 0]);

	viewer.control(2, &[], [510, -300]).await;
	viewer.control(3, &[], [515, -290]).await;
	assert_eq!(inputs.take()[0].drag, [15, 10]);
	assert_eq!(inputs.take()[0].drag, [0, 0], "a drag is taken once");

	// A new broadcast under the same id starts from zero again.
	let mut restarted = Viewer::new(&origin, "a");
	settle().await;
	restarted.control(1, &[], [0, 0]).await;
	assert_eq!(inputs.take()[0].drag, [0, 0]);
}

#[tokio::test(start_paused = true)]
async fn a_disconnect_releases_the_held_keys() {
	let (origin, inputs) = setup("");
	let mut alice = Viewer::new(&origin, "alice");
	let mut bob = Viewer::new(&origin, "bob");
	alice.control(1, &["KeyW"], [0; 2]).await;
	bob.control(1, &["KeyD"], [0; 2]).await;
	assert_eq!(names(&inputs), ["alice", "bob"]);

	alice.route.withdraw();
	settle().await;
	assert_eq!(names(&inputs), ["bob"]);
}

/// A viewer is untrusted: a malformed or oversized snapshot changes nothing, and its next one
/// applies.
#[tokio::test(start_paused = true)]
async fn invalid_snapshots_are_skipped() {
	let (origin, inputs) = setup("");
	let mut viewer = Viewer::new(&origin, "a");
	viewer.send(serde_json::json!({ "sequence": "one" })).await;
	viewer.control(2, &[&"x".repeat(MAX_CONTROL), "KeyW"], [0; 2]).await;
	assert_eq!(inputs.take(), []);
	viewer.control(3, &["KeyW", "Escape"], [0; 2]).await;
	let input = inputs.take();
	assert_eq!((input[0].sequence, input[0].keys), (3, Keys::from_iter(["KeyW"])));
}

/// Viewers past the limit wait, and take the slots others leave.
#[tokio::test(start_paused = true)]
async fn excess_viewers_wait_for_a_slot() {
	let (origin, inputs) = setup("");
	let mut viewers = Vec::new();
	for index in 0..MAX_VIEWERS + 2 {
		let mut viewer = Viewer::new(&origin, &format!("v{index:02}"));
		viewer.control(1, &["KeyW"], [0; 2]).await;
		viewers.push(viewer);
	}
	assert_eq!(names(&inputs).len(), MAX_VIEWERS);
	assert!(!names(&inputs).contains(&"v16".to_string()));

	// One that gave up waiting is not admitted.
	viewers[MAX_VIEWERS].route.withdraw();
	viewers[0].route.withdraw();
	settle().await;
	let admitted = names(&inputs);
	assert_eq!(admitted.len(), MAX_VIEWERS);
	assert!(admitted.contains(&"v17".to_string()), "{admitted:?}");
}
