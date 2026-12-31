use crate::catalog::hang::CatalogExt;
use crate::container::Frame;

use super::FrameHeader;

/// A frame-based importer for raw VP8.
///
/// A VP8 elementary stream isn't self-delimiting, so the caller must pass whole
/// frames, one per [`decode`](Self::decode). The first key frame's header supplies
/// the catalog dimensions, so the rendition isn't published until then. Build it
/// with [`new`](Self::new), passing the track producer and the
/// [`catalog::Reserved`](crate::catalog::Reserved) it reserves its rendition from.
pub struct Import {
	// The track being produced.
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>,

	catalog: crate::codec::video::Catalog,
}

impl Import {
	/// Publish on an existing track producer, seeding the rendition from `hint` (pass
	/// [`VideoHint::default`](crate::catalog::VideoHint) for none).
	///
	/// VP8 carries no out-of-band config, so a hint carrying a codec publishes the catalog rendition
	/// up front instead of waiting for the first key frame.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		hint: crate::catalog::VideoHint,
	) -> crate::Result<Self> {
		// The hint names the container; the writer is built from that same value so the wire
		// cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&hint)?;
		let catalog = crate::codec::video::Catalog::new(hint);
		let track = reserved.video(track, wire, None)?;
		let mut import = Self { track, catalog };
		if let Some(config) = import.catalog.initial_config() {
			import.apply_config(config)?;
		}
		Ok(import)
	}

	/// Initialize the importer.
	///
	/// VP8 has no out-of-band configuration record, so this is normally called with
	/// an empty slice (gstreamer / ffi pass `&[]`) and the catalog is filled from the
	/// first key frame. If the caller does pass the first frame here, it's decoded so
	/// nothing is dropped.
	pub fn initialize(&mut self, buf: &[u8]) -> crate::Result<()> {
		if !buf.is_empty() {
			self.decode(buf, None)?;
		}
		Ok(())
	}

	fn init(&mut self, width: u16, height: u16) -> crate::Result<()> {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(width as u32);
		config.coded_height = Some(height as u32);

		self.apply_config(config)?;
		Ok(())
	}

	/// Apply a resolved config, minting a track when the decoder identity changes.
	///
	fn apply_config(&mut self, config: hang::catalog::VideoConfig) -> crate::Result<()> {
		self.catalog.publish(&mut self.track, config)
	}

	/// Decode a single VP8 frame.
	pub fn decode<B: moq_net::IntoBytes>(&mut self, frame: B, pts: Option<moq_net::Timestamp>) -> crate::Result<()> {
		if frame.as_ref().is_empty() {
			return Err(super::Error::EmptyFrame.into());
		}

		let header = FrameHeader::parse(frame.as_ref())?;
		let pts = self.track.timestamp(pts)?;
		if header.keyframe {
			self.track.starting(pts);
		}
		if let Some((width, height)) = header.dimensions {
			self.init(width, height)?;
		}

		self.track.write(Frame {
			timestamp: pts,
			decode: None,
			payload: frame.into_bytes(),
			keyframe: header.keyframe,
			duration: None,
		})?;

		Ok(())
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	pub(crate) fn name(&self) -> &str {
		self.track.name()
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

	/// Cut the current group at `end` without finishing the track.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.track.cut(end)?;
		Ok(())
	}

	/// Mark a timeline break and restart measurement without lowering advertised values.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.track.discontinuity()
	}

	/// Advertise whether this rendition is being produced, as the catalog's
	/// [`enabled`](hang::catalog::VideoConfig::enabled): a publisher that stops encoding it
	/// disables it, so viewers select another rendition rather than wait for frames.
	pub fn set_enabled(&mut self, enabled: bool) -> crate::Result<()> {
		self.catalog.set_enabled(&mut self.track, enabled)
	}
}

#[cfg(test)]
mod tests {
	use bytes::Bytes;

	use moq_net::Timestamp;

	fn setup() -> (moq_net::track::Producer, crate::catalog::Producer) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("0.vp8", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		(track, catalog)
	}

	/// A 320x240 key frame followed by an interframe should create a single VP8
	/// rendition with the right dimensions and emit both frames.
	#[tokio::test(start_paused = true)]
	async fn imports_keyframe_then_interframe() {
		let (track, catalog) = setup();
		let mut import = super::Import::new(track, catalog.reserve(), Default::default()).unwrap();

		// Empty init buffer: the catalog is filled on the first key frame.
		import.initialize(&[]).unwrap();
		assert!(catalog.snapshot().video.renditions.is_empty());

		let keyframe = Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]);
		import
			.decode(&keyframe, Some(Timestamp::from_micros(0).unwrap()))
			.unwrap();

		let snapshot = catalog.snapshot();
		let config = snapshot.video.renditions.get("0.vp8").unwrap();
		assert_eq!(config.codec, hang::catalog::VideoCodec::VP8);
		assert_eq!(config.coded_width, Some(320));
		assert_eq!(config.coded_height, Some(240));

		// Interframe: no start code or dimensions, but still a valid frame.
		let interframe = Bytes::from_static(&[0x31, 0x00, 0x00, 0xaa, 0xbb]);
		import
			.decode(&interframe, Some(Timestamp::from_micros(33_000).unwrap()))
			.unwrap();

		let _finished = import.finish().unwrap();
	}

	/// A reservation that selected LOC makes the importer write LOC frames and advertise the
	/// container, so the catalog names what is on the wire.
	#[tokio::test(start_paused = true)]
	async fn a_loc_reservation_reaches_the_wire_and_the_catalog() {
		let (track, catalog) = setup();
		let subscriber = track.subscribe(None);
		let reserved = catalog.reserve();
		let hint = crate::catalog::VideoHint {
			codec: Some(hang::catalog::VideoCodec::VP8),
			container: hang::catalog::Container::Loc,
			..Default::default()
		};
		let mut import = super::Import::new(track, reserved, hint).unwrap();
		import.initialize(&[]).unwrap();
		let config = catalog.snapshot().video.renditions.get("0.vp8").cloned().unwrap();
		assert_eq!(config.container, hang::catalog::Container::Loc);

		let keyframe = Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]);
		import
			.decode(&keyframe, Some(Timestamp::from_micros(0).unwrap()))
			.unwrap();

		let mut media = crate::container::Consumer::new(
			subscriber,
			crate::catalog::hang::Wire::loc(crate::container::Kind::Data),
		);
		let frame = kio::clock::timeout(std::time::Duration::from_secs(1), media.read_frame())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.payload, keyframe);
		assert_eq!(frame.timestamp, Timestamp::from_micros(0).unwrap());

		let _finished = import.finish().unwrap();
	}

	/// An interframe before any key frame has no dimensions, so the Producer
	/// rejects a non-keyframe as the first frame in a group.
	#[tokio::test(start_paused = true)]
	async fn rejects_interframe_first() {
		let (track, catalog) = setup();
		let mut import = super::Import::new(track, catalog.reserve(), Default::default()).unwrap();

		let interframe = Bytes::from_static(&[0x31, 0x00, 0x00, 0xaa, 0xbb]);
		assert!(
			import
				.decode(&interframe, Some(Timestamp::from_micros(0).unwrap()))
				.is_err()
		);
	}
}
