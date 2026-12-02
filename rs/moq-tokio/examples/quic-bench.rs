//! A raw QUIC sender and receiver on [`moq_tokio::quic::driver`], benchmarked against Linux's
//! in-kernel QUIC.
//!
//! The client sends frames on unidirectional streams and the server records when each one
//! arrives in full. `bench/kernel-quic/README.md` defines the flags, the wire format, and the
//! CSVs, which the kernel implementation shares so one runner drives both:
//!
//! ```text
//! quic-bench server --listen [::]:4443 --cert cert.pem --key key.pem --cc bbr3 --out server.csv
//! quic-bench client --connect [::1]:4443 --ca cert.pem --cc bbr3 --out client.csv --duration 10 \
//!     --fps 30 --bitrate 4000000 --gop 30 --keyframe-ratio 8 --priority newest
//! ```
//!
//! Linux only: both ends stamp frames with `CLOCK_MONOTONIC`, which they share inside one host.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
	bench::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
	eprintln!("quic-bench runs only on Linux: it stamps frames with CLOCK_MONOTONIC");
	std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod bench {
	use std::{
		collections::VecDeque,
		fs::File,
		io::{BufWriter, Write},
		net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
		num::NonZeroU64,
		path::{Path, PathBuf},
		process::ExitCode,
		str::FromStr,
		sync::Arc,
		time::Duration,
	};

	use anyhow::{Context, bail, ensure};
	use bytes::Bytes;
	use moq_tokio::quic::driver::{
		VarInt, client,
		connection::Connection,
		endpoint::{self, Endpoint},
		recv, send, server, transport,
	};
	use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject};
	use tokio::{
		sync::{mpsc, oneshot},
		task::JoinSet,
	};

	const ALPN: &[u8] = b"kq-bench";
	/// Bytes of the header that starts every frame.
	const HEADER: usize = 32;
	/// How long the client waits after its last capture for every stream to finish or reset.
	const DRAIN: Duration = Duration::from_secs(5);
	/// The code an abandoned group's stream is reset with.
	const RESET: VarInt = VarInt::from_u32(1);
	const NANOS: u64 = 1_000_000_000;

	#[derive(usage_rs::Cli, Clone)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(name = "quic-bench")]
	struct Cli {
		#[usage(subcommand)]
		command: Command,
	}

	#[derive(usage_rs::Subcommands, Clone)]
	enum Command {
		/// Accept one connection and record every frame it delivers.
		Server(ServerArgs),
		/// Connect and send frames for `--duration`.
		Client(ClientArgs),
	}

	#[derive(usage_rs::Args, Clone)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	struct ServerArgs {
		/// The UDP address to listen on.
		#[usage(long)]
		listen: SocketAddr,
		/// The certificate chain to serve, as PEM.
		#[usage(long)]
		cert: PathBuf,
		/// The certificate's private key, as PEM.
		#[usage(long)]
		key: PathBuf,
		/// The congestion controller: `cubic` or `bbr3`.
		#[usage(long)]
		cc: Cc,
		/// Where to write one row per frame received.
		#[usage(long)]
		out: PathBuf,
	}

	#[derive(usage_rs::Args, Clone)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	struct ClientArgs {
		/// The server's UDP address.
		#[usage(long)]
		connect: SocketAddr,
		/// The certificate to trust, as PEM: the server's self-signed certificate or its root.
		#[usage(long)]
		ca: PathBuf,
		/// The congestion controller: `cubic` or `bbr3`.
		#[usage(long)]
		cc: Cc,
		/// Where to write one row per frame captured.
		#[usage(long)]
		out: PathBuf,
		/// How long to capture frames, in seconds.
		#[usage(long)]
		duration: Seconds,
		/// Write `--frame-size` frames back to back on one stream instead of media.
		#[usage(long)]
		bulk: bool,
		/// The size of each bulk frame in bytes, header included.
		#[usage(long)]
		frame_size: Option<u32>,
		/// Media frames per second.
		#[usage(long)]
		fps: Option<u32>,
		/// The average media bitrate, in bits per second.
		#[usage(long)]
		bitrate: Option<u64>,
		/// Frames per group, each group on its own stream.
		#[usage(long)]
		gop: Option<u32>,
		/// How many times larger a group's first frame is than the others.
		#[usage(long)]
		keyframe_ratio: Option<f64>,
		/// `newest` sends newer groups first; `equal` shares bandwidth between them.
		#[usage(long, default = "equal")]
		priority: Priority,
		/// Reset older unfinished groups whose first frame is this many milliseconds older than a
		/// new group's. `0` never resets.
		#[usage(long, default = "0")]
		reset_after: Millis,
	}

	/// The congestion controllers kuic offers.
	#[derive(Clone, Copy, Debug)]
	enum Cc {
		Cubic,
		Bbr3,
	}

	impl FromStr for Cc {
		type Err = anyhow::Error;

		fn from_str(s: &str) -> anyhow::Result<Self> {
			match s {
				"cubic" => Ok(Self::Cubic),
				"bbr3" => Ok(Self::Bbr3),
				"reno" => bail!("kuic has no reno; use cubic or bbr3"),
				_ => bail!("unknown congestion control {s:?}; use cubic or bbr3"),
			}
		}
	}

	#[derive(Clone, Copy, Debug)]
	enum Priority {
		Newest,
		Equal,
	}

	impl FromStr for Priority {
		type Err = anyhow::Error;

		fn from_str(s: &str) -> anyhow::Result<Self> {
			match s {
				"newest" => Ok(Self::Newest),
				"equal" => Ok(Self::Equal),
				_ => bail!("unknown priority {s:?}; use newest or equal"),
			}
		}
	}

	/// A positive duration given in (possibly fractional) seconds.
	#[derive(Clone, Copy, Debug)]
	struct Seconds(Duration);

	impl FromStr for Seconds {
		type Err = anyhow::Error;

		fn from_str(s: &str) -> anyhow::Result<Self> {
			let duration = Duration::try_from_secs_f64(s.parse()?)?;
			ensure!(!duration.is_zero(), "must be more than 0 seconds");
			Ok(Self(duration))
		}
	}

	/// A duration given in whole milliseconds, where `0` means never.
	#[derive(Clone, Copy, Debug)]
	struct Millis(Option<Duration>);

	impl FromStr for Millis {
		type Err = anyhow::Error;

		fn from_str(s: &str) -> anyhow::Result<Self> {
			let ms: u64 = s.parse()?;
			Ok(Self((ms > 0).then(|| Duration::from_millis(ms))))
		}
	}

	/// What the client sends.
	enum Mode {
		Bulk { frame_size: u32 },
		Media(Media),
	}

	#[derive(Clone, Copy)]
	struct Media {
		fps: u32,
		gop: u32,
		/// The size of a group's first frame.
		keyframe: u32,
		/// The size of every other frame.
		delta: u32,
		priority: Priority,
		reset_after: Option<Duration>,
	}

	impl ClientArgs {
		fn mode(&self) -> anyhow::Result<Mode> {
			let media = [
				self.fps.is_some(),
				self.bitrate.is_some(),
				self.gop.is_some(),
				self.keyframe_ratio.is_some(),
			];
			if self.bulk {
				ensure!(
					!media.contains(&true),
					"--bulk takes --frame-size, not --fps, --bitrate, --gop, or --keyframe-ratio"
				);
				let frame_size = self.frame_size.context("--bulk needs --frame-size")?;
				ensure!(frame_size as usize >= HEADER, "--frame-size must be at least {HEADER}");
				return Ok(Mode::Bulk { frame_size });
			}
			ensure!(self.frame_size.is_none(), "--frame-size needs --bulk");
			let (Some(fps), Some(bitrate), Some(gop), Some(ratio)) =
				(self.fps, self.bitrate, self.gop, self.keyframe_ratio)
			else {
				bail!("media needs --fps, --bitrate, --gop, and --keyframe-ratio; or pass --bulk");
			};
			ensure!(fps > 0, "--fps must be positive");
			ensure!(gop > 0, "--gop must be positive");
			ensure!(ratio.is_finite() && ratio > 0.0, "--keyframe-ratio must be positive");

			// Keep the average: (keyframe + (gop - 1) * delta) / gop = bitrate / 8 / fps.
			let average = bitrate as f64 / 8.0 / f64::from(fps);
			let delta = average * f64::from(gop) / (ratio + f64::from(gop) - 1.0);
			let size = |bytes: f64| -> anyhow::Result<u32> {
				let bytes = bytes.round();
				ensure!(
					bytes >= HEADER as f64 && bytes <= f64::from(u32::MAX),
					"a {bytes}-byte frame doesn't fit between the {HEADER}-byte header and 4 GiB"
				);
				Ok(bytes as u32)
			};
			Ok(Mode::Media(Media {
				fps,
				gop,
				keyframe: size(delta * ratio)?,
				delta: size(delta)?,
				priority: self.priority,
				reset_after: self.reset_after.0,
			}))
		}
	}

	/// One frame's header, and a client CSV row.
	#[derive(Clone, Copy, Debug)]
	struct Frame {
		group: u64,
		frame: u64,
		/// Total bytes, header included.
		size: u32,
		capture_ns: u64,
	}

	impl Frame {
		fn encode(&self) -> [u8; HEADER] {
			let mut header = [0; HEADER];
			header[0..4].copy_from_slice(&self.size.to_le_bytes());
			// Bytes 4..8 are reserved and zero.
			header[8..16].copy_from_slice(&self.group.to_le_bytes());
			header[16..24].copy_from_slice(&self.frame.to_le_bytes());
			header[24..32].copy_from_slice(&self.capture_ns.to_le_bytes());
			header
		}

		fn decode(header: &[u8; HEADER]) -> Self {
			let u64_at = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().expect("8 bytes"));
			Self {
				size: u32::from_le_bytes(header[0..4].try_into().expect("4 bytes")),
				group: u64_at(8),
				frame: u64_at(16),
				capture_ns: u64_at(24),
			}
		}
	}

	/// A server CSV row.
	struct Received {
		frame: Frame,
		recv_ns: u64,
	}

	/// `CLOCK_MONOTONIC` in nanoseconds, the clock both ends share.
	fn now_ns() -> u64 {
		let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
		// SAFETY: `ts` is a valid timespec for the call to write.
		let ret = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
		assert_eq!(ret, 0, "clock_gettime(CLOCK_MONOTONIC)");
		ts.tv_sec as u64 * NANOS + ts.tv_nsec as u64
	}

	/// Block the thread until `CLOCK_MONOTONIC` reaches `deadline_ns`.
	fn sleep_until_ns(deadline_ns: u64) {
		let ts = libc::timespec {
			tv_sec: (deadline_ns / NANOS) as libc::time_t,
			tv_nsec: (deadline_ns % NANOS) as libc::c_long,
		};
		loop {
			// SAFETY: `ts` is a valid timespec, and TIMER_ABSTIME never writes the remainder.
			let ret =
				unsafe { libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, std::ptr::null_mut()) };
			match ret {
				0 => return,
				libc::EINTR => continue,
				err => panic!("clock_nanosleep: {}", std::io::Error::from_raw_os_error(err)),
			}
		}
	}

	/// The same flow control on both ends, as the spec requires of every stack.
	fn transport(cc: Cc) -> transport::Config {
		let mut config = transport::Config::default();
		config.limits.max_streams = NonZeroU64::new(1000);
		config.limits.stream_receive_window = NonZeroU64::new(16 << 20);
		config.limits.receive_window = NonZeroU64::new(64 << 20);
		config.congestion = match cc {
			Cc::Cubic => Arc::new(kongest::cubic::Config::default()),
			Cc::Bbr3 => Arc::new(kongest::bbr3::Config::default()),
		};
		config
	}

	pub fn main() -> ExitCode {
		tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
			.with_writer(std::io::stderr)
			.init();

		let cli = Cli::parse();
		let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
		let result = match cli.command {
			Command::Server(args) => runtime.block_on(serve(args)),
			Command::Client(args) => runtime.block_on(run_client(args)),
		};
		match result {
			Ok(()) => ExitCode::SUCCESS,
			Err(err) => {
				eprintln!("quic-bench: {err:#}");
				ExitCode::FAILURE
			}
		}
	}

	async fn serve(args: ServerArgs) -> anyhow::Result<()> {
		let chain = CertificateDer::pem_file_iter(&args.cert)
			.with_context(|| format!("open {}", args.cert.display()))?
			.collect::<Result<Vec<_>, _>>()
			.with_context(|| format!("parse {}", args.cert.display()))?;
		let key = PrivateKeyDer::from_pem_file(&args.key).with_context(|| format!("parse {}", args.key.display()))?;
		let mut tls = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_protocol_versions(&[&rustls::version::TLS13])?
			.with_no_client_auth()
			.with_single_cert(chain, key)?;
		tls.alpn_protocols = vec![ALPN.to_vec()];
		let mut config = server::Config::new(Arc::new(tls));
		config.transport = transport(args.cc);

		let socket = UdpSocket::bind(args.listen).with_context(|| format!("bind {}", args.listen))?;
		let endpoint = Endpoint::new(endpoint::Config::default().with_server(config), socket)?;
		let incoming = endpoint.accept().await.context("endpoint closed")?;
		let conn = incoming.accept()?.await.context("handshake")?;

		let mut readers = JoinSet::new();
		let mut streams = 0;
		// The client closing the connection ends the run.
		let reason = loop {
			match conn.accept_uni().await {
				Ok(stream) => readers.spawn(read_frames(stream)),
				Err(err) => break err,
			};
			streams += 1;
		};
		let mut rows = Vec::new();
		let mut cut = 0;
		while let Some(reader) = readers.join_next().await {
			let (received, result) = reader?;
			rows.extend(received);
			if let Err(err) = result {
				tracing::debug!("stream ended early: {err:#}");
				cut += 1;
			}
		}
		rows.sort_by_key(|row| row.recv_ns);

		write_csv(
			&args.out,
			"group,frame,size,capture_ns,recv_ns",
			rows.iter().map(|row| {
				let f = &row.frame;
				format!("{},{},{},{},{}", f.group, f.frame, f.size, f.capture_ns, row.recv_ns)
			}),
		)?;
		summarize_server(&rows, cut, streams, &reason);
		Ok(())
	}

	/// Read every frame on `stream`, stamping each when its last byte is read.
	///
	/// Returns the frames read in full, and how the stream ended: an error for a reset, a frame
	/// cut short, or the connection closing first.
	async fn read_frames(mut stream: recv::Stream) -> (Vec<Received>, anyhow::Result<()>) {
		let mut rows = Vec::new();
		let result = async {
			let mut header = [0; HEADER];
			loop {
				let mut filled = 0;
				while filled < HEADER {
					let mut rest = &mut header[filled..];
					match stream.read(&mut rest).await? {
						Some(n) => filled += n,
						None if filled == 0 => return Ok(()),
						None => bail!("stream finished inside a frame header"),
					}
				}
				let frame = Frame::decode(&header);
				ensure!(
					frame.size as usize >= HEADER,
					"a {}-byte frame is shorter than its header",
					frame.size
				);
				// The filler is discarded as it arrives, so a frame's size bounds nothing held.
				let mut rest = frame.size as usize - HEADER;
				while rest > 0 {
					let chunk = stream
						.read_chunk(rest)
						.await?
						.context("stream finished inside a frame")?;
					rest -= chunk.len();
				}
				rows.push(Received {
					frame,
					recv_ns: now_ns(),
				});
			}
		}
		.await;
		(rows, result)
	}

	async fn run_client(args: ClientArgs) -> anyhow::Result<()> {
		let mode = args.mode()?;
		let (tls, server_name) = client_tls(&args.ca)?;
		let mut config = client::Config::new(Arc::new(tls));
		config.transport = transport(args.cc);

		let local: SocketAddr = match args.connect {
			SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
			SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
		};
		let endpoint = Endpoint::new(endpoint::Config::default(), UdpSocket::bind(local)?)?;
		let conn = endpoint
			.connect(&config, args.connect, &server_name)?
			.await
			.with_context(|| format!("connect to {}", args.connect))?;

		let start = now_ns();
		let sent = match mode {
			Mode::Bulk { frame_size } => bulk(&conn, frame_size, args.duration.0).await,
			Mode::Media(media) => send_media(&conn, media, args.duration.0).await,
		};
		// Closes with NO_ERROR and waits for the close to go out.
		endpoint.close(VarInt::from_u32(0), "").await;
		let sent = sent?;

		write_csv(
			&args.out,
			"group,frame,size,capture_ns",
			sent.frames
				.iter()
				.map(|f| format!("{},{},{},{}", f.group, f.frame, f.size, f.capture_ns)),
		)?;
		let bytes: u64 = sent.frames.iter().map(|f| u64::from(f.size)).sum();
		let elapsed = (now_ns() - start) as f64 / NANOS as f64;
		eprintln!(
			"client: captured {} frames ({:.1} MB) in {} groups over {elapsed:.2}s; reset {} streams, {} unfinished after the {}s drain",
			sent.frames.len(),
			bytes as f64 / 1e6,
			sent.frames.last().map_or(0, |f| f.group + 1),
			sent.resets,
			sent.unfinished,
			DRAIN.as_secs(),
		);
		Ok(())
	}

	/// What a client run captured and how its streams ended.
	struct Sent {
		frames: Vec<Frame>,
		/// Streams reset for falling behind.
		resets: usize,
		/// Streams still unacknowledged when the drain ran out.
		unfinished: usize,
	}

	/// Write `frame_size` frames back to back on one stream for `duration`.
	async fn bulk(conn: &Connection, frame_size: u32, duration: Duration) -> anyhow::Result<Sent> {
		let filler = Bytes::from(vec![0; frame_size as usize - HEADER]);
		let mut stream = conn.open_uni(send::Options::default()).await?;
		let end = now_ns() + duration.as_nanos() as u64;
		let mut frames = Vec::new();
		for index in 0.. {
			let capture_ns = now_ns();
			if capture_ns >= end {
				break;
			}
			let frame = Frame {
				group: 0,
				frame: index,
				size: frame_size,
				capture_ns,
			};
			frames.push(frame);
			write_frame(&mut stream, &frame, &filler).await?;
		}
		let finished = stream.finish();
		let unfinished = match kio::clock::timeout(DRAIN, finished).await {
			Ok(stopped) => {
				ensure!(stopped?.is_none(), "the server stopped the stream");
				0
			}
			Err(_) => 1,
		};
		Ok(Sent {
			frames,
			resets: 0,
			unfinished,
		})
	}

	/// Capture media frames on schedule for `duration`, one stream per group.
	async fn send_media(conn: &Connection, media: Media, duration: Duration) -> anyhow::Result<Sent> {
		let runtime = tokio::runtime::Handle::current();
		let conn = conn.clone();
		// A thread of its own, so capture keeps its schedule however busy the runtime is.
		let (frames, mut writers, resets) =
			tokio::task::spawn_blocking(move || capture(&runtime, &conn, media, duration)).await?;

		let drain = kio::clock::timeout(DRAIN, async {
			while let Some(writer) = writers.join_next().await {
				writer??;
			}
			anyhow::Ok(())
		});
		let unfinished = match drain.await {
			Ok(result) => {
				result?;
				0
			}
			Err(_) => writers.len(),
		};
		Ok(Sent {
			frames,
			resets,
			unfinished,
		})
	}

	/// A group a newer one may still reset.
	struct Open {
		first_ns: u64,
		reset: oneshot::Sender<()>,
	}

	/// Generate frames at their scheduled times, handing each group's to its own writer task.
	///
	/// Returns every frame captured, the writers, and how many streams were reset.
	fn capture(
		runtime: &tokio::runtime::Handle,
		conn: &Connection,
		media: Media,
		duration: Duration,
	) -> (Vec<Frame>, JoinSet<anyhow::Result<()>>, usize) {
		let filler = Bytes::from(vec![0; media.keyframe.max(media.delta) as usize - HEADER]);
		let count = (duration.as_secs_f64() * f64::from(media.fps)).round() as u64;
		let mut frames = Vec::with_capacity(count as usize);
		let mut writers = JoinSet::new();
		let mut open: VecDeque<Open> = VecDeque::new();
		let mut current: Option<mpsc::UnboundedSender<Frame>> = None;
		let mut resets = 0;

		let start = now_ns();
		for index in 0..count {
			let capture_ns = start + index * NANOS / u64::from(media.fps);
			sleep_until_ns(capture_ns);

			let group = index / u64::from(media.gop);
			let frame = index % u64::from(media.gop);
			let frame = Frame {
				group,
				frame,
				size: if frame == 0 { media.keyframe } else { media.delta },
				capture_ns,
			};
			frames.push(frame);

			if frame.frame == 0 {
				if let Some(limit) = media.reset_after {
					// Groups start in order, so the stale ones are at the front.
					while open
						.front()
						.is_some_and(|old| capture_ns - old.first_ns > limit.as_nanos() as u64)
					{
						let old = open.pop_front().expect("checked");
						// Fails only once the writer is done: its stream finished, or failed.
						if old.reset.send(()).is_ok() {
							resets += 1;
						}
					}
				}
				let priority = match media.priority {
					Priority::Newest => group as i64,
					Priority::Equal => 0,
				};
				let (tx, rx) = mpsc::unbounded_channel();
				let (reset, reset_rx) = oneshot::channel();
				writers.spawn_on(
					write_group(conn.clone(), priority, rx, reset_rx, filler.clone()),
					runtime,
				);
				// Replacing the previous group's sender lets its writer finish the stream.
				current = Some(tx);
				if media.reset_after.is_some() {
					open.push_back(Open {
						first_ns: capture_ns,
						reset,
					});
				}
			}
			// A writer gone after a reset or failure drops the rest of its group.
			let _ = current.as_ref().expect("opened at frame 0").send(frame);
		}
		(frames, writers, resets)
	}

	/// Send one group's frames on its own stream, then wait for the server to acknowledge all
	/// of them, unless `reset` fires first.
	async fn write_group(
		conn: Connection,
		priority: i64,
		mut frames: mpsc::UnboundedReceiver<Frame>,
		reset: oneshot::Receiver<()>,
		filler: Bytes,
	) -> anyhow::Result<()> {
		// A dropped sender means the group can no longer be reset.
		let reset = async {
			if reset.await.is_err() {
				std::future::pending::<()>().await;
			}
		};
		tokio::pin!(reset);

		let options = send::Options { group: None, priority };
		let mut stream = tokio::select! {
			stream = conn.open_uni(options) => stream?,
			() = &mut reset => return Ok(()),
		};
		loop {
			let frame = tokio::select! {
				frame = frames.recv() => frame,
				() = &mut reset => {
					stream.reset(RESET);
					return Ok(());
				}
			};
			let Some(frame) = frame else { break };
			tokio::select! {
				written = write_frame(&mut stream, &frame, &filler) => written?,
				() = &mut reset => {
					stream.reset(RESET);
					return Ok(());
				}
			}
		}

		let finished = stream.finish();
		tokio::select! {
			stopped = finished.closed() => ensure!(stopped?.is_none(), "the server stopped a group's stream"),
			() = &mut reset => finished.reset(RESET),
		}
		Ok(())
	}

	async fn write_frame(stream: &mut send::Stream, frame: &Frame, filler: &Bytes) -> Result<(), send::Error> {
		stream.write_all(Bytes::copy_from_slice(&frame.encode())).await?;
		stream.write_all(filler.slice(..frame.size as usize - HEADER)).await
	}

	/// TLS trusting the certificates in `ca`, and the server name to dial: the first one's first
	/// DNS name, else `localhost`.
	fn client_tls(ca: &Path) -> anyhow::Result<(rustls::ClientConfig, String)> {
		let roots = CertificateDer::pem_file_iter(ca)
			.with_context(|| format!("open {}", ca.display()))?
			.collect::<Result<Vec<_>, _>>()
			.with_context(|| format!("parse {}", ca.display()))?;
		let first = roots
			.first()
			.with_context(|| format!("{} holds no certificate", ca.display()))?;
		let name = dns_name(first).unwrap_or_else(|| "localhost".to_string());

		let provider = moq_tokio::crypto::provider();
		let mut store = rustls::RootCertStore::empty();
		for root in &roots {
			store.add(root.clone())?;
		}
		let chain =
			rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider.clone()).build()?;
		let mut tls = rustls::ClientConfig::builder_with_provider(provider)
			.with_protocol_versions(&[&rustls::version::TLS13])?
			.dangerous()
			.with_custom_certificate_verifier(Arc::new(CaVerifier { roots, chain }))
			.with_no_client_auth();
		tls.alpn_protocols = vec![ALPN.to_vec()];
		Ok((tls, name))
	}

	fn dns_name(cert: &CertificateDer) -> Option<String> {
		let (_, cert) = x509_parser::parse_x509_certificate(cert).ok()?;
		let san = cert.subject_alternative_name().ok()??;
		san.value.general_names.iter().find_map(|name| match name {
			x509_parser::extensions::GeneralName::DNSName(dns) => Some((*dns).to_string()),
			_ => None,
		})
	}

	/// Trusts a server presenting one of the roots itself, or a chain to one of them.
	///
	/// webpki alone refuses the first: a self-signed certificate made by `openssl req -x509` is a
	/// CA, which it won't take as the end entity.
	#[derive(Debug)]
	struct CaVerifier {
		roots: Vec<CertificateDer<'static>>,
		chain: Arc<rustls::client::WebPkiServerVerifier>,
	}

	impl rustls::client::danger::ServerCertVerifier for CaVerifier {
		fn verify_server_cert(
			&self,
			end_entity: &CertificateDer<'_>,
			intermediates: &[CertificateDer<'_>],
			server_name: &ServerName<'_>,
			ocsp: &[u8],
			now: UnixTime,
		) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
			if self.roots.iter().any(|root| root == end_entity) {
				return Ok(rustls::client::danger::ServerCertVerified::assertion());
			}
			self.chain
				.verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
		}

		fn verify_tls12_signature(
			&self,
			message: &[u8],
			cert: &CertificateDer<'_>,
			dss: &rustls::DigitallySignedStruct,
		) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
			self.chain.verify_tls12_signature(message, cert, dss)
		}

		fn verify_tls13_signature(
			&self,
			message: &[u8],
			cert: &CertificateDer<'_>,
			dss: &rustls::DigitallySignedStruct,
		) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
			self.chain.verify_tls13_signature(message, cert, dss)
		}

		fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
			self.chain.supported_verify_schemes()
		}
	}

	fn write_csv(path: &Path, header: &str, rows: impl Iterator<Item = String>) -> anyhow::Result<()> {
		let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
		let mut out = BufWriter::new(file);
		writeln!(out, "{header}")?;
		for row in rows {
			writeln!(out, "{row}")?;
		}
		out.flush()?;
		Ok(())
	}

	fn summarize_server(rows: &[Received], cut: usize, streams: usize, reason: &impl std::fmt::Display) {
		let bytes: u64 = rows.iter().map(|row| u64::from(row.frame.size)).sum();
		let mut latency: Vec<u64> = rows
			.iter()
			.map(|row| row.recv_ns.saturating_sub(row.frame.capture_ns))
			.collect();
		latency.sort_unstable();
		let ms = |q: f64| match latency.len() {
			0 => f64::NAN,
			n => latency[((n - 1) as f64 * q).round() as usize] as f64 / 1e6,
		};
		let span = match (rows.iter().map(|r| r.frame.capture_ns).min(), rows.last()) {
			(Some(first), Some(last)) => (last.recv_ns - first) as f64 / NANOS as f64,
			_ => 0.0,
		};
		let mbps = if span > 0.0 {
			bytes as f64 * 8.0 / span / 1e6
		} else {
			0.0
		};
		eprintln!(
			"server: received {} frames ({:.1} MB) on {streams} streams, {cut} cut short; {mbps:.1} Mbit/s over {span:.2}s",
			rows.len(),
			bytes as f64 / 1e6,
		);
		eprintln!(
			"server: latency ms p50 {:.2} p90 {:.2} p99 {:.2} max {:.2}; closed: {reason}",
			ms(0.5),
			ms(0.9),
			ms(0.99),
			ms(1.0),
		);
	}
}
