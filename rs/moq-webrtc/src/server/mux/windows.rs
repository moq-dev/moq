use super::*;

/// An ICE check to a closed port must not turn the next peer's receive into WSAECONNRESET.
#[tokio::test]
async fn dual_stack_mux_ignores_an_unreachable_candidate() {
	kio::clock::host_time();
	let mux = Mux::bind("[::]:0".parse().unwrap(), &[]).await.unwrap();
	let dst = (Ipv4Addr::LOCALHOST, mux.local_addr().port());
	// Read the socket directly so the demux loop can't consume a receive error.
	let socket = mux.socket().udp().clone();
	drop(mux);

	let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
	let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
		.await
		.unwrap()
		.local_addr()
		.unwrap();
	socket
		.send_to(&[0], (Ipv4Addr::LOCALHOST.to_ipv6_mapped(), closed.port()))
		.await
		.unwrap();
	peer.send_to(&[1], dst).await.unwrap();
	let mut buf = [0];
	let (_, src) = socket.recv_from(&mut buf).await.unwrap();
	assert_eq!(crate::ice::canonical(src), peer.local_addr().unwrap());
	assert_eq!(buf, [1]);
}
