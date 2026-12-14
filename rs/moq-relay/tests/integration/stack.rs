//! The library's startup and serving futures fit a Windows main-thread stack.

#![cfg(debug_assertions)]

use moq_relay::{Config, Relay};

async fn load_and_run(clients: tokio::runtime::Handle) {
	// Process-wide: another test in this binary may have installed it first.
	moq_tokio::crypto::install_default();
	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.ws = true;
	config.stats.enabled = true;
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.drain_timeout = Some((std::time::Duration::ZERO).into());
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let ready = relay.ready();
	let trigger = relay.shutdown_trigger().clone();
	let url: url::Url = format!("https://{}/", relay.quic_addr().unwrap()).parse().unwrap();
	let connected = clients.spawn(async move {
		ready.wait().await.expect("relay ready");
		let path = crate::smoke::path_round_trip(crate::smoke::newest_lite_version(), url.clone(), url, "test").await;
		assert_eq!(path, "test");
	});
	let (result, ()) = tokio::join!(relay.run(), async {
		connected.await.expect("clients failed");
		trigger.start();
	});
	result.expect("run relay");
}

#[test]
fn debug_relay_load_and_run_fit_windows_stack() {
	kio::clock::host_time();
	// Keep both client handshakes off the stack under test.
	let clients = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.unwrap();
	let handle = clients.handle().clone();
	std::thread::Builder::new()
		.stack_size(1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("runtime")
				.block_on(load_and_run(handle));
		})
		.expect("spawn small-stack thread")
		.join()
		.expect("relay panicked");
}
