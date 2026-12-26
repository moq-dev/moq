//! What a connect reports when its timeout ends a dial that had already lost some attempts.

use super::*;
use crate::Transport;
use crate::connect::DEFAULT_RACE;
use crate::failover::race;
use crate::resolve::Candidates;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

fn addr(s: &str) -> SocketAddr {
	s.parse().unwrap()
}

fn refused() -> std::io::Error {
	std::io::ErrorKind::ConnectionRefused.into()
}

/// A one-shot client whose every dial runs `dial`, given the dial's number.
fn client<F, Fut>(dial: F) -> Client
where
	F: Fn(usize, Record) -> Fut + Send + Sync + 'static,
	Fut: Future<Output = crate::Result<Dialed>> + Send + 'static,
{
	let mut client = crate::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false);
	let dials = AtomicUsize::new(0);
	client.dialer = Some(Arc::new(move |_, _, record| {
		Box::pin(dial(dials.fetch_add(1, Ordering::Relaxed), record))
	}));
	client
}

async fn failure(client: Client, addrs: impl Into<Addrs>) -> Error {
	client.connect(addrs).await.expect_err("nothing answers")
}

fn url() -> Url {
	"https://relay.test/".parse().unwrap()
}

/// The failures a timeout carried, as `(transport, address, message)`.
fn failures(err: &Error) -> Vec<(Transport, Option<SocketAddr>, String)> {
	let Error::ConnectTimeoutFailures { timeout, failures } = err else {
		panic!("not a timeout with failures: {err}");
	};
	assert_eq!(*timeout, TIMEOUT);
	let listed = failures.iter().map(|f| (f.transport, f.addr, f.error.to_string()));
	listed.collect()
}

/// Race two addresses over TCP, the first of which is refused while the second runs `second`.
async fn lossy<F: Future<Output = Result<(), crate::tcp::Error>>>(
	record: &Record,
	second: impl Fn() -> F,
) -> crate::Result<()> {
	let arm = record.arm(Transport::Tcp);
	let candidates = Candidates::fixed([addr("1.1.1.1:1"), addr("2.2.2.2:2")]);
	Ok(race(candidates, DEFAULT_RACE, arm.race(), |dest| {
		let second = second();
		async move {
			match dest == addr("1.1.1.1:1") {
				true => Err(refused().into()),
				false => second.await,
			}
		}
	})
	.await?)
}

#[tokio::test(start_paused = true)]
async fn a_refusal_before_a_blackhole_is_reported() {
	let start = kio::clock::now();
	let client = client(|_, record| async move {
		lossy(&record, std::future::pending).await?;
		unreachable!("the second address never answers")
	});
	let err = failure(client, url()).await;
	assert_eq!(start.elapsed(), TIMEOUT, "the refusal must not end the dial early");
	assert_eq!(
		failures(&err),
		[(Transport::Tcp, Some(addr("1.1.1.1:1")), refused().to_string())]
	);
	assert_eq!(
		err.to_string(),
		format!(
			"connect timed out after 30s; failed attempts: tcp 1.1.1.1:1: {}",
			refused()
		)
	);
	assert_eq!(err.retry(), moq_net::Retry::Same);
}

#[tokio::test(start_paused = true)]
async fn a_blackhole_alone_is_a_plain_timeout() {
	let err = failure(client(|_, _| std::future::pending()), url()).await;
	assert!(matches!(err, Error::ConnectTimeout(TIMEOUT)), "{err}");
}

/// A win keeps the earlier refusal, since the handshake above the race can still stall.
#[tokio::test(start_paused = true)]
async fn a_slow_address_wins_after_a_refusal_and_keeps_it_on_record() {
	let record = Record::default();
	let won = lossy(&record, || async {
		kio::clock::sleep(Duration::from_secs(5)).await;
		Ok(())
	});
	won.await.expect("the slow address connected");
	let kept = record.take();
	assert_eq!(kept.len(), 1);
	assert_eq!(kept[0].addr, Some(addr("1.1.1.1:1")));
	assert!(record.take().is_empty());
}

/// Each address of the walk is its own dial, so the last one's timeout names only its own.
#[tokio::test(start_paused = true)]
async fn a_later_dial_starts_with_an_empty_record() {
	let client = client(|dial, record| async move {
		if dial == 0 {
			// Its error names only the server's answer, so the refusal is still on record.
			lossy(&record, || async { Ok(()) }).await?;
			return Err(Error::ConnectFailed);
		}
		std::future::pending().await
	});
	let err = failure(client.clone(), Addrs::new(url()).or(url())).await;
	assert!(matches!(err, Error::ConnectTimeout(TIMEOUT)), "{err}");
}

/// An address cut off for the next one names what it lost too, for the caller signing that dial.
#[tokio::test(start_paused = true)]
async fn an_address_cut_off_for_the_next_names_its_failures() {
	let mut client = client(|_, record| async move {
		lossy(&record, std::future::pending).await?;
		unreachable!("the second address never answers")
	});
	let dials = crate::connection::Dials::new();
	client = client.with_credentials(dials.clone());
	let answers = tokio::spawn(crate::runtime::boxed(async move {
		dials.next().await.expect("the first dial").present(Vec::new());
		let next = dials.next().await.expect("the next address");
		next.failure().expect("the first was cut off").to_string()
	}));
	failure(client, Addrs::new(url()).or(url())).await;
	let cut = answers.await.unwrap();
	assert!(cut.starts_with("timed out connecting to "), "{cut}");
	assert!(cut.ends_with(&format!("tcp 1.1.1.1:1: {}", refused())), "{cut}");
}

/// Each transport that failed whole is reported by address, QUIC first whichever lost first,
/// and a refusal inside the timeout is no verdict on the transport still pending.
#[tokio::test(start_paused = true)]
async fn a_failed_transport_is_reported_beside_a_pending_one() {
	type Quic = crate::Result<()>;
	type WebSocket = Option<crate::Result<()>>;
	async fn dial(record: Record, quic_fails: bool) -> crate::Result<Dialed> {
		let arms = Arms {
			quic: record.arm(Transport::WebTransport),
			websocket: record.arm(Transport::WebSocket),
		};
		let quic = async {
			// The second as a dual-stack socket dials it.
			let candidates = Candidates::fixed([addr("1.1.1.1:1"), addr("[::ffff:2.2.2.2]:2")]);
			race(candidates, DEFAULT_RACE, arms.quic.race(), |dest| async move {
				if !quic_fails && dest == addr("[::ffff:2.2.2.2]:2") {
					return std::future::pending().await;
				}
				Err(crate::quic::Error::NoDnsEntries)
			})
			.await
			.map_err(Error::from) as Quic
		};
		let websocket = async {
			if quic_fails {
				return std::future::pending().await;
			}
			let res = race(
				Candidates::fixed([addr("[fe80::3%2]:3")]),
				DEFAULT_RACE,
				arms.websocket.race(),
				|_| async { Err(crate::ConnectError::Forbidden.into()) },
			);
			Some(res.await.map_err(|err: crate::websocket::Error| err.into())) as WebSocket
		};
		race_transport_connect(&url(), &arms, quic, websocket).await?;
		unreachable!("one transport never answers")
	}

	let none = crate::quic::Error::NoDnsEntries.to_string();
	let err = failure(client(|_, record| dial(record, true)), url()).await;
	assert_eq!(
		failures(&err),
		[
			(Transport::WebTransport, Some(addr("1.1.1.1:1")), none.clone()),
			(Transport::WebTransport, Some(addr("2.2.2.2:2")), none.clone()),
		]
	);

	let err = failure(client(|_, record| dial(record, false)), url()).await;
	assert_eq!(
		failures(&err),
		[
			(Transport::WebTransport, Some(addr("1.1.1.1:1")), none),
			(
				Transport::WebSocket,
				Some(addr("[fe80::3%2]:3")),
				crate::ConnectError::Forbidden.to_string()
			),
		]
	);
	assert!(!err.is_auth(), "{err}");
	assert_eq!((err.connect_error(), err.status()), (None, None));
	assert_eq!(err.retry(), moq_net::Retry::Same);
}

/// A real `ws://` or `wss://` dial with no override reports which address refused it.
#[tokio::test]
async fn a_websocket_dial_names_its_refused_address() {
	kio::clock::host_time(); // real sockets over loopback
	let client = crate::connect::Config::default().init(Default::default()).unwrap();
	for scheme in ["ws", "wss"] {
		// Bound and dropped, so nothing listens on it.
		let closed = std::net::TcpListener::bind("127.0.0.1:0")
			.unwrap()
			.local_addr()
			.unwrap();
		let url: Url = format!("{scheme}://{closed}/").parse().unwrap();
		let record = Record::default();
		let arms = Arms {
			quic: record.arm(Transport::Quic),
			websocket: record.arm(Transport::WebSocket),
		};
		let alpns = client.versions.alpns();
		let dial = client.websocket_dial(&alpns, &client.qmux);
		let refused = tokio::sync::Notify::new();
		let websocket = async {
			let dialed = dial.connect(url.clone().into(), &arms.websocket).await;
			refused.notify_one();
			Some(dialed.map_err(Error::from))
		};
		let quic = std::future::pending::<crate::Result<()>>();
		// Windows retries a refused loopback connect for about two seconds, so wait for the
		// refusal itself. Biased, so the race handles it first.
		tokio::select! {
			biased;
			_ = race_transport_connect(&url, &arms, quic, websocket) => panic!("the refusal ended the race"),
			_ = refused.notified() => {}
		}
		let lost: Vec<_> = record.take().iter().map(|f| (f.transport, f.addr)).collect();
		assert_eq!(lost, [(Transport::WebSocket, Some(closed))], "{scheme}");
	}
}

/// A peer that accepts TCP and then never speaks fails a WebSocket dial at the handshake
/// timeout, before the connect timeout.
async fn check_stalled_handshake(scheme: &str) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("{scheme}://{}/", listener.local_addr().unwrap())
		.parse()
		.unwrap();
	let client = crate::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false);
	let handshake = client.qmux.handshake_timeout.expect("a default handshake timeout");
	assert!(handshake < TIMEOUT);

	let mut connecting = client.connect(url).into_future();
	let _silent = tokio::select! {
		res = &mut connecting => panic!("ended before the peer accepted: {:?}", res.err()),
		res = listener.accept() => res.unwrap().0,
	};
	// Only after TCP connected, so no timer races the socket.
	tokio::time::pause();
	let start = kio::clock::now();
	let err = connecting.await.expect_err("connected to a peer that never spoke");
	assert!(start.elapsed() < TIMEOUT, "{:?}", start.elapsed());
	let expected = Error::from(crate::websocket::Error::Connect {
		message: qmux::Error::HandshakeTimeout.to_string(),
		status: None,
	});
	assert_eq!(err.to_string(), expected.to_string());
}

#[tokio::test]
async fn a_stalled_upgrade_ends_at_the_handshake_timeout() {
	check_stalled_handshake("ws").await;
}

#[tokio::test]
async fn a_stalled_tls_handshake_ends_at_the_handshake_timeout() {
	check_stalled_handshake("wss").await;
}
