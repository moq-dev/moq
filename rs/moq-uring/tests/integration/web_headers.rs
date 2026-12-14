//! Partial stream headers must not make unrelated ready streams cost a scan of every stream.

#![cfg(feature = "quic")]

use std::net::UdpSocket;
use std::thread::JoinHandle;

use moq_uring::{Config, Worker, quic, udp};

use crate::support;

enum Command {
	Round(tokio::sync::oneshot::Sender<()>),
	Finish,
}

/// A WebTransport session holding `pending` partial-header streams while serving `ready` streams.
pub struct Fixture {
	pending: usize,
	ready: usize,
	start: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
	acked: Option<tokio::sync::oneshot::Sender<()>>,
	client: Option<JoinHandle<()>>,
	session: quic::web::Session,
	_endpoint: quic::Endpoint,
	worker: Worker,
}

impl Fixture {
	/// Build the worker, certificates, client, and `pending` partial-header streams in setup.
	pub fn new(pending: usize, ready: usize) -> Self {
		kio::clock::host_time();
		let mut worker = Worker::new(Config::default()).expect("worker");
		let handle = worker.handle();
		let certs = support::certs().expect("certificates");
		let mut server = quic::server::Config::new(certs.server(&["h3"]));
		server.transport.limits.max_streams = std::num::NonZeroU64::new((pending + ready + 4) as u64);
		let socket = handle
			.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
			.expect("socket");
		let endpoint =
			quic::Endpoint::new(quic::endpoint::Config::default().with_server(server), socket).expect("endpoint");
		let address = endpoint.local_addr();
		let (start_tx, mut start_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
		let (acked, acknowledgement) = tokio::sync::oneshot::channel();
		let client = std::thread::spawn(move || {
			let _ = rind_rustls::default_provider().install_default();
			let runtime = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("runtime");
			runtime.block_on(async {
				let request = moq_tokio::quic::web::ConnectRequest::new(
					url::Url::parse(&format!("https://{address}/headers")).unwrap(),
				);
				let session = support::web_connect(request, Default::default())
					.await
					.expect("connect");
				let mut uni = Vec::new();
				let mut bi = Vec::new();
				for _ in 0..pending {
					let mut send = session.connection().open_uni(Default::default()).await.unwrap();
					send.write_all(&[0x40][..]).await.unwrap();
					uni.push(send);
					let (mut send, recv) = session.connection().open_bi(Default::default()).await.unwrap();
					send.write_all(&[0x40][..]).await.unwrap();
					bi.push((send, recv));
				}
				// Signal the server once every partial-header stream has been opened and written.
				let mut setup_done = session.open_uni(Default::default()).await.unwrap();
				setup_done.write_all(&[0xfe][..]).await.unwrap();
				drop(setup_done.finish());

				while let Some(command) = start_rx.recv().await {
					match command {
						Command::Round(done) => {
							for sequence in 0..ready {
								let mut send = session.open_uni(Default::default()).await.unwrap();
								send.write_all(sequence.to_be_bytes().as_slice()).await.unwrap();
								drop(send.finish());
								let (mut send, recv) = session.open_bi(Default::default()).await.unwrap();
								send.write_all(sequence.to_be_bytes().as_slice()).await.unwrap();
								drop(send.finish());
								drop(recv);
							}
							let _ = done.send(());
						}
						Command::Finish => {
							// The receiver has delivered every ready stream while these were mid-header.
							// Complete a two-byte type and an eight-byte session id, preserving the payload.
							for mut send in uni {
								send.write_all(&[0x54, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0xa5][..])
									.await
									.unwrap();
								drop(send.finish());
							}
							for (mut send, recv) in bi {
								send.write_all(&[0x41, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0xa5][..])
									.await
									.unwrap();
								drop(send.finish());
								drop(recv);
							}
							// Wait for acknowledgement so the client stays alive until all payloads arrived.
							let mut recv = session.accept_uni().await.unwrap();
							assert_eq!(recv.read_to_end(1).await.unwrap(), [0xff]);
							acknowledgement.await.expect("server received the ACK");
							return;
						}
					}
				}
			});
		});

		let session = worker
			.block_on(async {
				let conn = endpoint.accept().await.unwrap();
				let session = quic::web::Request::accept(conn).await.unwrap().ok().await.unwrap();
				let mut setup_done = session.accept_uni().await.unwrap();
				assert_eq!(setup_done.read_to_end(1).await.unwrap(), [0xfe]);
				session
			})
			.expect("worker");

		Self {
			pending,
			ready,
			start: Some(start_tx),
			acked: Some(acked),
			client: Some(client),
			session,
			_endpoint: endpoint,
			worker,
		}
	}

	/// Serve one round of `ready` uni and bi streams while `pending` headers remain stalled.
	pub fn round(&mut self) {
		let start = self.start.as_ref().expect("fixture active");
		let session = &self.session;
		let ready = self.ready;
		self.worker
			.block_on(async {
				let (done, sent) = tokio::sync::oneshot::channel();
				start.send(Command::Round(done)).unwrap();
				for sequence in 0..ready {
					let mut recv = session.accept_uni().await.unwrap();
					assert_eq!(recv.read_to_end(8).await.unwrap(), sequence.to_be_bytes());
					let (send, mut recv) = session.accept_bi().await.unwrap();
					assert_eq!(recv.read_to_end(8).await.unwrap(), sequence.to_be_bytes());
					drop(send.finish());
				}
				sent.await.unwrap();
			})
			.expect("worker");
	}

	/// Complete every pending partial-header stream and verify its payload arrives intact.
	#[allow(dead_code, reason = "called by the integration test; benchmarks drop after rounds")]
	pub fn finish(mut self) {
		let start = self.start.take().expect("fixture active");
		let acked = self.acked.take().expect("fixture active");
		let session = &self.session;
		let pending = self.pending;
		self.worker
			.block_on(async {
				start.send(Command::Finish).unwrap();
				for _ in 0..pending {
					let mut recv = session.accept_uni().await.unwrap();
					assert_eq!(recv.read_to_end(1).await.unwrap(), [0xa5]);
					let (send, mut recv) = session.accept_bi().await.unwrap();
					assert_eq!(recv.read_to_end(1).await.unwrap(), [0xa5]);
					drop(send.finish());
				}
				let mut send = session.open_uni(Default::default()).await.unwrap();
				send.write_all(&[0xff][..]).await.unwrap();
				assert_eq!(send.finish().await.unwrap(), None);
				acked.send(()).expect("release client");
			})
			.expect("worker");
		if let Some(client) = self.client.take() {
			client.join().expect("client thread");
		}
	}
}

impl Drop for Fixture {
	fn drop(&mut self) {
		drop(self.start.take());
		drop(self.acked.take());
		if let Some(client) = self.client.take() {
			client.join().expect("client thread");
		}
	}
}

/// Serve ready uni and bi streams while other streams hold partial headers, then finish them.
#[allow(
	dead_code,
	reason = "called by the integration test; benchmarks use Fixture directly"
)]
pub fn run(pending: usize, ready: usize, iterations: u64) {
	let mut fixture = Fixture::new(pending, ready);
	for _ in 0..iterations {
		fixture.round();
	}
	fixture.finish();
}
