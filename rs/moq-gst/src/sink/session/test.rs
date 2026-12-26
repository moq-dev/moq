use super::*;

// The lifecycle poll can see a pending dial and the very next poll can see a closed
// estimate. Hold the dial open and supply closed estimates to force that ordering.
#[tokio::test]
async fn closed_estimates_do_not_hide_a_failed_first_connect() {
	kio::clock::host_time();
	gst::init().unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = url::Url::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
	let client = moq_tokio::connect::Config::default().init(Default::default()).unwrap();
	let connection = client.connect(url);
	let (peer, _) = listener.accept().await.unwrap();
	let status = Arc::new(Status::default());
	let watched = Watched {
		send_bandwidth: moq_net::bandwidth::Producer::new().consume(),
		recv_bandwidth: moq_net::bandwidth::Producer::new().consume(),
		monitor: connection.monitor(),
	};
	let mut task = std::pin::pin!(forward_registered(
		watched,
		moq_tokio::origin::spawn(),
		status.clone(),
		glib::WeakRef::new(),
	));
	assert!(
		futures_util::poll!(&mut task).is_pending(),
		"still waiting for the dial"
	);
	drop(peer);
	task.await;
	assert_eq!(status.status(), ConnectionStatus::Failed);
}

#[test]
fn connection_stats_preserve_unavailable_separately_from_zero() {
	gst::init().unwrap();
	let mut stats = moq_net::session::Stats::default();
	stats.rtt = Some(std::time::Duration::ZERO);
	stats.bytes_sent = Some(0);
	stats.packets_lost = Some(7);
	let structure = connection_stats_structure(stats, None);
	assert_eq!(structure.get::<u64>("rtt-us"), Ok(0));
	assert_eq!(structure.get::<u64>("bytes-sent"), Ok(0));
	assert_eq!(structure.get::<u64>("packets-lost"), Ok(7));
	assert!(!structure.has_field("bytes-received"));
}

#[test]
fn sessions_structure_reads_both_counters_together() {
	gst::init().unwrap();
	let mut presence = moq_net::stats::Presence::default();
	presence.sessions_started = 3;
	presence.sessions_ended = 2;
	let structure = sessions_structure(presence);
	assert_eq!(structure.name(), "moq-sessions");
	assert_eq!(structure.get::<u64>("started"), Ok(3));
	assert_eq!(structure.get::<u64>("ended"), Ok(2));
}

fn started_with_broadcast() -> (Session, moq_net::origin::Route) {
	let session = started_session();
	let (route, _) = session.publish().unwrap();
	(session, route)
}

fn started_session() -> Session {
	gst::init().unwrap();
	let settings = ResolvedSettings {
		url: "https://127.0.0.1:1".parse().unwrap(),
		broadcast: "test".into(),
		connect: crate::connection::Settings::default().resolve().unwrap().0,
		quic: Default::default(),
		cache_expiry: moq_net::cache::DEFAULT_EXPIRY,
	};
	let (session, registration) = Session::start(settings, glib::WeakRef::new()).unwrap();
	registration.mark_registered();
	session
}

fn started() -> (Session, Monitor) {
	let (session, _) = started_with_broadcast();
	let monitor = session.connection_stats.clone();
	(session, monitor)
}

fn announced_identity(route: &moq_net::origin::Route) -> moq_net::Identity {
	assert!(route.is_announced());
	route.identity()
}

// Under one identity, a restart whose old route lingers would resume viewers into the old run's groups.
#[test]
fn each_run_announces_a_new_identity() {
	let (first, first_broadcast) = started_with_broadcast();
	let first_identity = announced_identity(&first_broadcast);
	first.stop();

	let (second, second_broadcast) = started_with_broadcast();
	assert_ne!(announced_identity(&second_broadcast), first_identity);
	second.stop();
}

// A flushing restart after EOS publishes the next generation while the session stays connected. It
// opens before the finished one closes, so the path is never left unannounced, and the finished
// one's teardown must not take the new one with it.
#[test]
fn each_generation_replaces_the_last_under_a_new_identity() {
	let session = started_session();
	let consumer = session.origin.consume();
	let (first, _first_catalog) = session.publish().unwrap();
	let first_identity = announced_identity(&first);

	let (second, _second_catalog) = session.publish().unwrap();
	assert_ne!(announced_identity(&second), first_identity.clone());
	first.broadcast().close();
	drop(first);
	assert!(
		second.is_announced(),
		"closing the finished generation keeps the new one"
	);
	crate::block_on(consumer.request("test", second.identity())).expect("the path serves the new generation");
	assert!(
		crate::block_on(consumer.request("test", first_identity)).is_err(),
		"and no longer the finished one"
	);
	session.stop();
}

fn is_closed(monitor: &Monitor) -> bool {
	matches!(monitor.state().phase, Phase::Closed { .. })
}

// A dial still running once the element reached NULL would outlive the state change an application
// waits on before it exits.
#[test]
fn stop_returns_after_the_reconnect_loop_ends() {
	let (session, connection) = started();
	session.stop();
	assert!(is_closed(&connection));
}

// A notify or bus sync handler can stop the element from a runtime worker. With the loop parked, its
// cancellation lands in that worker's own LIFO slot, which no other worker can steal, so blocking the
// worker outright would never let it run.
#[test]
fn stop_from_a_runtime_worker_does_not_deadlock() {
	let (session, connection) = started();
	let metrics = RUNTIME.metrics();
	// An odd count means that worker is parked.
	while metrics.global_queue_depth() > 0
		|| (0..metrics.num_workers()).any(|worker| metrics.worker_park_unpark_count(worker).is_multiple_of(2))
	{
		std::thread::yield_now();
	}
	RUNTIME.block_on(RUNTIME.spawn(async move { session.stop() })).unwrap();
	assert!(is_closed(&connection));
}

// An application driving its own executor can reach NULL from inside it, and executors refuse to nest.
#[test]
fn stop_inside_another_executor() {
	let (session, connection) = started();
	pollster::block_on(async move { session.stop() });
	assert!(is_closed(&connection));
}

// The losing order of a stop: the status task polls only after the loop it follows has ended.
#[test]
fn a_local_stop_is_not_a_session_failure() {
	let (session, monitor) = started();
	let status = session.status().clone();
	let watched = Watched::new(&session.connection);
	session
		.connection
		.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	crate::block_on(crate::connection::closed(&monitor));
	crate::block_on(forward_registered(
		watched,
		moq_tokio::origin::spawn(),
		status.clone(),
		glib::WeakRef::new(),
	));
	assert!(!session.failed(), "the stopped session is not failed");
	assert_ne!(status.status(), ConnectionStatus::Failed);
	session.stop();
}

#[tokio::test]
async fn a_terminal_result_waits_until_the_session_is_registered() {
	let gate = Arc::new(tokio::sync::Notify::new());
	let registration = SessionRegistration { gate: gate.clone() };
	let completion = CompletionState::new();
	let task_completion = completion.clone();
	let (entered, reached) = tokio::sync::oneshot::channel();

	let task = tokio::spawn(async move {
		entered.send(()).unwrap();
		wait_for_registration(gate).await;
		task_completion.fail();
	});
	reached.await.unwrap();
	assert_eq!(completion.get(), Completion::Open, "the terminal result stayed parked");

	registration.mark_registered();
	task.await.unwrap();
	assert_eq!(completion.get(), Completion::Failed, "registration released it");
}
