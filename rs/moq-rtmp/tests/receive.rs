use moq_net::bandwidth::{Cap, Limit, Rate};
use moq_rtmp::{Client, Receive, Request};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn embedder_can_pause_and_resume_rtmp_reads() {
	kio::clock::host_time();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let client = TcpStream::connect(addr).await.unwrap();
	let (socket, peer) = listener.accept().await.unwrap();
	let publisher = async {
		let url = format!("rtmp://{addr}/live").parse().unwrap();
		let client = Client::with_stream(client, &url).await.unwrap();
		client.forward("camera").await.unwrap()
	};
	let accept = async {
		// Ensure the handshake is already readable so only the cap can block it.
		assert_eq!(socket.peek(&mut [0]).await.unwrap(), 1);
		let limit = Limit::default();
		let mut receive = Receive::new(socket, limit.clone());
		limit.set(Cap::new(Rate::ZERO));
		assert!(futures_util::poll!(std::pin::pin!(receive.read(&mut [0]))).is_pending());

		limit.set(None);
		Request::handshake(receive, peer).await.unwrap().unwrap()
	};
	tokio::select! {
		request = accept => assert_eq!(request.stream_key(), "camera"),
		_ = publisher => panic!("publisher accepted before admission"),
	}
}
