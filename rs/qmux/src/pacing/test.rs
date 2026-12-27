use super::*;
use moq_net::bandwidth::Rate;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn cap(bps: u64) -> Cap {
	Cap::new(Rate::from_bps(bps))
}

#[tokio::test(start_paused = true)]
async fn both_directions_spend_one_burst_then_earn_bytes_independently() {
	let (io, mut peer) = tokio::io::duplex(4096);
	let mut relay = Paced::new(io);
	let pacer = relay.pacer();
	let data = [7; 1500];
	peer.write_all(&data).await.unwrap();
	pacer.receive.set(cap(8000));
	pacer.send.set(cap(8000));
	let start = clock::now();
	let mut buf = [0; 1500];
	assert_eq!(relay.read(&mut buf).await.unwrap(), 1000);
	assert_eq!(relay.write(&data).await.unwrap(), 1000);
	assert_eq!(start.elapsed(), Duration::ZERO);
	let (mut read, mut write) = tokio::io::split(relay);
	let (received, sent) = tokio::join!(read.read_exact(&mut buf[1000..]), write.write_all(&data[1000..]));
	received.unwrap();
	sent.unwrap();
	assert_eq!(start.elapsed(), Duration::from_millis(500));
	assert_eq!(buf, data);
	peer.read_exact(&mut buf).await.unwrap();
	assert_eq!(buf, data);
}

#[tokio::test(start_paused = true)]
async fn revalidation_changes_a_blocked_write_and_lifts_a_blocked_read() {
	let (io, mut peer) = tokio::io::duplex(64);
	let mut relay = Paced::new(io);
	let pacer = relay.pacer();
	pacer.receive.set(cap(1));
	pacer.send.set(cap(1));
	peer.write_all(b"xy").await.unwrap();
	assert_eq!(relay.read_u8().await.unwrap(), b'x');
	relay.write_u8(1).await.unwrap();
	let (mut read, mut write) = tokio::io::split(relay);
	let mut next = Box::pin(async { tokio::join!(read.read_u8(), write.write_u8(2)) });
	assert!(futures_util::poll!(&mut next).is_pending());
	let start = clock::now();
	pacer.receive.set(None);
	pacer.send.set(cap(16));
	let (received, sent) = next.await;
	assert_eq!(received.unwrap(), b'y');
	sent.unwrap();
	assert_eq!(start.elapsed(), Duration::from_millis(500));
}

#[tokio::test]
async fn tcp_publisher_stalls_and_subscriber_receives_only_earned_bytes() {
	clock::host_time();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let mut peer = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
	let (io, _) = listener.accept().await.unwrap();
	let mut relay = Paced::new(io);
	relay.socket = crate::tcp::stats(&relay.io);
	let pacer = relay.pacer();
	pacer.receive.set(cap(800_000));
	pacer.send.set(cap(800_000));
	let (mut subscriber, mut publisher) = peer.split();
	let (mut read, mut write) = tokio::io::split(&mut relay);
	let data = vec![42; 110_000];
	let mut received = vec![0; data.len()];
	let mut published = vec![0; data.len()];
	let start = clock::now();
	// Send much more than the loopback queues hold, without allocating the flood.
	let mut media = tokio::io::repeat(42).take(64 << 20);
	let flood = tokio::io::copy(&mut media, &mut publisher);
	let transfer = async {
		tokio::join!(
			async {
				read.read_exact(&mut published).await.unwrap();
				assert!(start.elapsed() >= Duration::from_millis(100));
			},
			async { write.write_all(&data).await.unwrap() },
			async {
				subscriber.read_exact(&mut received).await.unwrap();
				assert!(start.elapsed() >= Duration::from_millis(100));
			}
		);
	};
	tokio::select! {
		result = flood => panic!("publisher escaped TCP backpressure: {result:?}"),
		() = transfer => {}
	}
	assert_eq!(published, data);
	assert_eq!(received, data);
}

#[tokio::test]
async fn send_buffer_follows_the_burst_until_lifted() {
	clock::host_time();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
	let (server, _) = listener.accept().await.unwrap();
	let stats = crate::tcp::stats(&server).unwrap();
	let buffer = socket2::SockRef::from(&server);
	let initial = buffer.send_buffer_size().unwrap();
	stats.limit_send_buffer(None).unwrap();
	assert_eq!(buffer.send_buffer_size().unwrap(), initial);

	let reference = socket2::SockRef::from(&client);
	reference
		.set_send_buffer_size(if cfg!(any(target_os = "linux", target_os = "android")) {
			4096
		} else {
			8192
		})
		.unwrap();
	stats.limit_send_buffer(Some(8192)).unwrap();
	let _window = stats.limit_unsent();
	assert_eq!(
		buffer.send_buffer_size().unwrap(),
		reference.send_buffer_size().unwrap()
	);
	stats.limit_send_buffer(None).unwrap();
	#[cfg(any(target_os = "linux", target_os = "android"))]
	{
		reference.set_send_buffer_size(i32::MAX as usize).unwrap();
		assert_eq!(
			buffer.send_buffer_size().unwrap(),
			reference.send_buffer_size().unwrap()
		);
	}
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	{
		// Compare against the same kernel so its rounding applies on both sides.
		reference.set_send_buffer_size(2 * _window.unwrap()).unwrap();
		assert_eq!(
			buffer.send_buffer_size().unwrap(),
			reference.send_buffer_size().unwrap()
		);
	}
	#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios")))]
	assert_eq!(buffer.send_buffer_size().unwrap(), initial);
}
