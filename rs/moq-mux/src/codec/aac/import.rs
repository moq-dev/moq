use super::Config;
use crate::catalog::hang::CatalogExt;
use crate::container::Frame;
use crate::import::track::Written;

/// AAC importer.
///
/// The catalog comes from an AudioSpecificConfig (variable-length, typically extracted from an MP4
/// ESDS atom); build the config with [`config`]. Every AAC packet is independently decodable, so
/// [`decode`](Self::decode) marks only the first frame of each group a keyframe (the rest extend
/// it): frames accumulate into the current group until the caller [`cut`](Self::cut)s. The [`import::Track`](crate::import::Track) facade cuts once a group (one
/// QUIC stream) holds 100 ms, as [`Join`](crate::container::Join) says. The codec's packet loss
/// concealment handles drops.
pub struct Import {
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig>,
	/// How long each access unit plays, from the AudioSpecificConfig, or `None` for an object type
	/// coding frames of another length.
	frame: Option<moq_net::Timestamp>,
}

impl Import {
	/// Publish on an existing track producer with a resolved catalog config.
	///
	/// Build one from an AudioSpecificConfig with [`config`] (which keeps its bytes as the catalog
	/// `description`), or from an out-of-band [`Config`] via `try_into()` (which synthesizes the
	/// description, refusing a channel count that does not pick a channelConfiguration). The rendition
	/// publishes immediately.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		config: hang::catalog::AudioConfig,
	) -> crate::Result<Self> {
		if config.description.is_none() {
			return Err(super::Error::MissingDescription.into());
		}
		tracing::debug!(name = ?track.name(), ?config, "starting track");
		// The caller's config names the container; the writer is built from that same value so the
		// wire cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&config)?;
		let frame = config.description.as_deref().and_then(super::frame_duration);
		// Build the writer before advertising the rendition: it is fallible (enrolling the track in
		// the broadcast timeline can collide), and a rendition published for a track we then fail to
		// produce would be advertised to consumers but never served.
		let track = reserved.audio(track, wire, config)?;
		Ok(Self { track, frame })
	}

	/// The MoQ track name this importer publishes on.
	pub fn name(&self) -> &str {
		self.track.name()
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	/// Finish the track, flushing the current group.
	///
	/// Returns a [`Hold`](crate::Hold) for a track the catalog does not retain, such as one with no
	/// known end: dropping it releases the track. `None` means the catalog's history keeps the track
	/// until its cutoff, or no rendition was published.
	///
	/// A finish that fails drops the track instead, so it can't be retried.
	pub fn finish(self) -> crate::Result<Option<crate::Hold>> {
		self.finish_at(None)
	}

	/// [`finish`](Self::finish), declaring where the media ends when the source knows.
	///
	/// See [`container::Producer::finish_at`](crate::container::Producer::finish_at) for which `end` is refused.
	pub fn finish_at(self, end: Option<moq_net::Timestamp>) -> crate::Result<Option<crate::Hold>> {
		self.track.finish_at(end).map(|finished| finished.hold)
	}

	/// [`finish`](Self::finish) the track in place, for an owner that keeps this importer.
	pub(crate) fn finish_in_place(&mut self) -> crate::Result<()> {
		self.track.finish_in_place()
	}

	pub(crate) fn take_hold(&mut self) -> Option<crate::Hold> {
		self.track.take_hold()
	}

	/// What the track presented so far; see [`container::Producer`](crate::container::Producer).
	pub(crate) fn reach(&self) -> crate::catalog::Reach {
		self.track.reach()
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

	/// Mark a break in the timeline by publishing a marker group. To bound the closing
	/// group's final frame first, [`cut(end)`](Self::cut) before this. See
	/// [`Producer::discontinuity`](crate::container::Producer::discontinuity).
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.track.discontinuity()?;
		Ok(())
	}

	/// Publish one AAC packet, stamping `pts` or a wall clock when absent.
	///
	/// AAC is independently decodable, so the packet is marked a keyframe only when it starts a group
	/// (see [`Producer::needs_keyframe`](crate::container::Producer::needs_keyframe)); otherwise it
	/// extends the current group. The caller bounds groups via [`cut`](Self::cut).
	pub fn decode<B: moq_net::IntoBytes>(&mut self, frame: B, pts: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.write(frame.into_bytes(), pts).map(|_| ())
	}

	/// [`decode`](Self::decode), returning the packet's timestamp and how long it plays, if known.
	pub(crate) fn write(&mut self, payload: bytes::Bytes, pts: Option<moq_net::Timestamp>) -> crate::Result<Written> {
		let timestamp = self.track.timestamp(pts)?;
		// Only the first frame of each group is a keyframe, so the group spans until the caller cuts
		// instead of opening one group (one QUIC stream) per packet.
		let keyframe = self.track.needs_keyframe();
		self.track.write(Frame {
			timestamp,
			decode: None,
			payload,
			keyframe,
			duration: None,
		})?;
		Ok(Written {
			timestamp,
			duration: self.frame,
		})
	}
}

/// Build a catalog config from an AudioSpecificConfig, keeping `init` verbatim as the catalog
/// `description` (re-encoding the parsed fields would drop any SBR/PS extension the parse ignores).
/// Errors on a malformed or empty buffer.
pub fn config(init: &[u8]) -> crate::Result<hang::catalog::AudioConfig> {
	let mut buf = init;
	let parsed = Config::parse(&mut buf)?;
	// Keep the bytes verbatim. Re-encoding would refuse a program config element whose count does
	// not pick a channelConfiguration, and would drop any SBR or PS extension the parse ignores.
	let mut audio = catalog_config(&parsed);
	audio.description = Some(bytes::Bytes::copy_from_slice(init));
	Ok(audio)
}

impl TryFrom<Config> for hang::catalog::AudioConfig {
	type Error = super::Error;

	/// Build a catalog config from a config resolved out of band (an ADTS header, gstreamer caps),
	/// synthesizing the AudioSpecificConfig `description` since no verbatim bytes are available.
	///
	/// Refuses a channel count that does not pick a channelConfiguration, rather than describing it as
	/// another layout.
	fn try_from(config: Config) -> Result<Self, Self::Error> {
		let mut audio = catalog_config(&config);
		audio.description = Some(config.encode()?);
		Ok(audio)
	}
}

fn catalog_config(config: &Config) -> hang::catalog::AudioConfig {
	let mut audio = hang::catalog::AudioConfig::new(
		hang::catalog::AAC {
			profile: config.profile,
		},
		config.sample_rate,
		config.channel_count,
	);
	audio.container = hang::catalog::Container::Legacy;
	audio
}

#[cfg(test)]
mod tests {
	#[tokio::test(start_paused = true)]
	async fn raw_publication_needs_a_description_before_advertising() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut subscriber = track.subscribe(None);
		let config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
		assert!(matches!(
			super::Import::new(track, catalog.reserve(), config),
			Err(crate::Error::Aac(super::super::Error::MissingDescription))
		));
		assert!(catalog.snapshot().audio.renditions.is_empty());
		assert!(matches!(
			subscriber.poll_finished(&kio::Waiter::noop()),
			std::task::Poll::Ready(Err(_))
		));
	}
}
