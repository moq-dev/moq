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
/// native playback. MP4 and Matroska default to codecs they can write.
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

	/// How far playback may drift from the live edge before skipping groups, for a format without a
	/// release delay, or `None` to read from the start, bounded only by the track's own max age.
	pub max_delay: Option<Duration>,

	/// How far behind the source TS, FLV and MKV run (`--delay`), or `None` to size it from the
	/// source.
	pub delay: Option<Duration>,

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

	/// Any of these elementary stream filters, or every stream when empty (TS only).
	pub tracks: Vec<moq_mux::container::ts::TrackFilter>,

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
	/// The catalog that showed the broadcast is served, held until the export opens its own.
	probe: Option<catalog::Consumer>,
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
	destination: std::net::SocketAddr,
	packetizer: moq_mux::container::ts::rtp::Packetizer,
	queue: std::collections::VecDeque<moq_mux::container::ts::rtp::Datagram>,
	unsent: Unsent,
	/// The packetizer's withheld packets, anchorings, steps back and errored packets at the last
	/// report.
	reported: (u64, u64, u64, u64),
	/// The last report found packets withheld since the one before, and no anchoring.
	withholding: bool,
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
			destination: addr,
			packetizer,
			queue: Default::default(),
			unsent: Unsent::default(),
			reported: (0, 0, 0, 0),
			withholding: false,
		})
	}

	/// Take a run the release wrote now. Before the PCR PID is known nothing can be placed.
	fn push(&mut self, run: &[u8], pcr_pid: Option<u16>) -> moq_mux::Result<()> {
		let Some(pid) = pcr_pid else {
			return Ok(());
		};
		let pushed = self.packetizer.push(run, pid, kio::clock::now(), kio::clock::wall());
		// A failing run still hands over what it confirmed, which `finish` sends.
		self.queue.extend(std::iter::from_fn(|| self.packetizer.pop()));
		pushed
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
			self.send(&datagram.payload);
		}
	}

	/// Send `payload` now, or count it lost.
	fn send(&mut self, payload: &[u8]) {
		self.unsent.send(|| self.socket.send_to(payload, self.destination));
	}

	/// Send what is queued, each when it is due, as the source ends.
	async fn finish(&mut self) {
		while let Some(due) = self.due() {
			kio::clock::sleep_until(due).await;
			self.send_due();
		}
	}

	/// Log the datagrams lost to the socket, and the packets withheld, anchorings and steps back,
	/// since the last report, taken every [`Log::INTERVAL`](moq_mux::container::ts::stats::Log::INTERVAL).
	/// Packets withheld across a whole interval with no anchoring warn: losses that persist, or a
	/// rate off by whole packets each PCR interval, which numbering would split.
	fn report(&mut self) {
		self.unsent.report();
		let (withheld, anchors, steps_back, errored) = (
			self.packetizer.withheld(),
			self.packetizer.anchors(),
			self.packetizer.steps_back(),
			self.packetizer.errored(),
		);
		let (last_withheld, last_anchors, last_steps_back, last_errored) =
			std::mem::replace(&mut self.reported, (withheld, anchors, steps_back, errored));
		if errored != last_errored {
			tracing::warn!(
				errored,
				"TS passthrough RTP withheld datagrams carrying packets flagged with a transport error, for the partner leg's copy"
			);
		}
		if steps_back != last_steps_back {
			tracing::warn!(
				steps_back,
				anchors,
				"TS passthrough RTP: the PCR stepped back, so the sequence numbers and timestamps jumped back, alike on every leg"
			);
		}
		let withholding = withheld != last_withheld && anchors == last_anchors;
		// Withholding at the last report too: none of this interval anchored.
		let stalled = std::mem::replace(&mut self.withholding, withholding) && withholding;
		if stalled {
			tracing::warn!(
				withheld,
				anchors,
				"TS passthrough RTP withheld packets for a whole interval without anchoring on the PCR"
			);
		} else if (withheld, anchors) != (last_withheld, last_anchors) {
			tracing::info!(withheld, anchors, "TS passthrough RTP placed on the PCR");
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
	/// waits on the socket.
	fn send(&mut self, send: impl FnOnce() -> std::io::Result<usize>) {
		if let Err(err) = send() {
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

/// A nonblocking UDP socket bound to an ephemeral port for `addr`'s family, sent on directly
/// ([`Unsent::send`]): tokio's own readiness would refuse a send until its reactor first saw the
/// socket writable. It is not connected, so a receiver not listening yet, which answers with
/// ICMP, costs no later send.
fn rtp_socket(addr: std::net::SocketAddr) -> anyhow::Result<std::net::UdpSocket> {
	let local: std::net::SocketAddr = match addr {
		std::net::SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
		std::net::SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
	};
	let socket = std::net::UdpSocket::bind(local).with_context(|| format!("failed to bind RTP socket at {local}"))?;
	socket.set_nonblocking(true)?;
	Ok(socket)
}

/// Apply container restrictions after the user's filters, while we still know
/// which roles were explicitly requested. Keep filtering later snapshots so
/// an unsupported track cannot become a replacement for a failed one.
struct ExportCatalog {
	inner: catalog::Select<catalog::Consumer>,
	format: SubscribeFormat,
	explicit_audio: bool,
	explicit_video: bool,
	started: bool,
	/// Why every snapshot so far listed nothing to write, unless a later one already published does.
	rejected: Option<moq_mux::Error>,
}

impl Stream for ExportCatalog {
	type Ext = ();

	fn poll_next(
		&mut self,
		waiter: &kio::Waiter,
	) -> std::task::Poll<moq_mux::Result<Option<moq_json::Timed<hang::Catalog>>>> {
		use std::task::{Poll, ready};

		loop {
			let next = self.inner.poll_next(waiter)?;
			if !matches!(next, Poll::Ready(Some(_)))
				&& self.rejected.is_some()
				&& self.inner.poll_caught_up(waiter).is_ready()
				&& let Some(err) = self.rejected.take()
			{
				return Poll::Ready(Err(err));
			}
			let Some(mut snapshot) = ready!(next) else {
				return Poll::Ready(Ok(None));
			};
			if self.supported(&mut snapshot.value)? {
				return Poll::Ready(Ok(Some(snapshot)));
			}
		}
	}

	fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> std::task::Poll<()> {
		self.inner.poll_caught_up(waiter)
	}
}

impl ExportCatalog {
	/// Drop the renditions the format can't carry from `catalog`, and say whether to export it: not
	/// while that leaves nothing any snapshot has listed, which [`Self::rejected`] keeps the reason for.
	fn supported(&mut self, catalog: &mut hang::Catalog) -> moq_mux::Result<bool> {
		use hang::catalog::{AudioCodec, Container, VideoCodec};
		use moq_mux::container::{fmp4, mkv};

		let mkv = match self.format {
			SubscribeFormat::Mkv => true,
			SubscribeFormat::Mp4 | SubscribeFormat::Fmp4 => false,
			_ => return Ok(true),
		};

		// MP4 copies a CMAF track's existing sample entry without synthesizing one.
		let passthrough = |container: &Container| !mkv && matches!(container, Container::Cmaf { .. });
		let mut rejected = None;
		for (_, config) in catalog.audio.renditions.extract_if(.., |_, config| {
			!(passthrough(&config.container)
				|| matches!(config.codec, AudioCodec::AAC(_) | AudioCodec::Opus | AudioCodec::Flac)
				|| mkv && matches!(config.codec, AudioCodec::Mp3))
		}) {
			let err = if mkv {
				moq_mux::Error::from(mkv::Error::UnsupportedAudioExport(format!("{:?}", config.codec)))
			} else {
				fmp4::Error::UnsupportedSynthesis(format!("audio codec {:?}", config.codec)).into()
			};
			if self.explicit_audio {
				return Err(err);
			}
			rejected = Some(err);
		}
		for (_, config) in catalog.video.renditions.extract_if(.., |_, config| {
			!passthrough(&config.container)
				&& !matches!(
					config.codec,
					VideoCodec::H264(_)
						| VideoCodec::H265(_)
						| VideoCodec::VP8 | VideoCodec::VP9(_)
						| VideoCodec::AV1(_)
				)
		}) {
			let err = if mkv {
				moq_mux::Error::from(mkv::Error::UnsupportedVideoExport(format!("{:?}", config.codec)))
			} else {
				fmp4::Error::UnsupportedSynthesis(format!("video codec {:?}", config.codec)).into()
			};
			if self.explicit_video {
				return Err(err);
			}
			rejected = Some(err);
		}
		// An empty update can retire tracks that are still draining.
		if !catalog.audio.renditions.is_empty() || !catalog.video.renditions.is_empty() {
			self.started = true;
			self.rejected = None;
		} else if !self.started && rejected.is_some() {
			self.rejected = rejected;
			return Ok(false);
		}
		Ok(true)
	}
}

impl Subscribe {
	/// Export the resolved broadcast `source` with the resolved settings; [`run`](Self::run)
	/// drives it.
	pub fn new(source: moq_mux::Source, catalog: CatalogFormat, args: SubscribeArgs) -> Self {
		Self {
			source,
			catalog,
			args,
			probe: None,
			sections: None,
			finish: CancellationToken::new(),
		}
	}

	/// Hold `probe`, a subscription to the source's catalog, until the export opens its own, so
	/// both share one subscription upstream.
	pub fn with_probe(mut self, probe: catalog::Consumer) -> Self {
		self.probe = Some(probe);
		self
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

	/// Whether the export writes every track the catalog listed, from the start, rather than joining
	/// live.
	fn replays(&self) -> bool {
		match self.args.format {
			SubscribeFormat::Fmp4 | SubscribeFormat::Mp4 | SubscribeFormat::H264 | SubscribeFormat::H265 => {
				self.args.max_delay.is_none()
			}
			SubscribeFormat::Mkv | SubscribeFormat::Ts | SubscribeFormat::Flv => false,
		}
	}

	/// Open the catalog, then drop the probe it joined.
	async fn open<E: catalog::hang::CatalogExt>(&mut self) -> moq_mux::Result<catalog::Consumer<E>> {
		let catalog = match self.replays() {
			true => self.source.catalog_history(self.catalog).await?,
			false => self.source.catalog(self.catalog).await?,
		};
		self.probe = None;
		Ok(catalog)
	}

	/// Build the catalog stream, narrowed by the rendition selection flags. The
	/// catalog source honors the requested format (e.g. `Msf`).
	async fn stream(&mut self) -> anyhow::Result<ExportCatalog> {
		let consumer = self.open().await?;
		let select = &self.args.select;
		Ok(ExportCatalog {
			inner: consumer.select(self.args.selection()?),
			format: self.args.format,
			explicit_audio: select.audio_name.is_some() || select.audio_codec.is_some(),
			explicit_video: select.video_name.is_some() || select.video_codec.is_some(),
			started: false,
			rejected: None,
		})
	}

	/// Write the broadcast until it ends.
	pub async fn run(self) -> anyhow::Result<()> {
		match self.args.format {
			SubscribeFormat::Fmp4 => self.write_fmp4(tokio::io::stdout()).await,
			SubscribeFormat::Mp4 => self.run_mp4().await,
			SubscribeFormat::Mkv => self.write_mkv(tokio::io::stdout()).await,
			SubscribeFormat::H264 => self.write_h264(tokio::io::stdout()).await,
			SubscribeFormat::H265 => self.write_h265(tokio::io::stdout()).await,
			SubscribeFormat::Ts => self.run_ts().await,
			SubscribeFormat::Flv => self.write_flv(tokio::io::stdout()).await,
		}
	}

	async fn write_fmp4(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		// Fmp4 builds the merged init segment from the first catalog snapshot, then
		// yields moof+mdat fragments in timestamp order across tracks.
		let stream = self.stream().await?;
		let mut fmp4 = moq_mux::container::fmp4::Export::new(self.source, stream)
			.with_delay(Delay::default().with_max(self.args.max_delay))
			.with_fragment_duration(self.args.fragment_duration);

		while let Some(chunk) = fmp4.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	/// Record a regular MP4 until the broadcast ends or `finish` is cancelled, then finish it with
	/// everything it received.
	async fn run_mp4(mut self) -> anyhow::Result<()> {
		let path = self.args.output.clone().context("an mp4 export records to --output")?;
		let finish = self.finish.clone();
		let stream = tokio::select! {
			stream = self.stream() => stream?,
			() = finish.cancelled() => return Ok(()),
		};
		let mut mp4 = moq_mux::container::mp4::Export::new(self.source, stream)
			.with_delay(Delay::default().with_max(self.args.max_delay))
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

	async fn write_mkv(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		// Mkv writes EBML + an unknown-size Segment header, then each frame's block
		// inside unknown-size Clusters. Avc3/Hev1 sources are transcoded to avc1/hvc1
		// shape internally (synthesizing avcC/hvcC from inline parameter sets).
		let stream = self.stream().await?;
		let mut mkv = moq_mux::container::mkv::Export::new(self.source, stream)
			.with_delay(buffered(self.args.delay))
			.with_fragment_duration(self.args.fragment_duration);

		while let Some(chunk) = mkv.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn write_h264(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		let stream = self.stream().await?;
		let mut h264 = moq_mux::codec::h264::Export::new(self.source, stream)
			.with_delay(Delay::default().with_max(self.args.max_delay));

		while let Some(chunk) = h264.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn write_h265(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		let stream = self.stream().await?;
		let mut h265 = moq_mux::codec::h265::Export::new(self.source, stream)
			.with_delay(Delay::default().with_max(self.args.max_delay));

		while let Some(chunk) = h265.next().await? {
			stdout.write_all(&chunk).await?;
			stdout.flush().await?;
		}

		Ok(())
	}

	async fn run_ts(self) -> anyhow::Result<()> {
		if self.args.passthrough {
			return self.write_ts_passthrough(tokio::io::stdout()).await;
		}

		self.write_ts(tokio::io::stdout()).await
	}

	/// Write the selected TS media to a writer after resolving its route.
	pub(super) async fn write_ts(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		// TS emits PAT/PMT then a continuous PES stream (re-emitting PAT/PMT at
		// keyframes for tune-in). Annex-B sources (no description) pass through;
		// length-prefixed ones are rewritten to Annex-B; AAC
		// is re-framed as ADTS. `fragment_duration` does not apply to TS. The catalog stream
		// selects the `mpegts` catalog extension so undecoded elementary streams
		// (SCTE-35, teletext, KLV, ...) are re-emitted verbatim on their PIDs.
		let catalog = self.open::<moq_mux::container::ts::Ext>().await?;
		let mut ts = moq_mux::container::ts::Export::new(self.source, catalog, self.args.delay.unwrap_or_default())
			.with_tracks(self.args.tracks);
		if self.args.delay.is_none() {
			ts = ts.with_auto_delay();
		}
		if let Some(mux_rate) = self.args.mux_rate {
			ts = ts.with_mux_rate(mux_rate).context("invalid --mux-rate")?;
		}

		// A TS byte stream carries no per-frame timing, so delivery time is the only
		// carrier of each run's spacing (#2984). The export paces runs within each PCR
		// interval, so each is written and flushed as it comes. The path's announcements
		// carry it across the broadcast's returns, as they drive a player.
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

	/// Write the multiplex the broadcast's passthrough track carries to a writer, each run of packets
	/// as its time on the source's PCR comes round, or with `--rtp` send it.
	async fn write_ts_passthrough(self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		let mut rtp = match &self.args.rtp {
			Some(args) => Some(RtpSender::open(args).await?),
			None => None,
		};
		// The multiplex runs on its own PCR, with no catalog rendition to size a delay from.
		let delay = self.args.delay.unwrap_or(Duration::from_secs(1));
		let release = moq_mux::container::ts::Release::new(self.source, self.catalog, delay).await?;
		drop(self.probe);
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

	async fn write_flv(mut self, mut stdout: impl tokio::io::AsyncWrite + Unpin) -> anyhow::Result<()> {
		// FLV emits the file header plus AVC/AAC sequence headers, then one tag per
		// frame interleaved by timestamp. Avc3 sources are transcoded to avc1 shape
		// internally (synthesizing avcC from inline parameter sets). Only H.264 video
		// and AAC audio are supported; `fragment_duration` does not apply to FLV.
		let stream = self.stream().await?;
		let mut flv = moq_mux::container::flv::Export::new(self.source, stream).with_delay(buffered(self.args.delay));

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

	/// A receiver not listening answers each datagram with ICMP, which a connected socket would
	/// report on its next send in place of sending it: every datagram is sent regardless.
	#[tokio::test]
	async fn a_receiver_not_listening_costs_no_send() {
		kio::clock::host_time(); // a real socket, and the pause is real time
		let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
		let mut sender = RtpSender::open(&RtpArgs {
			destination: format!("udp://{closed}"),
			rate: 26_000_000,
			ssrc: Some(1),
		})
		.await
		.unwrap();
		for _ in 0..3 {
			sender.send(&[0; 12]);
			kio::clock::sleep(std::time::Duration::from_millis(20)).await;
		}
		assert_eq!(sender.unsent.count, 0, "{:?}", sender.unsent.last);
	}

	/// A send that fails, a full send queue say, loses that datagram and is counted.
	#[test]
	fn a_failed_send_is_counted_lost() {
		let mut unsent = Unsent::default();
		unsent.send(|| Err(std::io::ErrorKind::WouldBlock.into()));
		unsent.send(|| Ok(1));
		assert_eq!(unsent.count, 1);
	}

	/// A run whose PCR fails the rate still queues what the PCRs before it confirmed, for
	/// `finish` to send as the partner leg sends it.
	#[tokio::test(start_paused = true)]
	async fn a_rate_failure_queues_what_was_confirmed() {
		const RATE: u128 = 26_000_000;
		const WRAP: u128 = (1 << 33) * 300;
		let mut sender = RtpSender::open(&RtpArgs {
			destination: "udp://127.0.0.1:9".into(),
			rate: RATE as u64,
			ssrc: Some(1),
		})
		.await
		.unwrap();
		// PCRs every 500 packets, a third of a packet in, on the wall clock's place in the wrap:
		// 40,608 ticks are 26 packets, so the phase holds whatever the wall clock reads.
		let wall = kio::clock::wall().saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
		let start = wall.as_nanos() * 27 / 1_000 / 40_608 * 40_608;
		let mut run = Vec::new();
		for i in 0..5_000u128 {
			let mut packet = [0xff; 188];
			if i % 500 == 0 {
				// The ninth, at packet 4,000, sits half a packet off its place.
				let off = if i == 4_000 { 1_504 * 27_000_000 / (2 * RATE) } else { 0 };
				let pcr = (start + (3 * i + 1) * 1_504 * 27_000_000 / (3 * RATE) + off) % WRAP;
				let (base, ext) = (pcr / 300, pcr % 300);
				packet[..12].copy_from_slice(&[
					0x47,
					0x01,
					0x00,
					0x20,
					183,
					0x10,
					(base >> 25) as u8,
					(base >> 17) as u8,
					(base >> 9) as u8,
					(base >> 1) as u8,
					((base & 1) << 7) as u8 | 0x7e | (ext >> 8) as u8,
					ext as u8,
				]);
			} else {
				packet[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10 | (i % 16) as u8]);
			}
			run.extend_from_slice(&packet);
		}
		let err = sender.push(&run, Some(0x100)).unwrap_err();
		assert!(err.to_string().contains("does not run at --rtp-rate"), "{err}");
		assert!(sender.queue.len() >= 490, "{}", sender.queue.len());
	}
}

/// The delay of an `mkv` or `flv` export: `--delay` behind live, or from the start unpaced without it.
fn buffered(delay: Option<Duration>) -> Delay {
	delay.map_or(Delay::default().with_max(None), released)
}

/// The delay of an export that holds frames for `delay`, then releases them.
#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
fn released(delay: Duration) -> Delay {
	Delay::default().with_min(delay).with_max(delay)
}

#[cfg(test)]
mod test;
