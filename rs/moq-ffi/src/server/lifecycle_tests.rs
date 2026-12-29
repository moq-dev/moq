use super::*;

/// A server can complete a real handshake on an Apple-sized foreign thread.
#[test]
fn accept_on_a_foreign_thread() {
	crate::ffi::start_host_clock();
	std::thread::Builder::new()
		.name("foreign-session".into())
		.stack_size(512 * 1024)
		.spawn(|| {
			let server = pollster::block_on(MoqServer::listen(MoqServerConfig {
				bind: Some("127.0.0.1:0".into()),
				versions: vec!["moq-lite-07".into()],
				tls: MoqServerTls::Generate {
					hostnames: vec!["localhost".into()],
				},
				quic: Default::default(),
				origins: Default::default(),
				implementation: None,
			}))
			.unwrap();
			let addr = server.local_addr();
			let client = crate::session::MoqClient::new(crate::session::MoqClientConfig {
				bind: Some("127.0.0.1:0".into()),
				versions: vec!["moq-lite-07".into()],
				tls: crate::session::MoqClientTls {
					trust: crate::session::MoqClientTrust::Insecure,
					..Default::default()
				},
				..Default::default()
			})
			.unwrap();
			let connect = crate::ffi::runtime().spawn(async move { client.connect(format!("https://{addr}")).await });
			let request = pollster::block_on(server.accept()).unwrap().unwrap();
			let peer = pollster::block_on(request.accept(MoqSessionOrigins::default())).unwrap();
			let session = pollster::block_on(connect).unwrap().unwrap();
			let everything = crate::auth::MoqGrant {
				publish: vec!["".into()],
				subscribe: vec!["".into()],
				expires: None,
			};
			for grants in [peer.grants(), session.grants()] {
				let mut grant = grants.grant();
				while grant.as_ref() != Some(&everything) {
					grant = pollster::block_on(grants.changed()).unwrap();
				}
			}
			peer.cancel(0);
			session.cancel(0);
			server.cancel();
		})
		.unwrap()
		.join()
		.unwrap();
}
