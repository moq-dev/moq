use super::Config;
use crate::catalog::hang::CatalogExt;
use crate::container::Frame;
use crate::import::track::Written;

/// Opus importer.
///
/// Publishes raw Opus frames (no Ogg framing) to a single moq track. Build it with
/// [`new`](Self::new), passing the track producer and the
/// [`catalog::Reserved`](crate::catalog::Reserved) it reserves its rendition from.
///
/// Every Opus packet is independently decodable, so [`decode`](Self::decode) marks only the first
/// frame of each group a keyframe (the rest extend it): frames accumulate into the current group
/// until the caller [`cut`](Self::cut)s. The
/// [`import::Track`](crate::import::Track) facade cuts once a group (one QUIC stream) holds 100 ms,
/// as [`Join`](crate::container::Join) says. Opus' packet loss concealment handles drops.
pub struct Import {
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig>,
}

impl Import {
	/// Publish on an existing track producer with a resolved catalog config.
	///
	/// Audio can't derive its config from frames, so the caller passes a complete
	/// [`AudioConfig`](hang::catalog::AudioConfig) (build one from an OpusHead with [`config`], or
	/// from an out-of-band [`Config`] via `into()`). The rendition publishes immediately.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		config: hang::catalog::AudioConfig,
	) -> crate::Result<Self> {
		tracing::debug!(name = ?track.name(), ?config, "starting track");
		// The caller's config names the container; the writer is built from that same value so the
		// wire cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&config)?;
		let track = reserved.audio(track, wire, config)?;
		Ok(Self { track })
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

	/// Advertise at least `jitter`.
	pub(crate) fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		self.track.raise_jitter(jitter)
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

	/// Publish one Opus packet, stamping `pts` or a wall clock when absent.
	///
	/// Opus is independently decodable, so the packet is marked a keyframe only when it starts a group
	/// (see [`Producer::needs_keyframe`](crate::container::Producer::needs_keyframe)); otherwise it
	/// extends the current group. The caller bounds groups via [`cut`](Self::cut).
	pub fn decode<B: moq_net::IntoBytes>(&mut self, frame: B, pts: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.write(frame.into_bytes(), pts).map(|_| ())
	}

	/// The timestamp a packet at `pts` is written at: `pts`, or the broadcast clock's reading.
	pub(crate) fn timestamp(&self, pts: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		self.track.timestamp(pts)
	}

	/// [`decode`](Self::decode), returning the packet's timestamp and how long it plays, if known.
	pub(crate) fn write(&mut self, payload: bytes::Bytes, pts: Option<moq_net::Timestamp>) -> crate::Result<Written> {
		let timestamp = self.track.timestamp(pts)?;
		// Only the first frame of each group is a keyframe, so the group spans until the caller cuts
		// instead of opening one group (one QUIC stream) per packet.
		let keyframe = self.track.needs_keyframe();
		// The packet states its own duration, so a pause's marker lands where its audio stops.
		let duration = super::packet_samples(&payload)
			.and_then(|samples| moq_net::Timestamp::from_scale(samples.into(), 48_000).ok());
		self.track.write(Frame {
			timestamp,
			decode: None,
			payload,
			keyframe,
			duration,
		})?;
		Ok(Written { timestamp, duration })
	}
}

/// Build a catalog config from an OpusHead. Errors on a malformed or empty buffer.
///
/// The catalog rate is the decoder's 48 kHz output, not the OpusHead's informational input rate.
pub fn config(init: &[u8]) -> crate::Result<hang::catalog::AudioConfig> {
	let mut buf = init;
	let mut config: hang::catalog::AudioConfig = Config::parse(&mut buf)?.into();
	// Publish the head as given: a re-encode would rewrite its version byte.
	config.description = Some(bytes::Bytes::copy_from_slice(init));
	Ok(config)
}

impl From<Config> for hang::catalog::AudioConfig {
	/// Build a catalog config from a config resolved out of band (e.g. gstreamer caps).
	///
	/// The catalog describes the decoder's output: Opus always decodes at 48 kHz, whatever the
	/// informational input rate in [`Config::sample_rate`] claims.
	fn from(config: Config) -> Self {
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, config.channel_count);
		audio.warmup = Some(super::WARMUP);
		// Family 2 is ambisonics in AmbiX order (RFC 8486 §3.1); its mapping refuses the channel
		// counts the catalog's layout cannot carry.
		if config.mapping.is_some_and(|mapping| mapping.family() == 2) {
			audio.layout = Some(hang::catalog::AudioLayout::Ambisonic);
		}
		audio.description = config.encode().ok();
		audio.container = hang::catalog::Container::Legacy;
		audio
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use moq_net::Timestamp;

	#[test]
	fn catalog_rate_is_decoder_rate() {
		// A 44.1 kHz input rate is informational; the description keeps it, the catalog does not.
		let head = super::Config::new(44_100, 2).encode().unwrap();
		let config = super::config(&head).unwrap();
		assert_eq!(config.sample_rate, 48_000);
		assert_eq!(config.description.as_deref(), Some(head.as_ref()));
		assert_eq!(config.warmup, Some(Duration::from_millis(80)));

		let config: hang::catalog::AudioConfig = super::Config::new(44_100, 2).into();
		assert_eq!(config.sample_rate, 48_000);
	}

	#[test]
	fn family_two_is_ambisonic() {
		// First order ambisonics, one stream per channel, in ACN order.
		let mapping = crate::codec::opus::Mapping::new(crate::codec::opus::mapping::Config {
			family: 2,
			streams: 4,
			coupled: 0,
			table: &[0, 1, 2, 3],
		})
		.unwrap();
		let mut head = super::Config::new(48_000, 4);
		head.mapping = Some(mapping);
		let config = super::config(&head.encode().unwrap()).unwrap();
		assert_eq!(config.layout, Some(hang::catalog::AudioLayout::Ambisonic));
		assert_eq!(config.channel_count, 4);

		// Family 1 surround and family 0 stereo stay plain channels.
		let mut head = super::Config::new(48_000, 6);
		head.mapping = Some(crate::codec::opus::Mapping::vorbis(6).unwrap());
		assert_eq!(super::config(&head.encode().unwrap()).unwrap().layout, None);
		let head = super::Config::new(48_000, 2).encode().unwrap();
		assert_eq!(super::config(&head).unwrap().layout, None);
	}

	#[tokio::test(start_paused = true)]
	async fn a_loc_reservation_reaches_the_wire_and_the_catalog() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = track.subscribe(None);
		let reserved = catalog.reserve();
		let config = crate::codec::opus::Config::new(48_000, 2);
		let mut config: hang::catalog::AudioConfig = config.into();
		config.container = hang::catalog::Container::Loc;
		let mut import = super::Import::new(track, reserved, config).unwrap();

		let audio = catalog.snapshot().audio.renditions.get("audio").cloned().unwrap();
		assert_eq!(audio.container, hang::catalog::Container::Loc);

		let payload = b"opus payload";
		import
			.decode(payload, Some(Timestamp::from_micros(1_000).unwrap()))
			.unwrap();
		let mut media = crate::container::Consumer::new(
			subscriber,
			crate::catalog::hang::Wire::loc(crate::container::Kind::Data),
		);
		let frame = kio::clock::timeout(Duration::from_secs(1), media.read_frame())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.payload.as_ref(), payload);
		assert_eq!(frame.timestamp, Timestamp::from_micros(1_000).unwrap());

		let _finished = import.finish().unwrap();
	}

	/// A pause ends where the last packet's audio does, as its TOC byte says, not where the packet
	/// starts: hang's marker is the only place a reader learns where a group's audio stops.
	#[tokio::test(start_paused = true)]
	async fn a_pause_ends_where_the_last_packet_does() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		// Delayed, so the reader starts from the first group rather than the newest.
		let subscriber =
			track.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(Duration::from_secs(5)),
					},
				)]),
			);
		let config: hang::catalog::AudioConfig = crate::codec::opus::Config::new(48_000, 2).into();
		let wire = crate::catalog::hang::Wire::try_from(&config).unwrap();
		let mut import = super::Import::new(track, catalog.reserve(), config).unwrap();

		// Two 20 ms CELT packets, then a pause.
		for start in [0, 20_000] {
			import
				.decode(&[31 << 3, 0][..], Some(Timestamp::from_micros(start).unwrap()))
				.unwrap();
		}
		import.discontinuity().unwrap();
		let _finished = import.finish().unwrap();

		let mut media = crate::container::Consumer::new(subscriber, wire);
		let mut reads = Vec::new();
		while let Some(read) = kio::clock::timeout(Duration::from_secs(1), media.read())
			.await
			.unwrap()
			.unwrap()
		{
			reads.push(match read {
				crate::container::Read::Frame { frame, .. } => {
					format!("frame {}", frame.timestamp.as_micros().unwrap())
				}
				crate::container::Read::End { end, .. } => format!("end {}", end.as_micros().unwrap()),
				crate::container::Read::Gap { .. } => continue,
			});
		}
		// The marker sits one unit of the track's timescale before the packet's end, so what resumes
		// right there still starts after it.
		assert_eq!(reads, ["frame 0", "frame 20000", "end 39999"]);
	}
}
