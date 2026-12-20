use super::*;

#[test]
fn bind_accepts_default_port_and_socket_addr() {
	assert_eq!(parse_bind(None).unwrap(), SocketAddr::from((Ipv4Addr::LOCALHOST, 4444)));
	assert_eq!(
		parse_bind(Some("0")).unwrap(),
		SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
	);
	assert_eq!(
		parse_bind(Some("0.0.0.0:4444")).unwrap(),
		SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4444))
	);
	assert!(parse_bind(Some("not-an-addr")).is_err());
}

#[test]
fn movement_tracks_elapsed_time_and_bounds_pauses() {
	assert_eq!(step_seconds(None), 0.04);
	assert_eq!(step_seconds(Some(Duration::from_millis(80))), 0.08);
	assert_eq!(step_seconds(Some(Duration::from_secs(10))), 0.25);
}

#[tokio::test]
async fn fingerprint_leaves_excess_connections_in_the_backlog() -> anyhow::Result<()> {
	let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
	let addr = listener.local_addr()?;
	// Accept a probe first so the reactor has observed listener readiness.
	let _probe = tokio::net::TcpStream::connect(addr).await?;
	let mut clients = Vec::new();
	for _ in 0..=MAX_VIEWERS {
		clients.push(tokio::net::TcpStream::connect(addr).await?);
	}

	listener.accept().await?;

	// Poll the server first on each wake, then inspect the remaining backlog.
	let (_, peer) = tokio::select! {
		biased;
		result = serve_fingerprint(&listener, "test".into()) => panic!("server exited: {result:?}"),
		accepted = listener.accept() => accepted?,
		_ = std::future::ready(()) => panic!("server drained the backlog"),
	};
	assert_eq!(peer, clients[MAX_VIEWERS].local_addr()?);
	Ok(())
}
