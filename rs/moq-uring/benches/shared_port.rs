//! What sharing one port costs, on steered io_uring workers over real loopback sockets.
//!
//! `media` sends an RTP datagram from every WebRTC flow and waits for the answer to each, which a
//! feed on its own thread sends: the split, both queues, and both hops between threads. `burst`
//! has every session send at once, far past what the workers hold, so most wait for room. `quic`
//! echoes a stream on every session, with the port all QUIC's or split, which prices the split
//! for traffic that never takes it. All sweep the peers against the workers.
//!
//! Run with `just bench -- -p moq-uring --bench shared_port`.

#[cfg(uring)]
#[path = "../tests/integration/support.rs"]
mod support;

#[cfg(uring)]
mod linux {
	use std::{
		fmt,
		net::{SocketAddr, UdpSocket},
		sync::Arc,
		thread::JoinHandle,
		time::Duration,
	};

	use futures_util::future::join_all;
	use moq_tokio::quic::driver::connection::Connection;
	use moq_uring::quic::demux::{Demux, Transmit, WebRtc};
	use swole::bench;
	use tokio::runtime::Runtime;

	use super::support::{EchoGroup, echo_client, echoed};

	const WORKERS: [u16; 2] = [1, 4];
	/// An RTP packet that fills a datagram most paths carry.
	const RTP: [u8; 1200] = [0x80; 1200];
	/// What each session echoes per iteration.
	const STREAM: usize = 256 * 1024;

	fn runtime(threads: usize) -> Runtime {
		tokio::runtime::Builder::new_multi_thread()
			.worker_threads(threads)
			.enable_all()
			.build()
			.expect("runtime")
	}

	/// Named `flows_<n>/workers_<n>`.
	#[derive(Clone, Copy)]
	struct Flows {
		flows: usize,
		workers: u16,
	}

	impl fmt::Display for Flows {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			write!(f, "flows_{}/workers_{}", self.flows, self.workers)
		}
	}

	fn flows() -> impl Iterator<Item = Flows> {
		[1, 16, 128]
			.into_iter()
			.flat_map(|flows| WORKERS.map(|workers| Flows { flows, workers }))
	}

	/// Workers splitting their port to a feed that returns every datagram to its sender.
	struct Media {
		group: Option<EchoGroup>,
		feed: Option<JoinHandle<()>>,
		peers: Vec<UdpSocket>,
	}

	/// Answer every datagram with itself until the workers release the port.
	async fn answer(webrtc: WebRtc) {
		while let Some(datagram) = webrtc.recv().await {
			let transmit = Transmit {
				destination: datagram.remote,
				ecn: None,
				contents: &datagram.data,
				segment_size: None,
				src_ip: datagram.local,
			};
			webrtc.send(&transmit).await.expect("answer");
		}
	}

	impl Media {
		fn new(case: Flows) -> Self {
			let demux = Demux::default();
			let webrtc = demux.webrtc();
			let group = EchoGroup::new("127.0.0.1:0", case.workers, Some(&demux));
			let feed = std::thread::spawn(move || runtime(1).block_on(answer(webrtc)));
			let peers = (0..case.flows).map(|_| {
				let peer = UdpSocket::bind("127.0.0.1:0").expect("bind");
				peer.connect(group.addr).expect("connect");
				// A lost datagram fails the run rather than hanging it.
				peer.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
				peer
			});
			let peers = peers.collect();
			Self {
				group: Some(group),
				feed: Some(feed),
				peers,
			}
		}
	}

	impl Drop for Media {
		fn drop(&mut self) {
			// The feed ends with the last worker.
			drop(self.group.take());
			if let Some(feed) = self.feed.take() {
				feed.join().expect("feed thread");
			}
		}
	}

	#[bench(args = flows(), setup = Media::new, items = |case: Flows| case.flows)]
	fn media(media: &mut Media) {
		for peer in &media.peers {
			peer.send(&RTP).expect("send");
		}
		let mut buf = [0; 1500];
		for peer in &media.peers {
			assert_eq!(peer.recv(&mut buf).expect("an answer"), RTP.len());
		}
	}

	/// What each session sends per iteration, as a keyframe does.
	const BURST: usize = 32;

	fn bursts() -> impl Iterator<Item = Flows> {
		[16, 128, 512]
			.into_iter()
			.flat_map(|flows| WORKERS.map(|workers| Flows { flows, workers }))
	}

	struct Burst {
		runtime: Runtime,
		webrtc: Arc<WebRtc>,
		peers: Vec<SocketAddr>,
		/// Unread, so the kernel drops what does not fit and only the workers pace the senders.
		_sinks: Vec<UdpSocket>,
		_group: EchoGroup,
	}

	impl Burst {
		fn new(case: Flows) -> Self {
			let demux = Demux::default();
			let webrtc = Arc::new(demux.webrtc());
			let group = EchoGroup::new("127.0.0.1:0", case.workers, Some(&demux));
			let sinks: Vec<_> = (0..case.flows)
				.map(|_| UdpSocket::bind("127.0.0.1:0").expect("bind"))
				.collect();
			Self {
				runtime: runtime(4),
				webrtc,
				peers: sinks.iter().map(|sink| sink.local_addr().expect("addr")).collect(),
				_sinks: sinks,
				_group: group,
			}
		}
	}

	#[bench(args = bursts(), setup = Burst::new, items = |case: Flows| case.flows * BURST)]
	fn burst(burst: &mut Burst) {
		let sessions = burst.peers.iter().map(|&destination| {
			let webrtc = burst.webrtc.clone();
			burst.runtime.spawn(async move {
				for _ in 0..BURST {
					let transmit = Transmit {
						destination,
						ecn: None,
						contents: &RTP,
						segment_size: None,
						src_ip: None,
					};
					webrtc.send(&transmit).await.expect("send");
				}
			})
		});
		let sessions: Vec<_> = sessions.collect();
		for session in burst.runtime.block_on(join_all(sessions)) {
			session.expect("session");
		}
	}

	/// Named `sessions_<n>/workers_<n>/<port>`.
	#[derive(Clone, Copy)]
	struct Sessions {
		sessions: usize,
		workers: u16,
		split: bool,
	}

	impl fmt::Display for Sessions {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			let port = if self.split { "split" } else { "quic-only" };
			write!(f, "sessions_{}/workers_{}/{port}", self.sessions, self.workers)
		}
	}

	fn sessions() -> impl Iterator<Item = Sessions> {
		[1, 16].into_iter().flat_map(|sessions| {
			WORKERS.into_iter().flat_map(move |workers| {
				[false, true].map(|split| Sessions {
					sessions,
					workers,
					split,
				})
			})
		})
	}

	struct Quic {
		// Declared first, so the sessions end before their workers.
		sessions: Vec<Connection>,
		runtime: Runtime,
		_group: EchoGroup,
		/// Claims the split traffic, as a serving gateway does.
		_webrtc: WebRtc,
	}

	impl Quic {
		fn new(case: Sessions) -> Self {
			let _ = rind_rustls::default_provider().install_default();
			let demux = Demux::default();
			let webrtc = demux.webrtc();
			let group = EchoGroup::new("127.0.0.1:0", case.workers, case.split.then_some(&demux));
			let runtime = runtime(4);
			let sessions = runtime.block_on(join_all((0..case.sessions).map(|_| echo_client(group.addr))));
			Self {
				sessions,
				runtime,
				_group: group,
				_webrtc: webrtc,
			}
		}
	}

	#[bench(args = sessions(), setup = Quic::new, bytes = |case: Sessions| case.sessions * STREAM)]
	fn quic(quic: &mut Quic) {
		let payload = [0x5a; STREAM];
		quic.runtime
			.block_on(join_all(quic.sessions.iter().map(|conn| echoed(conn, &payload))));
	}
}

#[cfg(uring)]
fn main() {
	swole::main();
}

#[cfg(not(uring))]
fn main() {}
