use super::*;

#[tokio::test]
async fn capped_grant_requires_a_metered_connection() {
	kio::clock::host_time();
	let dir = TempDir::new().unwrap();
	let (_, cert, _) = make_certs(&dir);
	let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
	let mut config = Config::default();
	config.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.ws = true;
	let (auth, mut admissions) = crate::auth::Auth::embedded("test");
	let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
	let web = Builder::new(auth, cluster, certificates, config)
		.build()
		.bind()
		.unwrap();
	let addr = web.addrs().http.unwrap();
	let routes = web.routes();
	let serving = tokio::spawn(crate::task::boxed(web.serve(routes)));
	let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
	grant.publish.rate = Some(moq_auth::Rate::from_bps(800_000).unwrap());
	grant.subscribe.rate = grant.publish.rate;
	for path in ["/fetch/room/video", "/announced/room"] {
		let response = reqwest::get(format!("http://{addr}{path}"));
		let (response, ()) = tokio::join!(response, async {
			admissions
				.next()
				.await
				.unwrap()
				.grant(moq_auth::lease::Consumer::fixed(grant.clone()));
		});
		assert_eq!(response.unwrap().status(), StatusCode::FORBIDDEN);
	}
	let (transport, driver) = qmux::ws::Client::new()
		.with_protocol("moq-lite-07", &[qmux::Version::QMux01])
		.connect(&format!("ws://{addr}/room"))
		.await
		.unwrap();
	tokio::spawn(crate::task::boxed(driver));
	let origin = moq_tokio::origin::spawn();
	let (session, driver) = moq_net::Client::new()
		.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
		.with_publisher(origin.consume())
		.connect(moq_net::clock::Instant::now(), transport)
		.await
		.unwrap();
	tokio::spawn(crate::task::boxed(moq_net::clock::run(driver)));
	admissions
		.next()
		.await
		.unwrap()
		.grant(moq_auth::lease::Consumer::fixed(grant));
	assert!(
		session.peer_implementation().await.is_some(),
		"relay refused capped SETUP"
	);
	serving.abort();
}
