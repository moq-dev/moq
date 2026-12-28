use super::*;
use moq_net::frame::Frame;

/// The traffic, listener, and io_uring series of one scrape.
fn render_metrics(
	stats: &moq_net::stats::Snapshot,
	listeners: &[moq_tokio::accept::Health],
	uring: &[UringWorker],
) -> String {
	Scrape::new(stats.clone(), listeners, uring).render()
}

/// A relay reporting nothing, for a test to add its source to.
fn state() -> InternalState {
	InternalState {
		stats: moq_net::stats::Registry::disabled(),
		nodes: None,
		refusals: None,
		pool: None,
		sessions: crate::session::Registry::new(),
		listeners: Vec::new(),
		certificates: Vec::new(),
		tokio: Vec::new(),
		uring: Vec::new(),
		demux: None,
		shutdown: None,
	}
}

async fn scrape(state: InternalState) -> String {
	let response = serve_metrics(State(state)).await;
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	String::from_utf8(body.to_vec()).unwrap()
}

/// Assert `body` holds each of `lines` whole.
fn assert_lines(body: &str, lines: &[&str]) {
	for line in lines {
		assert!(body.lines().any(|l| l == *line), "missing {line} in:\n{body}");
	}
}

#[test]
fn authority_matches_only_the_local_address_and_port() {
	for (local, authority, expected) in [
		("127.0.0.1:80", "127.0.0.1", true),
		("127.0.0.1:80", "LOCALHOST", true),
		("127.0.0.1:80", "localhost:", false),
		("127.0.0.1:80", "localhost:invalid", false),
		("127.0.0.1:80", "127.0.0.1:65536", false),
		("127.0.0.1:80", "user@127.0.0.1", false),
		("127.0.0.1:9101", "127.0.0.2:9101", false),
		("192.0.2.1:9101", "localhost:9101", false),
		("[::1]:80", "[::1]", true),
		("[::1]:9101", "[0:0:0:0:0:0:0:1]:9101", true),
		("[::ffff:127.0.0.1]:9101", "127.0.0.1:9101", true),
		("[::ffff:127.0.0.1]:9101", "localhost:9101", true),
		("[::ffff:192.0.2.1]:9101", "localhost:9101", false),
	] {
		assert_eq!(
			owns_authority(&authority.parse().unwrap(), local.parse().unwrap()),
			expected,
			"{local}, {authority}"
		);
	}
}

#[tokio::test]
async fn internal_http2_checks_authority_without_a_host_header() {
	let internal = Internal::new(
		Config {
			listen: Some("127.0.0.1:0".parse().unwrap()),
		},
		moq_net::stats::Registry::disabled(),
	)
	.bind()
	.unwrap();
	let addr = internal.addr().unwrap();
	let app = internal.routes();
	let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
	let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
	let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
	let connection = tokio::spawn(crate::task::boxed(connection));
	for (authority, host, origin, expected) in [
		(addr.to_string(), None, None, StatusCode::OK),
		("evil.example".into(), None, None, StatusCode::FORBIDDEN),
		(addr.to_string(), Some("evil.example"), None, StatusCode::FORBIDDEN),
		(addr.to_string(), None, Some("null"), StatusCode::FORBIDDEN),
	] {
		let mut request = http::Request::builder().uri(format!("http://{authority}/sessions"));
		if let Some(host) = host {
			request = request.header(http::header::HOST, host);
		}
		if let Some(origin) = origin {
			request = request.header(http::header::ORIGIN, origin);
		}
		let (response, _) = client.send_request(request.body(()).unwrap(), true).unwrap();
		assert_eq!(
			response.await.unwrap().status(),
			expected,
			"{authority}, host={host:?}, origin={origin:?}"
		);
	}
	connection.abort();
	assert!(connection.await.unwrap_err().is_cancelled());
	server.abort();
	assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn internal_requests_require_the_listener_authority_and_no_origin() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	for listen in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
		let internal = Internal::new(
			Config {
				listen: Some(listen.parse().unwrap()),
			},
			moq_net::stats::Registry::disabled(),
		)
		.bind()
		.unwrap();
		let bound = internal.addr().unwrap();
		let ip = if bound.is_ipv4() { "127.0.0.1" } else { "::1" };
		let addr = net::SocketAddr::new(ip.parse().unwrap(), bound.port());
		let app = internal
			.routes()
			.merge(Router::new().route("/embedder", get(async || "embedded")));
		let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
		for (method, path, headers, expected) in [
			("GET", "/sessions", format!("Host: {addr}\r\n"), 200),
			("POST", "/sessions/revalidate", format!("Host: {addr}\r\n"), 200),
			("GET", "/health", format!("Host: {addr}\r\n"), 200),
			// An embedder's routes answer on the same listener as the built-in ones.
			("GET", "/embedder", format!("Host: localhost:{}\r\n", addr.port()), 200),
			(
				"POST",
				"/sessions/revalidate",
				format!("Host: {addr}\r\nOrigin: https://evil.example\r\n"),
				403,
			),
			(
				"POST",
				"/sessions/revalidate",
				format!("Host: {addr}\r\nOrigin: null\r\n"),
				403,
			),
			(
				"GET",
				"/sessions",
				format!("Host: evil.example:{}\r\n", addr.port()),
				403,
			),
			(
				"GET",
				"/embedder",
				format!("Host: evil.example:{}\r\n", addr.port()),
				403,
			),
			("GET", "/health", format!("Host: {addr}\r\nOrigin: \r\n"), 403),
			("GET", "/sessions", "Host: 192.0.2.1:9101\r\n".into(), 403),
			("GET", "/sessions", format!("Host: {ip}\r\n"), 403),
			("GET", "/sessions", String::new(), 403),
			("GET", "/sessions", format!("Host: {addr}\r\nHost: {addr}\r\n"), 403),
			("GET", "http://evil.example/sessions", format!("Host: {addr}\r\n"), 403),
		] {
			let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
			socket
				.write_all(
					format!("{method} {path} HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n")
						.as_bytes(),
				)
				.await
				.unwrap();
			let mut response = String::new();
			socket.read_to_string(&mut response).await.unwrap();
			assert!(
				response.starts_with(&format!("HTTP/1.1 {expected} ")),
				"listen={listen}, {method} {path}, {headers:?}: {response}"
			);
		}
		server.abort();
		assert!(server.await.unwrap_err().is_cancelled());
	}
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// The next route and whether it is active.
async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
	match announced.next().await? {
		moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: route,
			..
		} => Some((route, true)),
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
			announce: route,
			..
		} => Some((route, false)),
		other => panic!("unexpected route event {other:?}"),
	}
}

/// An `Config` whose listener is enabled, so `Internal` registers its own.
fn listening() -> Config {
	Config {
		listen: Some("127.0.0.1:0".parse().unwrap()),
	}
}

/// A source that isn't running publishes no series, since a permanent zero would read as healthy:
/// a stream-only relay has no web listener, a relay on the shared runtime no io_uring worker, and
/// one without the demux drops nothing there. A running one appears though nothing has failed.
#[tokio::test]
async fn only_running_sources_are_reported() {
	use moq_tokio::quic::demux::{Counters, Discard};

	let disabled = Internal::new(Config::default(), moq_net::stats::Registry::disabled());
	let stream_only = Internal::new(listening(), moq_net::stats::Registry::disabled())
		.with_listeners(None)
		.with_listeners([moq_tokio::accept::Health::new("tcp")]);
	// Held weakly, so the router never keeps the headroom governor alive past its pool.
	let pool = moq_net::cache::Pool::new(Default::default()).downgrade();
	let bare = scrape(InternalState {
		listeners: disabled.listeners.clone(),
		uring: disabled.uring.clone(),
		pool: Some(pool),
		..state()
	});
	let bare = bare.await;
	for absent in [
		"listener=",
		"moq_relay_uring_",
		"moq_relay_demux_dropped_total",
		"moq_relay_cache_",
	] {
		assert!(!bare.contains(absent), "{absent}:\n{bare}");
	}

	let demux = Counters::default();
	demux.discard(Discard::Stun);
	let running = scrape(InternalState {
		listeners: stream_only.listeners.clone(),
		demux: Some(demux),
		..state()
	});
	let running = running.await;
	assert_lines(
		&running,
		&[
			"moq_relay_accept_failures_total{listener=\"internal\",class=\"exhausted\"} 0",
			"moq_relay_accept_failures_total{listener=\"tcp\",class=\"exhausted\"} 0",
			"moq_relay_demux_dropped_total{reason=\"stun\"} 1",
		],
	);
	assert!(!running.contains("listener=\"web\""), "{running}");
}

/// An exhaustion stall is what an operator pages on, so it reads as a growing count and a
/// non-zero gauge, not just a log line the node may not have had the descriptors to ship.
#[cfg(unix)]
#[test]
fn accept_metrics_report_a_stall() {
	let web = moq_tokio::accept::Health::new("web");
	let emfile = std::io::Error::from_raw_os_error(24);
	// Asserted rather than assumed: 24 is EMFILE on Linux and macOS, and the
	// classification is what makes the rest of this meaningful.
	assert_eq!(
		moq_tokio::accept::Failure::classify(&emfile),
		moq_tokio::accept::Failure::Exhausted
	);
	let _ = web.failed(&emfile);
	let body = render_metrics(&moq_net::stats::Registry::disabled().snapshot(), &[web], &[]);
	assert_lines(
		&body,
		&["moq_relay_accept_failures_total{listener=\"web\",class=\"exhausted\"} 1"],
	);
	let prefix = "moq_relay_accept_stalled_seconds{listener=\"web\"} ";
	let stalled = body.lines().find_map(|line| line.strip_prefix(prefix));
	let stalled: f64 = stalled.expect("stall gauge for the web listener").parse().unwrap();
	assert!(stalled > 0.0, "a stalled listener must not report zero seconds");
}

/// A worker's cumulative buckets come out cumulative again, not summed twice.
#[cfg(uring)]
#[test]
fn uring_histograms_keep_cumulative_buckets() {
	let body = render(|encoder| {
		let histogram = Distribution {
			bounds: moq_uring::metrics::Histogram::bounds(),
			buckets: vec![1, 3, 3, 6, 6, 6, 6, 6, 6, 6, 7],
			sum: 40,
		};
		let rows = [([("worker", 0)], histogram)];
		family(encoder, "h", "A histogram.", MetricType::Histogram, rows)
	});
	assert_lines(
		&body,
		&[
			"h_bucket{le=\"0.0\",worker=\"0\"} 1",
			"h_bucket{le=\"1.0\",worker=\"0\"} 3",
			"h_bucket{le=\"2.0\",worker=\"0\"} 3",
			"h_bucket{le=\"4.0\",worker=\"0\"} 6",
			"h_bucket{le=\"256.0\",worker=\"0\"} 6",
			"h_bucket{le=\"+Inf\",worker=\"0\"} 7",
			"h_count{worker=\"0\"} 7",
			"h_sum{worker=\"0\"} 40.0",
		],
	);
}

/// An unconfigured listener leaves `serve` pending rather than resolving, so
/// dropping it into a `select!` disables the listener instead of completing
/// an arm immediately and tearing the rest of the process down with it.
#[tokio::test(start_paused = true)]
async fn serve_stays_pending_without_a_listen_address() {
	let internal = Internal::new(Config::default(), moq_net::stats::Registry::disabled());
	let app = internal.routes();

	let elapsed = kio::clock::timeout(std::time::Duration::from_secs(60), internal.serve(app)).await;
	assert!(elapsed.is_err(), "serve resolved with no listen address configured");
}

#[tokio::test]
async fn nodes_endpoint_reads_the_attached_cluster() {
	let Json(detached) = serve_nodes(State(state())).await;
	assert!(detached.peers.is_empty());

	let nodes = crate::nodes::Nodes::default();
	let _connection = nodes.dial(&crate::cluster::PeerKey::canonicalize("https://relay-b.example/"));
	let attached = InternalState {
		nodes: Some(nodes.observer()),
		..state()
	};
	let Json(snapshot) = serve_nodes(State(attached)).await;
	assert_eq!(snapshot, nodes.observer().snapshot());
	assert_eq!(snapshot.peers[0].url, "https://relay-b.example/");
}

/// The cluster's own pool is what `/metrics` reports, its capacity included.
#[tokio::test]
async fn cache_metrics_read_the_cluster_pool() {
	let config = crate::cache::Config {
		capacity: Some("1MiB".parse().unwrap()),
		headroom: Some(crate::Size::NONE),
		..Default::default()
	};
	let cache = config.init().unwrap();
	let cluster =
		crate::cluster::Cluster::spawn(crate::cluster::Options::new(Default::default()).with_cache(cache)).unwrap();
	let internal = Internal::new(Config::default(), moq_net::stats::Registry::disabled()).with_cluster(&cluster);
	let request = http::Request::get("/metrics").body(axum::body::Body::empty()).unwrap();
	let response = tower_service::Service::call(&mut internal.routes(), request)
		.await
		.unwrap();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	let lines = ["moq_relay_cache_capacity_bytes 1048576", "moq_relay_cache_used_bytes 0"];
	assert_lines(std::str::from_utf8(&body).unwrap(), &lines);
}

/// A label value carrying a quote, backslash, or newline stays inside its label, so
/// it can neither break the exposition nor forge another series.
#[test]
fn label_values_are_escaped() {
	let stats = moq_net::stats::Registry::new(Default::default());
	let tier = "a\\\\b\"} 9\nmoq_relay_requests_total{tier=\"x";
	drop(
		stats
			.tier(moq_net::stats::Tier::new(moq_net::Path::from_static(tier)))
			.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))),
	);
	let body = render_metrics(&stats.snapshot(), &[], &[]);
	assert!(
		body.contains(r#"moq_relay_requests_total{tier="a\\\\b\"} 9\nmoq_relay_requests_total{tier=\"x"} 1"#),
		"{body}"
	);
	assert!(
		body.lines()
			.all(|line| !line.starts_with("moq_relay_requests_total{tier=\"x")),
		"{body}"
	);
}

/// A tier keeps its final byte totals once its sessions are pruned, and reports zero live ones
/// rather than vanishing. Transport bytes alone leave a session idle, and a request opens none.
#[test]
fn wire_metrics_include_internal_sessions_and_keep_final_totals() {
	let registry = moq_net::stats::Registry::new(Default::default());
	for name in ["internal", "edge"] {
		let tier = registry.tier(moq_net::stats::Tier::new(moq_net::Path::from_static(name)));
		let info = || moq_net::stats::SessionInfo::new(moq_net::Path::empty());
		drop(tier.request(info()));
		let check = |opened: u64, idle: u64| {
			let body = render_metrics(&registry.snapshot(), &[], &[]);
			let bytes = |direction, bytes| format!("moq_relay_wire_{direction}_bytes_total{{tier=\"{name}\"}} {bytes}");
			let lines = [
				bytes("tx", opened * 123),
				bytes("rx", opened * 456),
				format!("moq_relay_requests_total{{tier=\"{name}\"}} 1"),
				format!("moq_relay_sessions_opened_total{{tier=\"{name}\"}} {opened}"),
				format!("moq_relay_sessions_closed_total{{tier=\"{name}\"}} {}", opened - idle),
				format!("moq_relay_sessions_connected{{tier=\"{name}\",state=\"idle\"}} {idle}"),
			];
			assert_lines(&body, &lines.each_ref().map(String::as_str));
		};
		check(0, 0);

		let session = tier.session(info());
		let source = moq_net::transport::Wire::new();
		let guard = session.wire(source.clone());
		source.set_sent_bytes(123);
		source.set_received_bytes(456);
		check(1, 1);
		check(1, 1);
		drop(guard);
		drop(session);
		registry.report(&mut Default::default(), moq_net::clock::Instant::now());
		check(1, 0);
	}
}

#[tokio::test(start_paused = true)]
async fn announce_metrics_keep_retired_totals() {
	let stats = moq_net::stats::Registry::new(Default::default());
	let check = |ended| {
		let line =
			|event, count| format!("moq_relay_announces_{event}_total{{tier=\"edge\",role=\"subscriber\"}} {count}");
		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert_lines(&body, &[&line("started", 1), &line("ended", ended)]);
	};
	let producer = moq_tokio::origin::spawn().with_stats(
		stats
			.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")))
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))),
	);
	let broadcast = producer
		.route("demo/retired", moq_net::origin::RouteOptions::default())
		.unwrap();

	check(0);

	broadcast.withdraw();
	drop(broadcast);
	drop(producer);
	let mut report = moq_net::stats::Report::default();
	stats.report(&mut report, moq_net::clock::Instant::now());

	check(1);
}

#[test]
fn retired_tiers_keep_the_same_metrics_series_after_the_limit() {
	use moq_net::{Path, stats};
	let mut config = stats::Config::new();
	config.max_tiers = 1;
	let registry = stats::Registry::new(config);
	let mut report = stats::Report::default();
	let mut expected = None;
	for i in 0..32 {
		let tier = stats::Tier::new(Path::new(&format!("tier-{i}")).unwrap());
		moq_net::fuzz::bump_publisher_bytes(&registry, Path::from_static("live"), &tier, 1);
		registry.report(&mut report, kio::clock::now());
		assert!(report.traffic[0].closed);
		if i == 0 {
			continue;
		}
		let body = render_metrics(&registry.snapshot(), &[], &[]);
		let series: Vec<_> = series(&body)
			.into_iter()
			.filter(|row| row.contains("tier="))
			.map(|row| row.rsplit_once(' ').unwrap().0.to_owned())
			.collect();
		assert_eq!(&series, expected.get_or_insert_with(|| series.clone()));
		assert_lines(
			&body,
			&[
				r#"moq_relay_bytes_total{tier="tier-0",role="publisher"} 1"#,
				&format!(r#"moq_relay_bytes_total{{tier="",role="publisher"}} {i}"#),
			],
		);
	}
}

#[test]
fn timeliness_is_byte_weighted_and_specific_to_each_direction() {
	use moq_net::stats::{Role, Tier, Traffic};
	let publisher: Traffic =
		serde_json::from_str(r#"{"lag":{"50ms":3,"250ms":10,"inf":2},"dropped":{"bytes":42,"frames":4,"groups":1}}"#)
			.unwrap();
	let subscriber: Traffic =
		serde_json::from_str(r#"{"drift":{"100ms":20,"500ms":8},"timestamp_regressions":9}"#).unwrap();
	let tier = Tier::new(moq_net::Path::from_static("region/sjc"));
	let traffic = [
		(tier.clone(), Role::Publisher, publisher),
		(tier, Role::Subscriber, subscriber),
	];
	let body = render(move |encoder| Scrape::encode_traffic(encoder, &traffic));
	assert!(body.ends_with("# EOF\n"));
	let rows = series(&body);
	for expected in [
		r#"histogram moq_relay_egress_lag_bytes_bucket{le="0.05",tier="region/sjc"} 3"#,
		r#"histogram moq_relay_egress_lag_bytes_bucket{le="0.1",tier="region/sjc"} 3"#,
		r#"histogram moq_relay_egress_lag_bytes_bucket{le="0.25",tier="region/sjc"} 13"#,
		r#"histogram moq_relay_egress_lag_bytes_bucket{le="5",tier="region/sjc"} 13"#,
		r#"histogram moq_relay_egress_lag_bytes_bucket{le="inf",tier="region/sjc"} 15"#,
		r#"histogram moq_relay_egress_lag_bytes_count{tier="region/sjc"} 15"#,
		r#"histogram moq_relay_egress_lag_bytes_sum{tier="region/sjc"} 11"#,
		r#"histogram moq_relay_ingress_drift_bytes_bucket{le="0.1",tier="region/sjc"} 20"#,
		r#"histogram moq_relay_ingress_drift_bytes_bucket{le="inf",tier="region/sjc"} 28"#,
		r#"histogram moq_relay_ingress_drift_bytes_count{tier="region/sjc"} 28"#,
		r#"histogram moq_relay_ingress_drift_bytes_sum{tier="region/sjc"} 3"#,
		r#"counter moq_relay_dropped_bytes_total{role="publisher",tier="region/sjc"} 42"#,
		r#"counter moq_relay_dropped_frames_total{role="publisher",tier="region/sjc"} 4"#,
		r#"counter moq_relay_dropped_groups_total{role="publisher",tier="region/sjc"} 1"#,
		r#"counter moq_relay_ingress_timestamp_regressions_total{tier="region/sjc"} 9"#,
	] {
		assert!(rows.iter().any(|row| row == expected), "missing {expected} in:\n{body}");
	}
}

/// Media counts under each session's tier, summed across broadcasts, or under none when stats only
/// aggregate, which needs no publisher.
#[tokio::test(start_paused = true)]
async fn metrics_render_exposition() {
	let body = media_exposition(moq_net::stats::Registry::new(Default::default())).await;
	assert_lines(
		&body,
		&[
			"moq_relay_bytes_total{tier=\"region/sjc\",role=\"subscriber\"} 56",
			"moq_relay_sessions_opened_total{tier=\"\"} 1",
		],
	);

	let config = crate::stats::Config {
		mode: Some(crate::stats::Mode::Aggregate),
		..Default::default()
	};
	assert!(config.check(&Default::default()).unwrap().is_none());
	let (producer, publisher) = config.build(Default::default(), moq_tokio::origin::spawn()).unwrap();
	assert!(publisher.is_none());
	let body = media_exposition(producer.registry().clone()).await;
	assert!(!body.contains("region/sjc"));
	assert_lines(
		&body,
		&[
			"moq_relay_bytes_total{tier=\"\",role=\"subscriber\"} 56",
			"moq_relay_sessions_opened_total{tier=\"\"} 2",
		],
	);
}

async fn media_exposition(stats: moq_net::stats::Registry) -> String {
	use moq_net::Timestamp;
	use moq_net::stats::Tier;

	// Default-tier egress: an untagged local publisher writes, a tagged egress
	// consumer reads it out, so publisher `bytes` advance on the default tier.
	let default_ctx = stats
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
	let pub_origin = moq_tokio::origin::spawn();
	let egress = pub_origin.consume().with_stats(default_ctx.clone());
	let mut announced = egress.routes();
	let pub_source = pub_origin
		.route("demo/x", moq_net::origin::RouteOptions::default())
		.unwrap();
	let pub_track = pub_source.broadcast().create_track("video", timed()).unwrap();

	// Named-tier ingress: a tagged ingress producer writes, so subscriber
	// `bytes` advance on the regional tier.
	let regional_ctx = stats
		.tier(Tier::new(moq_net::Path::from_static("region/sjc")))
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("peer")));
	let sub_origin = moq_tokio::origin::spawn().with_stats(regional_ctx.clone());
	let sub_source = sub_origin
		.route("demo/x", moq_net::origin::RouteOptions::default())
		.unwrap();
	let sub_track = sub_source.broadcast().create_track("audio", timed()).unwrap();

	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;

	// Leave 46 bytes across two frames behind the live edge, then read 1234
	// egress bytes out of the default-tier broadcast.
	let (update, active) = next_update(&mut announced).await.unwrap();
	assert!(active);
	let bc = egress.request(update.prefix.clone(), None).await.unwrap();
	// A join at the first group, which its budget then skips as stale once the second
	// supersedes it that far ahead.
	let join = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
		moq_net::track::Start::Live {
			min: None,
			max: Some(std::time::Duration::from_secs(1)),
		},
	)]);
	let mut egress_sub = bc.track("video").unwrap().subscribe(join).await.unwrap();
	{
		let mut group = pub_track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(pub_track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				vec![0u8; 12],
			))
			.unwrap();
		group
			.write_frame(Frame::new(
				moq_net::Timestamp::from_millis(group.start).unwrap(),
				vec![0u8; 34],
			))
			.unwrap();
		group.finish().unwrap();
	}
	{
		let group = pub_track
			.append_group(Frame::new(Timestamp::from_millis(10_000).unwrap(), vec![0u8; 1234]))
			.unwrap();
		group.finish().unwrap();
	}
	let mut group = egress_sub.recv_group().await.unwrap().unwrap();
	while group.read_frame().await.unwrap().is_some() {}

	// Write 56 ingress bytes into the regional-tier broadcast.
	{
		let group = sub_track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(sub_track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				vec![0u8; 56],
			))
			.unwrap();
		group.finish().unwrap();
	}

	let body = render_metrics(&stats.snapshot(), &[], &[]);

	assert_lines(
		&body,
		&[
			"# TYPE moq_relay_bytes counter",
			"moq_relay_bytes_total{tier=\"\",role=\"publisher\"} 1234",
			"moq_relay_stale_bytes_total{tier=\"\",role=\"publisher\"} 46",
			"moq_relay_stale_frames_total{tier=\"\",role=\"publisher\"} 2",
			"moq_relay_stale_groups_total{tier=\"\",role=\"publisher\"} 1",
		],
	);
	body
}

/// Two plain egress sessions reading one compressed group share a single inflate.
#[tokio::test(start_paused = true)]
async fn metrics_count_one_inflate_per_group() {
	use moq_net::stats::{Registry, Tier};

	let stats = Registry::new(Default::default());
	let origin = moq_tokio::origin::spawn();
	let source = origin
		.route("demo/x", moq_net::origin::RouteOptions::default())
		.unwrap();
	let track = source
		.broadcast()
		.create_track(
			"catalog.json",
			timed().with_compression(moq_net::track::Compression::Deflate),
		)
		.unwrap();
	let payload = format!("{{\"pad\":\"{}\"}}", "abc".repeat(300));

	let mut readers = Vec::new();
	for session in ["a", "b"] {
		let ctx = stats
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::new(session).unwrap()));
		let egress = origin.consume().with_stats(ctx);
		let bc = egress.request("demo/x", None).await.unwrap();
		readers.push(bc.track("catalog.json").unwrap().subscribe(None).await.unwrap());
	}
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			payload.clone(),
		))
		.unwrap();
	group.finish().unwrap();
	for reader in &mut readers {
		let mut group = reader.recv_group().await.unwrap().unwrap();
		assert_eq!(group.read_frame().await.unwrap().unwrap().payload, payload.as_bytes());
	}

	let body = render_metrics(&stats.snapshot(), &[], &[]);
	assert!(
		body.contains(&format!(
			"moq_relay_inflated_bytes_total{{tier=\"\",role=\"publisher\"}} {}",
			payload.len()
		)),
		"one inflated copy:\n{body}"
	);
}

/// A fixed certificate handle listing one certificate per name, all expiring on 2033-05-18.
fn fixed_certificates(names: &[&str]) -> moq_tokio::tls::Certificates {
	let pem: String = names
		.iter()
		.map(|name| {
			let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
			let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
			params.serial_number = Some(1u64.into());
			params.not_after = rcgen::date_time_ymd(2033, 5, 18);
			params.self_signed(&key).unwrap().pem()
		})
		.collect();
	moq_tokio::tls::Certificates::from_pem(pem.as_bytes()).unwrap()
}

/// Every family header and sample in an exposition, as `# TYPE family kind` and
/// `kind name{labels} value`, sorted, so the comparison holds across text formats:
/// only a renamed, relabeled, retyped, or revalued series changes it. Labels
/// compare as a set, and bucket bounds and values as numbers.
fn series(body: &str) -> Vec<String> {
	let mut types = std::collections::HashMap::new();
	let mut rows = Vec::new();
	for line in body.lines() {
		if let Some(header) = line.strip_prefix("# TYPE ") {
			let (family, kind) = header.split_once(' ').unwrap();
			types.insert(family.to_string(), kind.to_string());
			// A counter family may be named with or without its `_total` sample suffix.
			let family = match kind {
				"counter" => format!("{}_total", family.strip_suffix("_total").unwrap_or(family)),
				_ => family.to_string(),
			};
			rows.push(format!("# TYPE {family} {kind}"));
			continue;
		}
		if line.starts_with('#') || line.is_empty() {
			continue;
		}
		let (sample, value) = line.rsplit_once(' ').unwrap();
		let (name, labels) = sample.split_once('{').unwrap_or((sample, ""));
		let kind = std::iter::once(name)
			.chain(
				["_total", "_info", "_bucket", "_sum", "_count"]
					.map(|suffix| name.strip_suffix(suffix).unwrap_or(name)),
			)
			.find_map(|family| types.get(family))
			.unwrap_or_else(|| panic!("no TYPE for {name}"));

		let mut normalized = Vec::new();
		let mut rest = labels.strip_suffix('}').unwrap_or(labels);
		while let Some((key, tail)) = rest.split_once("=\"") {
			let mut end = 0;
			let mut escaped = false;
			for (i, c) in tail.char_indices() {
				match c {
					_ if escaped => escaped = false,
					'\\' => escaped = true,
					'"' => {
						end = i;
						break;
					}
					_ => {}
				}
			}
			let value = &tail[..end];
			let value = match (key, value.parse::<f64>()) {
				("le", Ok(bound)) => bound.to_string(),
				_ => value.to_string(),
			};
			normalized.push(format!("{key}=\"{value}\""));
			rest = tail[end + 1..].trim_start_matches(',');
		}

		// A label set is unordered: Prometheus sorts it on ingest.
		normalized.sort();
		let value: f64 = value.parse().unwrap();
		rows.push(format!("{kind} {name}{{{}}} {value}", normalized.join(",")));
	}
	rows.sort();
	rows
}

/// The whole `/metrics` series set for one fixture of every source, pinned so a
/// renamed, relabeled, or retyped series fails here rather than on a dashboard.
#[tokio::test(start_paused = true)]
async fn metrics_series_are_pinned() {
	let stats = moq_net::stats::Registry::new(Default::default());
	let edge = stats.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")));
	let origin = moq_tokio::origin::spawn()
		.with_stats(edge.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))));
	let _broadcast = origin.route("demo", moq_net::origin::RouteOptions::default()).unwrap();
	drop(edge.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))));
	let refusals = crate::refusals::Refusals::default();
	refusals.record(
		crate::refusals::RefusalKind::Unavailable,
		&moq_auth::Request::new("test", moq_auth::Transport::Quic, "/"),
	);
	let (_trigger, external) = crate::shutdown::Observer::new(std::time::Duration::from_secs(1));
	let (_finish, peers) = crate::shutdown::Observer::new(std::time::Duration::from_secs(1));
	let shutdown = peers.with_external(&external);
	let pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(1024));

	let body = scrape(InternalState {
		stats,
		refusals: Some(refusals),
		pool: Some(pool.downgrade()),
		listeners: vec![moq_tokio::accept::Health::new("tcp")],
		certificates: vec![("quic", fixed_certificates(&["a.invalid", "b.invalid"]))],
		#[cfg(uring)]
		uring: vec![moq_uring::metrics::Metrics::default()],
		demux: Some(moq_tokio::quic::demux::Counters::default()),
		shutdown: Some(shutdown),
		..state()
	});
	let body = body.await;

	// Panics are counted process-wide, so only the series is pinned, not its value.
	let mut actual = series(&body);
	let panics = actual
		.iter()
		.position(|row| row.starts_with("counter moq_relay_panics_total{} "))
		.unwrap_or_else(|| panic!("no panic counter in:\n{body}"));
	actual.remove(panics);

	let mut expected: Vec<String> = EXPECTED_SERIES.trim().lines().map(str::to_string).collect();
	#[cfg(uring)]
	expected.extend(EXPECTED_URING_SERIES.trim().lines().map(str::to_string));
	expected.extend(EXPECTED_DEMUX_SERIES.trim().lines().map(str::to_string));
	expected.push("# TYPE moq_relay_build info".to_string());
	expected.push(format!(
		"info moq_relay_build_info{{version=\"{}\"}} 1",
		env!("CARGO_PKG_VERSION")
	));
	expected.sort();
	assert_eq!(actual, expected, "{body}");
}

const EXPECTED_SERIES: &str = r#"
# TYPE moq_relay_accept_failures_total counter
# TYPE moq_relay_accept_stalled_seconds gauge
# TYPE moq_relay_announces_ended_total counter
# TYPE moq_relay_announces_started_total counter
# TYPE moq_relay_bytes_total counter
# TYPE moq_relay_cache_capacity_bytes gauge
# TYPE moq_relay_cache_pinned_bytes gauge
# TYPE moq_relay_cache_used_bytes gauge
# TYPE moq_relay_control_rx_bytes_total counter
# TYPE moq_relay_control_rx_messages_total counter
# TYPE moq_relay_control_tx_bytes_total counter
# TYPE moq_relay_control_tx_messages_total counter
# TYPE moq_relay_credit_held_evicted_microseconds_total counter
# TYPE moq_relay_credit_held_readers_microseconds_total counter
# TYPE moq_relay_credit_stalled_microseconds_total counter
# TYPE moq_relay_credit_stalls_total counter
# TYPE moq_relay_cwnd_blocked_microseconds_total counter
# TYPE moq_relay_datagrams_total counter
# TYPE moq_relay_drain_forced_total counter
# TYPE moq_relay_draining_sessions gauge
# TYPE moq_relay_dropped_bytes_total counter
# TYPE moq_relay_dropped_frames_total counter
# TYPE moq_relay_dropped_groups_total counter
# TYPE moq_relay_egress_lag_bytes histogram
# TYPE moq_relay_fetches_total counter
# TYPE moq_relay_frames_total counter
# TYPE moq_relay_groups_total counter
# TYPE moq_relay_inflated_bytes_total counter
# TYPE moq_relay_ingress_drift_bytes histogram
# TYPE moq_relay_ingress_timestamp_regressions_total counter
# TYPE moq_relay_pacing_blocked_microseconds_total counter
# TYPE moq_relay_panics_total counter
# TYPE moq_relay_requests_total counter
# TYPE moq_relay_route_changes_total counter
# TYPE moq_relay_route_refusals_total counter
# TYPE moq_relay_route_rewrites_total counter
# TYPE moq_relay_route_sessions_closed_total counter
# TYPE moq_relay_route_withdrawals_total counter
# TYPE moq_relay_sessions_closed_total counter
# TYPE moq_relay_sessions_connected gauge
# TYPE moq_relay_sessions_failed_total counter
# TYPE moq_relay_sessions_opened_total counter
# TYPE moq_relay_sessions_refused_total counter
# TYPE moq_relay_stale_bytes_total counter
# TYPE moq_relay_stale_frames_total counter
# TYPE moq_relay_stale_groups_total counter
# TYPE moq_relay_subscriptions_closed_total counter
# TYPE moq_relay_subscriptions_opened_total counter
# TYPE moq_relay_tls_certificate_not_after_seconds gauge
# TYPE moq_relay_tls_reload_failures_total counter
# TYPE moq_relay_viewers_closed_total counter
# TYPE moq_relay_viewers_opened_total counter
# TYPE moq_relay_wire_lost_bytes_total counter
# TYPE moq_relay_wire_rx_bytes_total counter
# TYPE moq_relay_wire_tx_bytes_total counter
counter moq_relay_accept_failures_total{class="connection",listener="tcp"} 0
counter moq_relay_accept_failures_total{class="exhausted",listener="tcp"} 0
counter moq_relay_accept_failures_total{class="unknown",listener="tcp"} 0
counter moq_relay_announces_ended_total{role="publisher",tier="edge"} 0
counter moq_relay_announces_ended_total{role="subscriber",tier="edge"} 0
counter moq_relay_announces_started_total{role="publisher",tier="edge"} 0
counter moq_relay_announces_started_total{role="subscriber",tier="edge"} 1
counter moq_relay_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_credit_held_evicted_microseconds_total{tier="edge"} 0
counter moq_relay_credit_held_readers_microseconds_total{tier="edge"} 0
counter moq_relay_credit_stalled_microseconds_total{tier="edge"} 0
counter moq_relay_credit_stalls_total{tier="edge"} 0
counter moq_relay_cwnd_blocked_microseconds_total{tier="edge"} 0
counter moq_relay_datagrams_total{role="publisher",tier="edge"} 0
counter moq_relay_datagrams_total{role="subscriber",tier="edge"} 0
counter moq_relay_drain_forced_total{tier="edge"} 0
counter moq_relay_dropped_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_dropped_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_dropped_frames_total{role="publisher",tier="edge"} 0
counter moq_relay_dropped_frames_total{role="subscriber",tier="edge"} 0
counter moq_relay_dropped_groups_total{role="publisher",tier="edge"} 0
counter moq_relay_dropped_groups_total{role="subscriber",tier="edge"} 0
counter moq_relay_fetches_total{role="publisher",tier="edge"} 0
counter moq_relay_fetches_total{role="subscriber",tier="edge"} 0
counter moq_relay_frames_total{role="publisher",tier="edge"} 0
counter moq_relay_frames_total{role="subscriber",tier="edge"} 0
counter moq_relay_groups_total{role="publisher",tier="edge"} 0
counter moq_relay_groups_total{role="subscriber",tier="edge"} 0
counter moq_relay_inflated_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_inflated_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_ingress_timestamp_regressions_total{tier="edge"} 0
counter moq_relay_pacing_blocked_microseconds_total{tier="edge"} 0
counter moq_relay_requests_total{tier="edge"} 1
counter moq_relay_route_changes_total{tier="edge"} 0
counter moq_relay_route_refusals_total{reason="looped",tier="edge"} 0
counter moq_relay_route_refusals_total{reason="path",tier="edge"} 0
counter moq_relay_route_refusals_total{reason="scope",tier="edge"} 0
counter moq_relay_route_rewrites_total{tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="malformed",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="other",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="overrun",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="role",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="stalled",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="unasked",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="received",kind="dead",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="received",kind="drain",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="sent",kind="dead",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="sent",kind="drain",tier="edge"} 0
counter moq_relay_sessions_closed_total{tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="application",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="expired",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="idle_timeout",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="protocol_violation",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="too_many_requests",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="transport",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="unauthorized",tier="edge"} 0
counter moq_relay_sessions_opened_total{tier="edge"} 1
counter moq_relay_sessions_refused_total{reason="expired"} 0
counter moq_relay_sessions_refused_total{reason="forbidden"} 0
counter moq_relay_sessions_refused_total{reason="limit"} 0
counter moq_relay_sessions_refused_total{reason="membership"} 0
counter moq_relay_sessions_refused_total{reason="refused"} 0
counter moq_relay_sessions_refused_total{reason="request"} 0
counter moq_relay_sessions_refused_total{reason="unavailable"} 1
counter moq_relay_tls_reload_failures_total{listener="quic"} 0
gauge moq_relay_tls_certificate_not_after_seconds{index="0",listener="quic",name="a.invalid"} 1999987200
gauge moq_relay_tls_certificate_not_after_seconds{index="1",listener="quic",name="b.invalid"} 1999987200
counter moq_relay_stale_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_stale_frames_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_frames_total{role="subscriber",tier="edge"} 0
counter moq_relay_stale_groups_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_groups_total{role="subscriber",tier="edge"} 0
counter moq_relay_subscriptions_closed_total{role="publisher",tier="edge"} 0
counter moq_relay_subscriptions_closed_total{role="subscriber",tier="edge"} 0
counter moq_relay_subscriptions_opened_total{role="publisher",tier="edge"} 0
counter moq_relay_subscriptions_opened_total{role="subscriber",tier="edge"} 0
counter moq_relay_viewers_closed_total{role="publisher",tier="edge"} 0
counter moq_relay_viewers_closed_total{role="subscriber",tier="edge"} 0
counter moq_relay_viewers_opened_total{role="publisher",tier="edge"} 0
counter moq_relay_viewers_opened_total{role="subscriber",tier="edge"} 0
counter moq_relay_wire_lost_bytes_total{tier="edge"} 0
counter moq_relay_wire_rx_bytes_total{tier="edge"} 0
counter moq_relay_wire_tx_bytes_total{tier="edge"} 0
gauge moq_relay_accept_stalled_seconds{listener="tcp"} 0
gauge moq_relay_cache_capacity_bytes{} 1024
gauge moq_relay_cache_pinned_bytes{} 0
gauge moq_relay_cache_used_bytes{} 0
gauge moq_relay_draining_sessions{} 0
gauge moq_relay_sessions_connected{state="active",tier="edge"} 0
gauge moq_relay_sessions_connected{state="idle",tier="edge"} 1
histogram moq_relay_egress_lag_bytes_bucket{le="0.05",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="0.1",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="0.25",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="0.5",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="1",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="2",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="5",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_bucket{le="inf",tier="edge"} 0
histogram moq_relay_egress_lag_bytes_count{tier="edge"} 0
histogram moq_relay_egress_lag_bytes_sum{tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="0.05",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="0.1",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="0.25",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="0.5",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="1",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="2",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="5",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_bucket{le="inf",tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_count{tier="edge"} 0
histogram moq_relay_ingress_drift_bytes_sum{tier="edge"} 0
"#;

#[cfg(uring)]
const EXPECTED_URING_SERIES: &str = r#"
# TYPE moq_relay_uring_completions_total counter
# TYPE moq_relay_uring_cqes_per_enter histogram
# TYPE moq_relay_uring_enters_total counter
# TYPE moq_relay_uring_parks_total counter
# TYPE moq_relay_uring_passes_total counter
# TYPE moq_relay_uring_rx_datagrams_total counter
# TYPE moq_relay_uring_rx_enobufs_total counter
# TYPE moq_relay_uring_rx_exhausted_total counter
# TYPE moq_relay_uring_rx_pool_bytes gauge
# TYPE moq_relay_uring_rx_pool_in_use_bytes gauge
# TYPE moq_relay_uring_rx_receives_total counter
# TYPE moq_relay_uring_sq_full_enters_total counter
# TYPE moq_relay_uring_sqes_per_enter histogram
# TYPE moq_relay_uring_submissions_total counter
# TYPE moq_relay_uring_timers_active gauge
# TYPE moq_relay_uring_timers_armed_total counter
# TYPE moq_relay_uring_timers_cancelled_total counter
# TYPE moq_relay_uring_timers_fired_total counter
# TYPE moq_relay_uring_turns_total counter
# TYPE moq_relay_uring_tx_datagrams_total counter
# TYPE moq_relay_uring_tx_oversized_total counter
# TYPE moq_relay_uring_tx_pool_bytes gauge
# TYPE moq_relay_uring_tx_pool_in_use_bytes gauge
# TYPE moq_relay_uring_tx_sends_total counter
# TYPE moq_relay_uring_tx_stalls_total counter
# TYPE moq_relay_uring_wakes_total counter
counter moq_relay_uring_completions_total{worker="0"} 0
counter moq_relay_uring_enters_total{worker="0"} 0
counter moq_relay_uring_parks_total{worker="0"} 0
counter moq_relay_uring_passes_total{worker="0"} 0
counter moq_relay_uring_rx_datagrams_total{worker="0"} 0
counter moq_relay_uring_rx_enobufs_total{worker="0"} 0
counter moq_relay_uring_rx_exhausted_total{worker="0"} 0
counter moq_relay_uring_rx_receives_total{worker="0"} 0
counter moq_relay_uring_sq_full_enters_total{worker="0"} 0
counter moq_relay_uring_submissions_total{worker="0"} 0
counter moq_relay_uring_timers_armed_total{worker="0"} 0
counter moq_relay_uring_timers_cancelled_total{worker="0"} 0
counter moq_relay_uring_timers_fired_total{worker="0"} 0
counter moq_relay_uring_turns_total{worker="0"} 0
counter moq_relay_uring_tx_datagrams_total{worker="0"} 0
counter moq_relay_uring_tx_oversized_total{worker="0"} 0
counter moq_relay_uring_tx_sends_total{worker="0"} 0
counter moq_relay_uring_tx_stalls_total{worker="0"} 0
counter moq_relay_uring_wakes_total{worker="0"} 0
gauge moq_relay_uring_rx_pool_bytes{worker="0"} 0
gauge moq_relay_uring_rx_pool_in_use_bytes{worker="0"} 0
gauge moq_relay_uring_timers_active{worker="0"} 0
gauge moq_relay_uring_tx_pool_bytes{worker="0"} 0
gauge moq_relay_uring_tx_pool_in_use_bytes{worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="0",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="1",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="128",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="16",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="2",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="256",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="32",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="4",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="64",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="8",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="inf",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_count{worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_sum{worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="0",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="1",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="128",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="16",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="2",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="256",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="32",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="4",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="64",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="8",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="inf",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_count{worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_sum{worker="0"} 0
"#;

const EXPECTED_DEMUX_SERIES: &str = r#"
# TYPE moq_relay_demux_dropped_total counter
counter moq_relay_demux_dropped_total{reason="overflow"} 0
counter moq_relay_demux_dropped_total{reason="stun"} 0
counter moq_relay_demux_dropped_total{reason="unclaimed"} 0
counter moq_relay_demux_dropped_total{reason="unknown"} 0
"#;

/// Forced closes count under the tier their stats keep, so aggregate or disabled stats never
/// grow a series per grant tier, and a single-phase relay reports no family at all.
#[tokio::test(start_paused = true)]
async fn forced_closes_follow_the_stats_tiers() {
	use moq_net::stats::{Registry, SessionInfo, Tier};
	let window = std::time::Duration::from_secs(1);
	let tier = |name| Tier::new(moq_net::Path::from_static(name));
	for (stats, expected) in [
		(
			Registry::new(Default::default()),
			&[("edge", 0), ("paid", 2), ("trial", 1)][..],
		),
		(Registry::aggregate(Default::default()), &[("", 3)][..]),
		(Registry::disabled(), &[("", 3)][..]),
	] {
		let (trigger, external) = crate::shutdown::Observer::new(window);
		let (_finish, peers) = crate::shutdown::Observer::new(window);
		for name in ["edge", "paid", "trial"] {
			drop(stats.tier(tier(name)).session(SessionInfo::new(moq_net::Path::empty())));
		}
		trigger.start();
		let deadline = kio::clock::now().saturating_add(window);
		let draining: Vec<_> = ["paid", "paid", "trial"]
			.map(|name| external.test_draining(deadline, tier(name)))
			.into();
		kio::clock::sleep(window).await;
		drop(draining);

		let shutdown = Some(peers.with_external(&external));
		let body = scrape(InternalState {
			stats: stats.clone(),
			shutdown,
			..state()
		})
		.await;
		let rows: Vec<_> = body
			.lines()
			.filter(|line| line.starts_with("moq_relay_drain_forced_total{"))
			.collect();
		let expected: Vec<_> = expected
			.iter()
			.map(|(tier, count)| format!("moq_relay_drain_forced_total{{tier=\"{tier}\"}} {count}"))
			.collect();
		assert_eq!(rows, expected);

		let single = scrape(InternalState {
			stats,
			shutdown: Some(external),
			..state()
		})
		.await;
		assert!(!single.contains("moq_relay_drain_forced"), "{single}");
	}
}
