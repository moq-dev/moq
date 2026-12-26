use std::collections::VecDeque;
use std::task::Poll;

use super::{Container, Frame};

/// Decode a single [`moq_net::group::Consumer`] into a finite stream of media [`Frame`]s.
///
/// This is the group-scoped counterpart to [`Consumer`](super::Consumer). Where that one
/// subscribes to a track and juggles group ordering, age skipping, and rewinds, this one
/// reads exactly the group it was handed, in arrival order, and ends. That is what a caller
/// wants after a FETCH, a group already chosen by start, or for a live group taken from
/// [`recv_group`](moq_net::track::Subscriber::recv_group), whose frames return as they land.
///
/// A batch of frames decoded from one wire frame (a CMAF fragment carrying several samples) is
/// handed back one frame at a time.
pub struct GroupConsumer<F: Container> {
	group: moq_net::group::Consumer,
	format: F,

	// Frames decoded from the last wire frame but not yet returned.
	pending: VecDeque<Frame>,

	// How many media frames we have returned, so the first one can be marked a keyframe.
	index: u64,

	// A presentation end cannot time a decode-order tail below an earlier picture.
	presentation: Option<super::Presentation>,

	// Whether a read or decode failed, which ends the group.
	fault: Fault<F::Error>,
}

enum Fault<E> {
	// Nothing failed.
	Clear,
	// The lookahead failed, returned once the frames before it are.
	Pending(E),
	// The failure was returned: nothing past the malformed object is read.
	Reported,
}

impl<F: Container> GroupConsumer<F> {
	/// Decode `group` with the given container format.
	pub fn new(group: moq_net::group::Consumer, format: F) -> Self {
		Self {
			// A skipped prefix may contain a later picture in presentation order.
			presentation: (group.index() == 0).then(super::Presentation::default),
			group,
			format,
			pending: VecDeque::new(),
			index: 0,
			fault: Fault::Clear,
		}
	}

	/// Where this group starts within its track, in the track's timescale.
	pub fn start(&self) -> u64 {
		self.group.start
	}

	/// Read the next frame, or `None` once the group ends.
	///
	/// Frames that precede a failed read or decode are returned before the error, which ends the
	/// group: nothing after it is read.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Frame>, F::Error>> {
		// Peek past an untimed video frame for a marker or successor that times it, but only
		// at what has already landed: a live group returns the frame now rather than waiting.
		while matches!(self.fault, Fault::Clear)
			&& self.pending.front().is_none_or(|frame| {
				self.format.kind() == super::Kind::Video && frame.duration.is_none() && self.pending.len() < 2
			}) {
			let next = match self.group.poll_read_frame(waiter) {
				Poll::Ready(next) => next,
				Poll::Pending if self.pending.is_empty() => return Poll::Pending,
				Poll::Pending => break,
			};
			let frames = match next.map_err(F::Error::from).and_then(|next| match next {
				Some(frame) => self.format.decode(frame).map(Some),
				None => Ok(None),
			}) {
				Ok(Some(frames)) => frames,
				Ok(None) => {
					if let Some(last) = self.pending.back_mut()
						&& let Some(presentation) = &self.presentation
						&& presentation.highest == Some(last.timestamp)
						&& let Some(bound) = presentation.end(&self.group)
					{
						super::close_duration(last, bound);
					}
					break;
				}
				Err(err) => {
					self.fault = Fault::Pending(err);
					break;
				}
			};
			for frame in frames {
				if let Some(bound) = self.format.end(&frame) {
					if self.format.kind() == super::Kind::Video
						&& let Some(last) = self.pending.back_mut()
					{
						super::close_duration(last, bound);
					}
				} else {
					if self.format.kind() == super::Kind::Video
						&& let Some(presentation) = &mut self.presentation
					{
						presentation.observe(&self.format, &frame);
					}
					self.pending.push_back(frame);
				}
			}
		}
		match self.pop_media() {
			Some(frame) => Poll::Ready(Ok(Some(frame))),
			None => Poll::Ready(match std::mem::replace(&mut self.fault, Fault::Reported) {
				Fault::Pending(err) => Err(err),
				fault => {
					self.fault = fault;
					Ok(None)
				}
			}),
		}
	}

	fn pop_media(&mut self) -> Option<Frame> {
		let mut frame = self.pending.pop_front()?;
		// First frame of a group is always a keyframe by protocol invariant; trust
		// the container's flag otherwise so CMAF mid-group keyframes survive.
		frame.keyframe = frame.keyframe || self.index == 0;
		self.index += 1;
		Some(frame)
	}
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::catalog::hang::Wire as Hang;
	use crate::container::test_util::Lazy;

	/// A millisecond track: the frames written here carry timestamps. It sets no max age, so a
	/// group finished whole stays readable after its span has passed.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None)
	}

	fn frame(timestamp_us: u64, payload: &'static [u8], keyframe: bool) -> Frame {
		Frame {
			timestamp: moq_net::Timestamp::from_micros(timestamp_us).unwrap(),
			decode: None,
			payload: bytes::Bytes::from_static(payload),
			keyframe,
			duration: None,
		}
	}

	/// Read one retained group end to end, without a subscription.
	#[tokio::test]
	async fn reads_a_group_to_completion() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("media", timed()).unwrap();
		let consumer = broadcast.consume();

		let mut media = crate::container::Producer::new(track, Hang::legacy(crate::container::Kind::Data));
		media.write(frame(1_000_000, b"keyframe", true)).unwrap();
		media.write(frame(1_020_000, b"delta", false)).unwrap();
		let _finished = media.finish().unwrap();

		// The group starts at its keyframe, a second in, in the track's milliseconds.
		let group = consumer.track("media").unwrap().fetch_group(1_000, None).await.unwrap();
		let mut group = GroupConsumer::new(group, Hang::legacy(crate::container::Kind::Data));
		assert_eq!(group.start(), 1_000);

		let first = group.read().await.unwrap().unwrap();
		assert_eq!(first.payload, b"keyframe".as_slice());
		assert!(first.keyframe);

		let second = group.read().await.unwrap().unwrap();
		assert_eq!(second.payload, b"delta".as_slice());
		assert!(!second.keyframe);

		assert!(group.read().await.unwrap().is_none());
	}

	/// Data frames round-trip through every container that can write them. Raw has no encoding for
	/// an empty one, since its zero-byte object is the discontinuity marker, so it refuses that write.
	#[tokio::test]
	async fn data_frames_survive_subscription_and_fetch() {
		for config in [
			hang::catalog::Container::Legacy,
			hang::catalog::Container::Loc,
			hang::catalog::Container::Raw,
		] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast.create_track("data", hang::container::track_info(0)).unwrap();
			let subscription = track.subscribe(moq_net::track::Subscription::default());
			let consumer = broadcast.consume();
			let mut producer =
				crate::container::Producer::new(track, Hang::new(&config, crate::container::Kind::Data).unwrap());
			let first: &'static [u8] = match config {
				hang::catalog::Container::Raw => {
					let err = producer.write(frame(0, b"", true));
					assert!(matches!(err, Err(crate::Error::EmptyRawPayload)), "{err:?}");
					b"cue"
				}
				_ => b"",
			};
			producer.write(frame(0, first, true)).unwrap();
			producer.write(frame(10_000, b"data", false)).unwrap();
			let _finished = producer.finish().unwrap();
			let mut live = crate::container::Consumer::new(
				subscription,
				Hang::new(&config, crate::container::Kind::Data).unwrap(),
			);
			let read = live.read_frame().await.unwrap().unwrap();
			assert_eq!(read.payload, first, "{config:?}");
			assert!(read.keyframe);
			assert_eq!(live.read_frame().await.unwrap().unwrap().payload, b"data".as_slice());
			assert!(live.read_frame().await.unwrap().is_none());
			let group = consumer.track("data").unwrap().fetch_group(0, None).await.unwrap();
			let mut fetched = GroupConsumer::new(group, Hang::new(&config, crate::container::Kind::Data).unwrap());
			assert_eq!(fetched.read().await.unwrap().unwrap().payload, first);
			assert_eq!(fetched.read().await.unwrap().unwrap().payload, b"data".as_slice());
			assert!(fetched.read().await.unwrap().is_none());
		}
	}

	/// The group end times the final video frame.
	#[tokio::test]
	async fn the_group_end_times_the_last_frame() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("media", timed()).unwrap();
		let consumer = broadcast.consume();

		let mut media = crate::container::Producer::new(track, Hang::legacy(crate::container::Kind::Video));
		media.write(frame(1_000_000, b"keyframe", true)).unwrap();
		media.write(frame(1_020_000, b"delta", false)).unwrap();
		media
			.cut(Some(moq_net::Timestamp::from_micros(1_053_000).unwrap()))
			.unwrap();
		let _finished = media.finish().unwrap();

		let group = consumer.track("media").unwrap().fetch_group(1_000, None).await.unwrap();
		let mut prefix = GroupConsumer::new(
			group.clone().with_range(..1),
			Hang::legacy(crate::container::Kind::Video),
		);
		assert_eq!(prefix.read().await.unwrap().unwrap().duration, None);
		assert!(prefix.read().await.unwrap().is_none());

		let mut group = GroupConsumer::new(group, Hang::legacy(crate::container::Kind::Video));

		let first = group.read().await.unwrap().unwrap();
		assert_eq!(first.payload, b"keyframe".as_slice());
		assert_eq!(first.duration, None);

		let second = group.read().await.unwrap().unwrap();
		assert_eq!(second.payload, b"delta".as_slice());
		assert_eq!(second.duration, Some(moq_net::Timestamp::from_micros(33_000).unwrap()));

		assert!(group.read().await.unwrap().is_none());
	}

	#[test]
	fn duration_preserves_submicrosecond_ticks() {
		let mut picture = frame(0, b"keyframe", true);
		picture.timestamp = moq_net::Timestamp::from_nanos(1500).unwrap();
		super::super::close_duration(&mut picture, moq_net::Timestamp::from_nanos(2000).unwrap());
		assert_eq!(picture.duration, Some(moq_net::Timestamp::from_nanos(500).unwrap()));
	}

	/// A live video group hands back each frame as it lands, rather than holding it until a
	/// successor or the group's end times it.
	#[tokio::test]
	async fn a_live_video_frame_is_not_held_for_its_successor() {
		use futures_util::FutureExt;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("media", timed()).unwrap();
		let format = Hang::legacy(crate::container::Kind::Video);
		let mut group = Lazy::new(&track);
		format
			.write(&mut group.writer(), &[frame(1_000_000, b"keyframe", true)])
			.unwrap();
		let mut live = GroupConsumer::new(group.consume(), Hang::legacy(crate::container::Kind::Video));
		let first = live.read().now_or_never().expect("held the frame").unwrap().unwrap();
		assert_eq!(first.payload, b"keyframe".as_slice());
		assert_eq!(first.duration, None);

		format
			.write(&mut group.writer(), &[frame(1_020_000, b"delta", false)])
			.unwrap();
		let second = live.read().now_or_never().expect("held the frame").unwrap().unwrap();
		assert_eq!(second.payload, b"delta".as_slice());
		assert!(live.read().now_or_never().is_none(), "the open group has nothing more");

		group.finish().unwrap();
		assert!(live.read().await.unwrap().is_none());
	}

	/// A video frame looked ahead of a malformed object is returned before the decode error.
	#[tokio::test]
	async fn a_frame_before_a_malformed_object_is_returned_first() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("media", timed()).unwrap();
		let format = Hang::legacy(crate::container::Kind::Video);
		let mut group = Lazy::new(&track);
		format
			.write(&mut group.writer(), &[frame(1_000_000, b"keyframe", true)])
			.unwrap();
		let mut live = GroupConsumer::new(group.consume(), Hang::legacy(crate::container::Kind::Video));
		// A truncated timestamp varint.
		group
			.write_frame(
				moq_net::Timestamp::from_millis(1_020).unwrap(),
				bytes::Bytes::from_static(&[0xff]),
			)
			.unwrap();
		// Frames past the malformed object are never returned.
		format
			.write(&mut group.writer(), &[frame(1_040_000, b"after", false)])
			.unwrap();
		group.finish().unwrap();

		let first = live.read().await.unwrap().unwrap();
		assert_eq!(first.payload, b"keyframe".as_slice());
		assert!(live.read().await.is_err());
		assert!(live.read().await.unwrap().is_none());
		assert!(live.read().await.unwrap().is_none());
	}

	/// One CMAF fragment decodes to several samples, which are handed back one at a time.
	#[tokio::test]
	async fn hands_back_a_cmaf_batch_one_frame_at_a_time() {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		let muxer = crate::container::fmp4::Muxer::video(&config).unwrap();
		let init = muxer.init().unwrap().expect("VP8 init should be available");
		let cmaf = hang::catalog::Container::Cmaf { init };
		// The format is not Clone, so decode with a second instance built from the same init.
		let format = Hang::new(&cmaf, crate::container::Kind::Video).unwrap();

		let broadcast = moq_net::broadcast::Info::new().produce();
		// A CMAF track counts in its init's ticks.
		let info = moq_net::track::Info::default().with_timescale(muxer.timescale());
		// The group starts at its keyframe, two seconds in.
		let start = moq_net::Timestamp::from_secs(2)
			.unwrap()
			.convert(muxer.timescale())
			.unwrap()
			.value();
		let track = broadcast.create_track("video", info).unwrap();
		let consumer = broadcast.consume();

		// Buffer both samples into one moof+mdat, which is what this decodes.
		let mut media = crate::container::Producer::new(track, format).with_buffer(std::time::Duration::from_secs(1));
		for (timestamp_us, payload, keyframe) in [
			(2_000_000, b"keyframe".as_slice(), true),
			(2_020_000, b"delta".as_slice(), false),
		] {
			media
				.write(Frame {
					timestamp: moq_net::Timestamp::from_micros(timestamp_us).unwrap(),
					decode: None,
					payload: bytes::Bytes::from_static(payload),
					keyframe,
					duration: Some(moq_net::Timestamp::from_micros(20_000).unwrap()),
				})
				.unwrap();
		}
		let _finished = media.finish().unwrap();

		let group = consumer.track("video").unwrap().fetch_group(start, None).await.unwrap();
		let mut group = GroupConsumer::new(group, Hang::new(&cmaf, crate::container::Kind::Video).unwrap());

		let first = group.read().await.unwrap().unwrap();
		assert_eq!(first.payload, b"keyframe".as_slice());
		assert!(first.keyframe);

		let second = group.read().await.unwrap().unwrap();
		assert_eq!(second.payload, b"delta".as_slice());
		assert!(!second.keyframe);

		assert!(group.read().await.unwrap().is_none());
	}
}
