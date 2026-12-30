//! The library's startup and serving futures fit a Windows main-thread stack.

#![cfg(debug_assertions)]

use moq_relay::{Config, Relay};

async fn load_and_run(
	started: tokio::sync::oneshot::Sender<(moq_relay::Ready, moq_relay::shutdown::Trigger, url::Url)>,
) {
	// Process-wide: another test in this binary may have installed it first.
	moq_tokio::crypto::install_default();
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.ws = Some(true);
	config.stats.mode = Some(moq_relay::stats::Mode::Aggregate);
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.drain_timeout = Some((std::time::Duration::ZERO).into());
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let ready = relay.ready();
	let trigger = relay.shutdown_trigger().clone();
	let url: url::Url = format!("https://{}/", relay.quic_addr().unwrap()).parse().unwrap();
	started
		.send((ready, trigger, url))
		.unwrap_or_else(|_| panic!("clients stopped"));
	relay.run().await.expect("run relay");
}

#[tokio::test]
async fn debug_relay_load_and_run_fit_windows_stack() {
	kio::clock::host_time();
	// Keep both client handshakes off the stack under test.
	let (started, clients) = tokio::sync::oneshot::channel();
	let relay = std::thread::Builder::new()
		.stack_size(1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("runtime")
				.block_on(load_and_run(started));
		})
		.expect("spawn small-stack thread");

	let (ready, trigger, url) = clients.await.expect("load relay");
	ready.wait().await.expect("relay ready");
	let path = crate::smoke::path_round_trip(crate::smoke::newest_lite_version(), url.clone(), url, "test").await;
	trigger.start();
	relay.join().expect("relay panicked");
	assert_eq!(path, "test");
}
