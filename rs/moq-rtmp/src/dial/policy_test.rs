use super::*;

#[tokio::test]
async fn dial_policy_refuses_before_tcp() {
	kio::clock::host_time();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let tls = std::sync::Arc::new(moq_tokio::tls::Connect::default().build().unwrap());
	let mut hosts = vec!["127.0.0.1", "localhost", "[::ffff:127.0.0.1]"];
	// The Windows resolver knows no `inet_aton` spelling, so these fail before the policy.
	if cfg!(unix) {
		hosts.extend(["127.1", "0x7f000001"]);
	}
	for scheme in ["rtmp", "rtmps"] {
		for host in &hosts {
			let url = format!("{scheme}://{host}:{port}/live").parse().unwrap();
			let mut config = Connect::new(url).with_tls(tls.clone());
			config.policy = kuic_sock::DialPolicy::public();
			tokio::select! {
				result = Client::connect(config) => {
					assert!(matches!(result, Err(crate::Error::DialRefused)), "{scheme} {host}: {:?}", result.err());
				}
				_ = listener.accept() => panic!("connected to {scheme} {host}"),
			}
		}
	}
}
