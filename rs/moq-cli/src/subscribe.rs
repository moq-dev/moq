use std::time::Duration;

use anyhow::Context;
use hang::catalog::{AudioCodecKind, VideoCodecKind};
use moq_mux::catalog::{self, CatalogFormat, Stream};
use moq_mux::container::Delay;
use moq_mux::select;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// Container format written on the export (sink) side.
#[derive(Clone, Copy)]
pub enum SubscribeFormat {
	/// Fragmented MP4 (CMAF).
	Fmp4,
	/// Regular MP4, recorded to a file.
	Mp4,
	/// Matroska / WebM.
	Mkv,
	/// H.264 Annex-B elementary stream (no container).
	H264,
	/// H.265 Annex-B elementary stream (no container).
	H265,
	/// MPEG-TS (transport stream).
	Ts,
	/// FLV (Flash Video / RTMP).
	Flv,
}

/// `Usage` adapter for [`CatalogFormat`] (which is `#[non_exhaustive]` and so
/// can't derive `ValueEnum` itself).
#[derive(usage_rs::ValueEnum, Clone, Copy)]
pub enum CatalogFormatArg {
	Hang,
	Msf,
}

impl From<CatalogFormatArg> for CatalogFormat {
	fn from(format: CatalogFormatArg) -> Self {
		match format {
			CatalogFormatArg::Hang => Self::Hang,
			CatalogFormatArg::Msf => Self::Msf,
		}
	}
}

/// `Usage` adapter for [`VideoCodecKind`].
#[derive(usage_rs::ValueEnum, Clone, Copy)]
pub enum VideoCodecArg {
	H264,
	H265,
	Vp8,
	Vp9,
	Av1,
}

impl From<VideoCodecArg> for VideoCodecKind {
	fn from(value: VideoCodecArg) -> Self {
		match value {
			VideoCodecArg::H264 => Self::H264,
			VideoCodecArg::H265 => Self::H265,
			VideoCodecArg::Vp8 => Self::VP8,
			VideoCodecArg::Vp9 => Self::VP9,
			VideoCodecArg::Av1 => Self::AV1,
		}
	}
}

/// `Usage` adapter for [`AudioCodecKind`].
#[derive(usage_rs::ValueEnum, Clone, Copy)]
pub enum AudioCodecArg {
	Aac,
	Opus,
	Pcm,
}

impl From<AudioCodecArg> for AudioCodecKind {
	fn from(value: AudioCodecArg) -> Self {
		match value {
			AudioCodecArg::Aac => Self::AAC,
			AudioCodecArg::Opus => Self::Opus,
			AudioCodecArg::Pcm => Self::Pcm,
		}
	}
}

/// Whether to select renditions of a medium.
#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Keep renditions matching the name and codec filters.
	On,
	/// Select no rendition of this medium.
	Off,
}

/// Rendition selection flags for the stdout container sinks that honor them and
/// native playback. With no flags set, every rendition is kept.
#[derive(usage_rs::Args, Clone, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct SelectArgs {
	/// Pick the video rendition with this exact name.
	#[usage(long)]
	pub video_name: Option<String>,

	/// Keep only video renditions whose codec family matches.
	#[usage(long, value_enum)]
	pub video_codec: Option<VideoCodecArg>,

	/// Select video (on by default); off leaves audio only and opens no playback window.
	#[usage(long, value_enum)]
	pub video: Option<Mode>,

	/// Pick the audio rendition with this exact name.
	#[usage(long)]
	pub audio_name: Option<String>,

	/// Keep only audio renditions whose codec family matches.
	#[usage(long, value_enum)]
	pub audio_codec: Option<AudioCodecArg>,

	/// Select audio (on by default); off leaves video only.
	#[usage(long, value_enum)]
	pub audio: Option<Mode>,
}

impl SelectArgs {
	/// Refuse contradictory filters and a selection with both media disabled.
	pub(crate) fn validate(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.video != Some(Mode::Off) || self.audio != Some(Mode::Off),
			"--video off and --audio off select no renditions"
		);
		anyhow::ensure!(
			self.video != Some(Mode::Off) || (self.video_name.is_none() && self.video_codec.is_none()),
			"--video off conflicts with --video-name and --video-codec"
		);
		anyhow::ensure!(
			self.audio != Some(Mode::Off) || (self.audio_name.is_none() && self.audio_codec.is_none()),
			"--audio off conflicts with --audio-name and --audio-codec"
		);
		Ok(())
	}

	/// Build the rendition selection shared by stdout exports and native playback.
	///
	/// `force` takes the place of `--video-codec`, for a sink whose format implies
	/// one. Pass `None` to use the flag as given.
	pub(crate) fn selection(&self, force: Option<VideoCodecKind>) -> select::Broadcast {
		let mut selection = select::Broadcast::default();

		if self.video != Some(Mode::Off) {
			let mut video = select::Video::default();
			if let Some(name) = &self.video_name {
				video = video.name(name);
			}
			if let Some(codec) = force.or_else(|| self.video_codec.map(Into::into)) {
				video = video.codec(codec);
			}
			selection = selection.video(video);
		}

		if self.audio != Some(Mode::Off) {
			let mut audio = select::Audio::default();
			if let Some(name) = &self.audio_name {
				audio = audio.name(name);
			}
			if let Some(codec) = self.audio_codec {
				audio = audio.codec(codec.into());
			}
			selection = selection.audio(audio);
		}

		selection
	}

	/// The first selection flag passed, to name it when a sink can't honor it.
	pub(crate) fn flag(&self) -> Option<&'static str> {
		[
			(self.video_name.is_some(), "--video-name"),
			(self.video_codec.is_some(), "--video-codec"),
			(self.video.is_some(), "--video"),
			(self.audio.is_some(), "--audio"),
		]
		.into_iter()
		.find_map(|(given, flag)| given.then_some(flag))
		.or_else(|| self.audio_flag())
	}

	/// The first flag passed that selects an audio rendition, for a sink with no audio.
	pub(crate) fn audio_flag(&self) -> Option<&'static str> {
		[
			(self.audio == Some(Mode::On), "--audio"),
			(self.audio_name.is_some(), "--audio-name"),
			(self.audio_codec.is_some(), "--audio-codec"),
		]
		.into_iter()
		.find_map(|(given, flag)| given.then_some(flag))
	}
}

/// The resolved container export settings (built from the `export` flags + format).
#[derive(Clone)]
pub struct SubscribeArgs {
	/// The format to write.
	pub format: SubscribeFormat,

	/// How far playback may drift from the live edge before skipping groups. TS also runs
	/// this far behind the source (`--delay`).
	pub max_delay: Duration,

	/// How long to wait for the broadcast, or with `stitch` a replacement, to come back after
	/// it ends (TS only).
	pub follow: Duration,

	/// Follow another publisher identity replacing the broadcast, as a program switch (TS only).
	pub stitch: bool,

	/// Cap the output duration: publisher groups by default for fMP4, video GOPs for MKV.
	pub fragment_duration: Option<Duration>,

	/// Pad MPEG-TS output with null packets to this rate, in bits per second,
	/// overriding the catalog's recorded multiplex rate.
	pub mux_rate: Option<u64>,

	/// Write the passthrough track back out instead of muxing the media (TS only).
	pub passthrough: bool,

	/// Send the passthrough track as RTP instead of writing it to stdout (TS only).
	pub rtp: Option<RtpArgs>,

	/// The file to record to (MP4 only); the other formats write to stdout.
	pub output: Option<std::path::PathBuf>,

	/// Catalog format for track discovery (default: detect from the broadcast suffix).
	pub catalog: Option<CatalogFormatArg>,

	/// Rendition selection (name / codec) applied before export.
	pub select: SelectArgs,
}

impl SubscribeArgs {
	/// Resolve the catalog format, falling back to detection from the broadcast
	/// name suffix and then to the default.
	pub fn catalog_format(&self, broadcast: &str) -> CatalogFormat {
		self.catalog
			.map(Into::into)
			.or_else(|| CatalogFormat::detect(broadcast))
			.unwrap_or_default()
	}

	/// Codec implied by the output format. The `h264` / `h265` sinks each force
	/// a single codec family; container formats leave it open.
	fn format_codec(&self) -> Option<VideoCodecKind> {
		match self.format {
			SubscribeFormat::H264 => Some(VideoCodecKind::H264),
			SubscribeFormat::H265 => Some(VideoCodecKind::H265),
			SubscribeFormat::Fmp4
			| SubscribeFormat::Mp4
			| SubscribeFormat::Mkv
			| SubscribeFormat::Ts
			| SubscribeFormat::Flv => None,
		}
	}

	/// Build the rendition selection from the flags, plus any codec forced by
	/// the output format (the `h264` sink implies `codec = H264`).
	///
	/// Errors if `--video-codec` contradicts the format-implied codec, failing
	/// fast in the CLI rather than later in the exporter.
	fn selection(&self) -> anyhow::Result<select::Broadcast> {
		let user_codec = self.select.video_codec.map(VideoCodecKind::from);
		let codec = match (self.format_codec(), user_codec) {
			(Some(fmt), Some(user)) if fmt != user => {
				anyhow::bail!(
					"the output format implies video codec {fmt:?}, but --video-codec {user:?} was passed; \
					 remove --video-codec or pick a matching format"
				);
			}
			(Some(fmt), _) => Some(fmt),
			(None, user) => user,
		};

		Ok(self.select.selection(codec))
	}
}

/// Exports one broadcast from the Origin in the requested format, to stdout or a recording.
pub struct Subscribe {
	source: moq_mux::Source,
	catalog: CatalogFormat,
	args: SubscribeArgs,
	/// Where a TS export sets its MPEG-TS sections, when it reports them.
	sections: Option<crate::report::Sections>,
	/// Cancelled to make a recording finish its file and return.
	finish: CancellationToken,
}

/// How a TS export ends, suggesting `--stitch` when another identity replaced its broadcast.
fn replaced(end: moq_mux::Result<()>) -> anyhow::Result<()> {
	match end {
		Err(err @ moq_mux::Error::Replaced(_)) => {
			Err(anyhow::Error::from(err).context("pass --stitch to follow a replacement as a program switch"))
		}
		end => Ok(end?),
	}
}

/// Log how a TS export's release clock keeps up with the source.
fn log_release(release: &moq_mux::container::ts::stats::Release, message: &'static str) {
	tracing::info!(
		dropped = release.dropped,
		trimmed = release.trimmed,
		gaps = release.gaps,
		margin_ms = ?release.margin,
		offset_ms = ?release.offset,
		drift_ppm = ?release.drift,
		out_of_tolerance = release.out_of_tolerance,
		"{message}"
	);
}

/// Where and how `export ts --passthrough --rtp` sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpArgs {
	/// `udp://HOST:PORT`.
	pub destination: String,
	/// The multiplex's exact rate, in bits per second.
	pub rate: u64,
	/// The SSRC, by default a hash of the broadcast's name.
	pub ssrc: Option<u32>,
}

/// The `HOST:PORT` of an `--rtp` destination, `udp://HOST:PORT` with a port other than 0.
pub fn rtp_destination(url: &str) -> anyhow::Result<&str> {
	let address = url
		.strip_prefix("udp://")
		.filter(|address| {
			address
				.rsplit_once(':')
				.is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port != 0))
		})
		.with_context(|| format!("--rtp takes udp://HOST:PORT with a port other than 0, not `{url}`"))?;
	Ok(address)
}

/// `--rtp`'s datagrams, each sent [`HOLD`](moq_mux::container::ts::rtp::HOLD) after the release
/// of its last packet.
struct RtpSender {
	socket: std::net::UdpSocket,
	packetizer: moq_mux::container::ts::rtp::Packetizer,
	queue: std::collections::VecDeque<moq_mux::container::ts::rtp::Datagram>,
	unsent: Unsent,
	/// The packetizer's withheld packets and anchorings, as last logged.
	reported: (u64, u64),
}

impl RtpSender {
	async fn open(args: &RtpArgs) -> anyhow::Result<Self> {
		let address = rtp_destination(&args.destination)?;
		let addr = tokio::net::lookup_host(address)
			.await
			.ok()
			.and_then(|mut addrs| addrs.next())
			.with_context(|| format!("--rtp could not resolve `{address}`"))?;
		let socket = rtp_socket(addr).with_context(|| format!("could not open a UDP socket to {addr}"))?;
		let ssrc = args.ssrc.context("--rtp has no SSRC")?;
		let packetizer = moq_mux::container::ts::rtp::Packetizer::new(args.rate, ssrc)?;
		Ok(Self {
			socket,
			packetizer,
			queue: Default::default(),
			unsent: Unsent::default(),
			reported: (0, 0),
		})
	}

	/// Take a run the release wrote now. Before the PCR PID is known nothing can be placed.
	fn push(&mut self, run: &[u8], pcr_pid: Option<u16>) -> moq_mux::Result<()> {
		let Some(pid) = pcr_pid else {
			return Ok(());
		};
		self.packetizer.push(run, pid, kio::clock::now(), kio::clock::wall())?;
		self.queue.extend(std::iter::from_fn(|| self.packetizer.pop()));
		Ok(())
	}

	/// When the next datagram is due.
	fn due(&self) -> Option<kio::clock::Instant> {
		let datagram = self.queue.front()?;
		Some(datagram.released.saturating_add(moq_mux::container::ts::rtp::HOLD))
	}

	/// Send every datagram due by now.
	fn send_due(&mut self) {
		let now = kio::clock::now();
		while self.due().is_some_and(|due| due <= now) {
			let datagram = self.queue.pop_front().expect("a datagram is due");
			self.unsent.send(|| self.socket.send(&datagram.payload));
		}
	}

	/// Send what is queued, each when it is due, as the source ends.
	async fn finish(&mut self) {
		while let Some(due) = self.due() {
			kio::clock::sleep_until(due).await;
			self.send_due();
		}
	}

	/// Log the datagrams lost to the socket, and the packets withheld and anchorings, since
	/// the last report.
	fn report(&mut self) {
		self.unsent.report();
		let counts = (self.packetizer.withheld(), self.packetizer.anchors());
		if counts != self.reported {
			self.reported = counts;
			tracing::info!(
				withheld = counts.0,
				anchors = counts.1,
				"TS passthrough RTP placed on the PCR"
			);
		}
	}
}

/// The datagrams `--rtp` could not send since it last reported them, and why the last one could
/// not.
#[derive(Default)]
struct Unsent {
	count: u64,
	last: Option<std::io::Error>,
}

impl Unsent {
	/// Send a datagram now with `send`, or count it lost: a full send queue or a route briefly
	/// down loses that datagram, as the network would, not the stream, and the export never
	/// waits on the socket. A receiver not listening yet answers with ICMP, which a connected
	/// socket reports on its next send in place of sending it, so that send is tried once more.
	/// The retry sends, into the void until the receiver starts, and so is not counted lost.
	fn send(&mut self, mut send: impl FnMut() -> std::io::Result<usize>) {
		let refused = |result: &std::io::Result<usize>| {
			result
				.as_ref()
				.is_err_and(|err| err.kind() == std::io::ErrorKind::ConnectionRefused)
		};
		let mut result = send();
		if refused(&result) {
			result = send();
		}
		if let Err(err) = result {
			self.count += 1;
			self.last = Some(err);
		}
	}

	/// Log the datagrams lost since the last report, if any.
	fn report(&mut self) {
		if let Some(err) = self.last.take() {
			let count = std::mem::take(&mut self.count);
			tracing::warn!(count, %err, "--rtp dropped datagrams it could not send");
		}
	}
}

/// A UDP socket bound to an ephemeral port and connected to `addr`. It is nonblocking, and sent
/// on directly ([`Unsent::send`]): tokio's own readiness would refuse a send until its reactor
/// first saw the socket writable.
fn rtp_socket(addr: std::net::SocketAddr) -> std::io::Result<std::net::UdpSocket> {
	let local: std::net::SocketAddr = match addr {
		std::net::SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
		std::net::SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
	};
	let socket = std::net::UdpSocket::bind(local)?;
	socket.connect(addr)?;
	socket.set_nonblocking(true)?;
	Ok(socket)
}

impl Subscribe {
	/// Export the resolved broadcast `source` with the resolved settings; [`run`](Self::run)
	/// drives it.
	pub fn new(source: moq_mux::Source, catalog: CatalogFormat, args: SubscribeArgs) -> Self {
		Self {
			source,
			catalog,
			args,
			sections: None,
			finish: CancellationToken::new(),
		}
	}

	/// Finish a recording's file and return once `finish` is cancelled.
	pub fn with_finish(mut self, finish: CancellationToken) -> Self {
		self.finish = finish;
		self
	}

	/// The resolved broadcast, whose [`stats`](moq_mux::Source::stats) count what the export reads.
	pub fn source(&self) -> &moq_mux::Source {
		&self.source
	}

	/// Set a TS export's per-PID rows and release clock in `sections` as it samples them.
	pub fn with_sections(mut self, sections: crate::report::Sections) -> Self {
		self.sections = Some(sections);
		self
	}

	/// Build the catalog stream, narrowed by the rendition selection flags. The
	/// catalog source honors the requested format (e.g. `Msf`).
	async fn stream(&self) -> anyhow::Result<catalog::Select<catalog::Consumer>> {
		let consumer = self.source.catalog(self.catalog).await?;
		Ok(consumer.select(self.args.selection()?))
	}

	/// Write the broadcast until it ends.
	pub async fn run(self) -> anyhow::Result<()> {
		match self.args.format {
			SubscribeFormat::Fmp4 => self.run_fmp4().await,
			SubscribeFormat::Mp4 => self.run_mp4().await,
			SubscribeFormat::Mkv => self.run_mkv().await,
			SubscribeFormat::H264 => self.run_h264().await,
			SubscribeFormat::H265 => self.run_h265().await,
			SubscribeFormat::Ts => self.run_ts().await,
			SubscribeFormat::Flv => self.run_flv().await,
		}
	}

	async fn run_fmp4(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();

		// Fmp4 builds the merged init segment from the first catalog snapshot, then
		// yields moof+mdat fragments in timestamp order across tracks.
		let stream = self.stream().await?;
		// No min: an export plays nothing out, so a missing group is waited for the whole max delay.
		let mut fmp4 = moq_mux::container::fmp4::Export::new(self.source, stream)
			.with_delay(Delay::default().with_min(None).with_max(self.args.max_delay))
			.with_fragment_duration(self.args.fragment_duration);

		while let Some(chunk) = fmp4.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	/// Record a regular MP4 until the broadcast ends or `finish` is cancelled, then finish it with
	/// everything it received.
	async fn run_mp4(self) -> anyhow::Result<()> {
		let path = self.args.output.clone().context("an mp4 export records to --output")?;
		let finish = self.finish.clone();
		let stream = tokio::select! {
			stream = self.stream() => stream?,
			() = finish.cancelled() => return Ok(()),
		};
		let mut mp4 = moq_mux::container::mp4::Export::new(self.source, stream)
			.with_delay(Delay::default().with_min(None).with_max(self.args.max_delay))
			.with_fragment_duration(self.args.fragment_duration);
		let file = tokio::fs::File::create_new(&path)
			.await
			.with_context(|| format!("failed to create {}", path.display()))?
			.into_std()
			.await;
		// Held until the file closes, which `moq repair mp4` reads as a recorder still writing.
		// The OS drops it with a killed recorder, so that recording stays repairable. A file that
		// can't be locked could never be repaired safely, so it isn't recorded.
		// On Windows the lock is mandatory and also blocks other readers; a shared lock wouldn't
		// help, since it denies writes to the handle holding it too.
		if let Err(err) = file.try_lock() {
			drop(file);
			tokio::fs::remove_file(&path).await?;
			return Err(err).with_context(|| format!("failed to lock {}, so it could not be repaired", path.display()));
		}
		let mut file = tokio::fs::File::from_std(file);

		// A failed export still finishes what it recorded; a failed write leaves the file as is.
		let mut stopped = false;
		let ended = loop {
			let next = tokio::select! {
				next = mp4.next() => next,
				// Write out what was received before finishing.
				() = finish.cancelled(), if !stopped => {
					mp4.stop();
					stopped = true;
					continue;
				}
			};
			match next {
				Ok(Some(data)) => file.write_all(&data).await?,
				Ok(None) => break Ok(()),
				Err(err) => break Err(err),
			}
		};

		match mp4.finish(&[])? {
			Some(trailer) => {
				// Converting drops the error of a write still in flight, which flushing returns.
				file.flush().await?;
				let mut file = file.into_std().await;
				tokio::task::spawn_blocking(move || trailer.write(&mut file))
					.await?
					.with_context(|| format!("failed to finish {}", path.display()))?;
				tracing::info!(path = %path.display(), "recording finished");
			}
			// Nothing reached the file, so there is no recording to keep.
			None => {
				drop(file);
				tokio::fs::remove_file(&path).await?;
			}
		}
		Ok(ended?)
	}

	async fn run_mkv(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();

		// Mkv writes EBML + an unknown-size Segment header, then per-fragment
		// Cluster elements. Avc3/Hev1 sources are transcoded to avc1/hvc1
		// shape internally (synthesizing avcC/hvcC from inline parameter sets).
		let stream = self.stream().await?;
		let mut mkv = moq_mux::container::mkv::Export::new(self.source, stream)
			.with_delay(
				Delay::default()
					.with_min(self.args.max_delay)
					.with_max(self.args.max_delay),
			)
			.with_fragment_duration(self.args.fragment_duration);

		while let Some(chunk) = mkv.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn run_h264(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();

		let stream = self.stream().await?;
		let mut h264 = moq_mux::codec::h264::Export::new(self.source, stream)
			.with_delay(Delay::default().with_min(None).with_max(self.args.max_delay));

		while let Some(chunk) = h264.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn run_h265(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();

		let stream = self.stream().await?;
		let mut h265 = moq_mux::codec::h265::Export::new(self.source, stream)
			.with_delay(Delay::default().with_min(None).with_max(self.args.max_delay));

		while let Some(chunk) = h265.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn run_ts(self) -> anyhow::Result<()> {
		if self.args.passthrough {
			return self.run_ts_passthrough().await;
		}

		self.write_ts(tokio::io::stdout()).await
	}

	/// Write the selected TS media to a writer after resolving its route.
	pub(super) async fn write_ts(self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		// TS emits PAT/PMT then a continuous PES stream (re-emitting PAT/PMT at
		// keyframes for tune-in). Annex-B sources (no description) pass through;
		// length-prefixed ones are rewritten to Annex-B; AAC
		// is re-framed as ADTS. `fragment_duration` does not apply to TS. The catalog stream
		// selects the `mpegts` catalog extension so undecoded elementary streams
		// (SCTE-35, teletext, DVB AC-3, ...) are re-emitted verbatim on their PIDs.
		let catalog = self.source.catalog::<moq_mux::container::ts::Ext>(self.catalog).await?;
		let mut ts = moq_mux::container::ts::Export::new(self.source, catalog, self.args.max_delay);
		if let Some(mux_rate) = self.args.mux_rate {
			ts = ts.with_mux_rate(mux_rate);
		}

		// A TS byte stream carries no per-frame timing, so delivery time is the only
		// carrier of each frame's spacing (#2984). The export lays each slice of the PCR
		// grid out at its time on its own clock, which follows the source's, so each is
		// written as it comes. The path's announcements carry it across the broadcast's
		// returns, as they drive a player.
		let mut ts = moq_mux::container::ts::Follower::new(ts)?
			.with_follow(self.args.follow)
			.with_stitch(self.args.stitch);
		// Reports a track that stops reaching the output while the rest keeps flowing,
		// the way `publish` reports one that stops arriving.
		let mut log = moq_mux::container::ts::stats::Log::default();
		let mut sampled = kio::clock::now();
		// The export's drop, gap and out-of-tolerance counts, as last logged.
		let mut reported = (0, 0, 0, 0);
		let sections = self.sections;
		let report = |stats: &moq_mux::container::ts::stats::Export| {
			if let Some(sections) = &sections {
				sections.set(|report| {
					report.mpegts = Some(stats.clone().into());
					report.release = Some(stats.release.clone());
				});
			}
		};
		let end = loop {
			let frame = match ts.next().await {
				Ok(Some(frame)) => frame,
				Ok(None) => break Ok(()),
				Err(err) => break Err(err),
			};
			stdout.write_all(&frame.payload).await?;
			stdout.flush().await?;

			if sampled.elapsed() >= moq_mux::container::ts::stats::Log::INTERVAL {
				sampled = kio::clock::now();
				let stats = ts.export().stats();
				report(&stats);
				let release = &stats.release;
				let counts = (release.dropped, release.trimmed, release.gaps, release.out_of_tolerance);
				if counts != reported {
					reported = counts;
					log_release(release, "TS export release clock");
				}
				log.sample(stats.into());
			}
		};
		let stats = ts.export().stats();
		report(&stats);
		log_release(&stats.release, "TS export release clock");
		replaced(end)
	}

	/// Write the multiplex the broadcast's passthrough track carries, each run of packets as its
	/// time on the source's PCR comes round, or with `--rtp` send it.
	async fn run_ts_passthrough(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();
		let mut rtp = match &self.args.rtp {
			Some(args) => Some(RtpSender::open(args).await?),
			None => None,
		};
		let release = moq_mux::container::ts::Release::new(self.source, self.catalog, self.args.max_delay).await?;
		// The path's announcements carry it across the broadcast's returns and, with `--stitch`,
		// onto a replacement, as they do the demultiplexed export.
		let mut release = moq_mux::container::ts::Follower::new(release)?
			.with_follow(self.args.follow)
			.with_stitch(self.args.stitch);
		let report = |stats: &moq_mux::container::ts::stats::Release| {
			if let Some(sections) = &self.sections {
				sections.set(|report| report.release = Some(stats.clone()));
			}
		};
		let mut sampled = kio::clock::now();
		let mut reported = (0, 0, 0, 0);
		let end = loop {
			let next = match rtp.as_ref().and_then(RtpSender::due) {
				// Each datagram leaves on time whether or not a run is ready.
				Some(due) => tokio::select! {
					next = release.next() => Some(next),
					() = kio::clock::sleep_until(due) => None,
				},
				None => Some(release.next().await),
			};
			match (next, &mut rtp) {
				(None, _) => {}
				(Some(Ok(None)), _) => break Ok(()),
				(Some(Err(err)), _) => break Err(err),
				(Some(Ok(Some(run))), Some(rtp)) => {
					if let Err(err) = rtp.push(&run.payload, release.export().pcr_pid()) {
						break Err(err);
					}
				}
				(Some(Ok(Some(run))), None) => {
					stdout.write_all(&run.payload).await?;
					stdout.flush().await?;
				}
			}
			if let Some(rtp) = &mut rtp {
				rtp.send_due();
			}

			if sampled.elapsed() >= moq_mux::container::ts::stats::Log::INTERVAL {
				sampled = kio::clock::now();
				let stats = release.export().stats();
				report(&stats);
				let counts = (stats.dropped, stats.trimmed, stats.gaps, stats.out_of_tolerance);
				if counts != reported {
					reported = counts;
					log_release(&stats, "TS passthrough release clock");
				}
				if let Some(rtp) = &mut rtp {
					rtp.report();
				}
			}
		};
		let stats = release.export().stats();
		report(&stats);
		log_release(&stats, "TS passthrough release clock");
		// What the PCRs confirmed is sent however the source ends, as the partner leg sends it.
		if let Some(rtp) = &mut rtp {
			rtp.finish().await;
			rtp.report();
		}
		replaced(end)
	}

	async fn run_flv(self) -> anyhow::Result<()> {
		let mut stdout = tokio::io::stdout();

		// FLV emits the file header plus AVC/AAC sequence headers, then one tag per
		// frame interleaved by timestamp. Avc3 sources are transcoded to avc1 shape
		// internally (synthesizing avcC from inline parameter sets). Only H.264 video
		// and AAC audio are supported; `fragment_duration` does not apply to FLV.
		let stream = self.stream().await?;
		let mut flv = moq_mux::container::flv::Export::new(self.source, stream).with_delay(
			Delay::default()
				.with_min(self.args.max_delay)
				.with_max(self.args.max_delay),
		);

		while let Some(chunk) = flv.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The send that reports a receiver's earlier ICMP refusal sends nothing, so it is tried
	/// again: a receiver that started since still gets the datagram, which is not counted lost,
	/// and one refused again is.
	#[test]
	fn a_refused_send_is_tried_again() {
		let mut unsent = Unsent::default();
		let mut tries = 0;
		unsent.send(|| {
			tries += 1;
			match tries {
				1 => Err(std::io::ErrorKind::ConnectionRefused.into()),
				_ => Ok(1),
			}
		});
		assert_eq!((tries, unsent.count), (2, 0));

		let mut tries = 0;
		unsent.send(|| {
			tries += 1;
			Err(std::io::ErrorKind::ConnectionRefused.into())
		});
		assert_eq!(
			(tries, unsent.count),
			(2, 1),
			"a retry refused again sends nothing either"
		);

		unsent.send(|| Err(std::io::ErrorKind::WouldBlock.into()));
		assert_eq!(unsent.count, 2, "a full send queue loses the datagram");
	}
}
