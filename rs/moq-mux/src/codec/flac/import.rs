use super::Config;
use crate::catalog::hang::CatalogExt;
use crate::container::Frame;
use crate::import::track::Written;

/// FLAC importer.
///
/// Publishes raw FLAC frames to a single moq track. Build it with
/// [`new`](Self::new), passing the track producer and the
/// [`catalog::Reserved`](crate::catalog::Reserved) it reserves its rendition from.
///
/// The STREAMINFO becomes the catalog `description` (the `fLaC` marker plus STREAMINFO) so a decoder
/// can initialize from the catalog alone; build the config with [`config`]. Every FLAC frame is
/// independently decodable, so [`decode`](Self::decode) marks only the first frame of each group a
/// keyframe (the rest extend it): frames accumulate into the current group until the caller
/// [`cut`](Self::cut)s. The [`import::Track`](crate::import::Track) facade
/// cuts once a group holds 100 ms.
pub struct Import {
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig>,
	/// The STREAMINFO sample rate, which times each frame's block of samples.
	sample_rate: u32,
}

impl Import {
	/// Publish on an existing track producer with a resolved catalog config.
	///
	/// Build one from a FLAC header with [`config`]; a FLAC decoder needs the STREAMINFO
	/// `description` it carries. The rendition publishes immediately.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		config: hang::catalog::AudioConfig,
	) -> crate::Result<Self> {
		tracing::debug!(name = ?track.name(), ?config, "starting track");
		// The caller's config names the container; the writer is built from that same value so the
		// wire cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&config)?;
		// Build the writer before advertising the rendition: it is fallible (enrolling the track in
		// the broadcast timeline can collide), and a rendition published for a track we then fail to
		// produce would be advertised to consumers but never served.
		let sample_rate = config.sample_rate;
		let track = reserved.audio(track, wire, config)?;
		Ok(Self { track, sample_rate })
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	pub(crate) fn name(&self) -> &str {
		self.track.name()
	}

	/// Finish the track, flushing the current group, at the media's `end` when the source knows it.
	///
	/// Returns a [`Hold`](crate::Hold) for a track the catalog does not retain, such as one with no
	/// known end: dropping it releases the track. `None` means the catalog's history keeps the track
	/// until its cutoff, or no rendition was published.
	///
	/// A finish that fails drops the track instead, so it can't be retried. See [`container::Producer::finish_at`](crate::container::Producer::finish_at) for which `end` is refused.
	pub fn finish_at(self, end: Option<moq_net::Timestamp>) -> crate::Result<Option<crate::Hold>> {
		self.track.finish_at(end).map(|finished| finished.hold)
	}

	/// Close the current group at `end`, or without declaring an end when none is known, so the
	/// producer doesn't extrapolate one from the gap before the last frame.
	pub(crate) fn close(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		match end {
			Some(end) => self.track.cut(Some(end)),
			None => self.track.cut_unended(),
		}
	}

	/// Cut the current group at `end` without finishing the track.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.track.cut(end)?;
		Ok(())
	}

	/// Mark a timeline break and restart measurement without lowering advertised values.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.track.discontinuity()
	}

	/// Publish one FLAC frame, stamping `pts` or a wall clock when absent, returning the frame's
	/// timestamp and how long it plays, if known.
	///
	/// FLAC is independently decodable, so the frame is marked a keyframe only when it starts a group
	/// (see [`Producer::needs_keyframe`](crate::container::Producer::needs_keyframe)); otherwise it
	/// extends the current group. The caller bounds groups via [`cut`](Self::cut).
	pub(crate) fn write(&mut self, payload: bytes::Bytes, pts: Option<moq_net::Timestamp>) -> crate::Result<Written> {
		let timestamp = self.track.timestamp(pts)?;
		// Only the first frame of each group is a keyframe, so the group spans until the caller cuts
		// instead of opening one group (one QUIC stream) per packet.
		let keyframe = self.track.needs_keyframe();
		let duration = super::block_samples(&payload)
			.and_then(|samples| moq_net::Timestamp::from_scale(samples.into(), self.sample_rate.into()).ok());
		self.track.write(Frame {
			timestamp,
			decode: None,
			payload,
			keyframe,
			duration: None,
		})?;
		Ok(Written { timestamp, duration })
	}
}

/// Build a catalog config from a FLAC header (the `fLaC` marker plus STREAMINFO), keeping `init`
/// verbatim as the catalog `description` (a decoder needs it). Errors on a malformed or empty buffer.
pub fn config(init: &[u8]) -> crate::Result<hang::catalog::AudioConfig> {
	let mut buf = init;
	let parsed = Config::parse(&mut buf)?;
	let mut audio = hang::catalog::AudioConfig::new(
		hang::catalog::AudioCodec::Flac,
		parsed.sample_rate,
		parsed.channel_count,
	);
	audio.container = hang::catalog::Container::Legacy;
	audio.description = Some(bytes::Bytes::copy_from_slice(init));
	Ok(audio)
}
