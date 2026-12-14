use super::*;
use crate::auth::{Auth, Caps};
use futures::FutureExt;
use moq_auth::{Grant, Prefix, Rate, Transport, lease};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn caps(bps: u64) -> Caps {
	let rate = Some(Rate::from_bps(bps).unwrap());
	Caps {
		publish: rate,
		subscribe: rate,
	}
}

#[tokio::test(start_paused = true)]
async fn both_directions_spend_one_burst_then_earn_bytes_independently() {
	let (io, mut peer) = tokio::io::duplex(4096);
	let (mut relay, pacer) = Paced::new(io, None);
	let data = [7; 1500];
	peer.write_all(&data).await.unwrap();
	pacer.pace(caps(8000));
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
	let (mut relay, pacer) = Paced::new(io, None);
	let (auth, mut admissions) = Auth::embedded("test");
	let request = auth.request(Transport::WebSocket, "/room");
	let mut grant = Grant::new(Prefix::all(), Prefix::all());
	grant.publish.rate = caps(1).publish;
	grant.subscribe.rate = caps(1).subscribe;
	let (producer, consumer) = lease::Producer::new(grant.clone());
	let (lease, ()) = tokio::join!(auth.admit_paced(request, Some(pacer)), async {
		admissions.next().await.unwrap().grant(consumer);
	});
	let mut lease = lease.unwrap();
	peer.write_all(b"xy").await.unwrap();
	assert_eq!(relay.read_u8().await.unwrap(), b'x');
	relay.write_u8(1).await.unwrap();
	let (mut read, mut write) = tokio::io::split(relay);
	let mut next = Box::pin(async { tokio::join!(read.read_u8(), write.write_u8(2)) });
	assert!(futures::poll!(&mut next).is_pending());
	grant.publish.rate = None;
	grant.subscribe.rate = caps(16).subscribe;
	let start = clock::now();
	producer.update(grant);
	assert!(lease.ended().now_or_never().is_none());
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
	let (mut relay, pacer) = Paced::new(io, Some(|io| io));
	pacer.pace(caps(800_000));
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
