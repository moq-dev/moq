//! Source audio: pick the rendition to transcribe, and read it as mono 16-bit samples.

use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{Audio, AudioConfig};
use moq_mux::container::Container as _;
use moq_net::track::{Order, Range, Start, Subscription};

use crate::Error;

/// The source rendition being transcribed.
#[derive(Clone)]
pub(crate) struct Source {
	/// The source broadcast.
	pub broadcast: moq_net::broadcast::Consumer,
	/// The rendition's track name.
	pub track: String,
	pub config: AudioConfig,
	/// The track's timescale, which its group keys count in.
	pub scale: moq_net::Timescale,
}

impl Source {
	/// Read the source live, from its newest group on, in order: every sample matters to the
	/// backend, so a group falls behind only once the source no longer keeps it.
	pub async fn live(&self) -> Result<Reader, Error> {
		let start = Start::Live {
			min: Some(std::time::Duration::ZERO),
			max: Some(hang::container::MAX_AGE),
		};
		let range = Range::from(start)
			.with_priority(hang::catalog::PRIORITY.audio)
			.with_order(Order::Ascending);
		Reader::open(self, Subscription::default().with_ranges([range])).await
	}

	/// Read the source's audio from the group containing `from` through the group containing
	/// `to`, both in microseconds on the source clock.
	pub async fn span(&self, from: u64, to: u64) -> Result<Reader, Error> {
		let from = self.key(from)?;
		let to = self.key(to)?.max(from);
		let range = Range::from(Start::Time(from))
			.with_end(to)
			.with_priority(hang::catalog::PRIORITY.audio)
			.with_order(Order::Ascending);
		Reader::open(self, Subscription::default().with_ranges([range])).await
	}

	/// The newest source group's start, in microseconds, or `None` once the track ended.
	pub async fn edge(&self) -> Result<Option<u64>, Error> {
		let mut track = self.broadcast.track(&self.track)?;
		let largest = match track.poll_largest(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Some(largest)) => Some(largest),
			// An idle feed reports no largest, and a copy the origin dropped reports none: join at
			// the newest group so the source says where its audio reaches.
			_ => {
				let range = Range::from(Start::LATEST).with_priority(hang::catalog::PRIORITY.audio);
				let mut subscriber = track.subscribe(Subscription::default().with_ranges([range])).await?;
				subscriber.largest().await
			}
		};
		let Some(largest) = largest else {
			return Ok(None);
		};
		let micros = moq_net::Timestamp::new(largest.group, self.scale)?.convert(hang::container::TIMESCALE)?;
		Ok(Some(micros.value()))
	}

	/// `micros` as a key in the source track's timescale.
	fn key(&self, micros: u64) -> Result<u64, Error> {
		Ok(moq_net::Timestamp::from_micros(micros)?.convert(self.scale)?.value())
	}
}

/// The first audio rendition local to the source broadcast that this host decodes.
pub(crate) fn choose(audio: &Audio) -> Option<(String, AudioConfig)> {
	let config = moq_audio::decode::Config::default();
	audio
		.renditions
		.iter()
		.filter(|(_, rendition)| rendition.broadcast.is_none())
		.find(|(_, rendition)| moq_audio::decode::Decoder::new(rendition, &config).is_ok())
		.map(|(name, rendition)| (name.clone(), rendition.clone()))
}

/// Mono 16-bit audio decoded from one stretch of source groups.
pub(crate) struct Chunk {
	/// Where the first sample sits on the source clock, in microseconds.
	pub timestamp: u64,
	/// Mono signed 16-bit little-endian samples at the source rate.
	pub samples: Bytes,
	/// Audio the read skipped lies between this chunk and the one before it.
	pub skipped: bool,
}

impl Chunk {
	/// How many samples it holds.
	pub fn len(&self) -> u64 {
		(self.samples.len() / 2) as u64
	}
}

/// Reads one source subscription, decoding each packet to mono samples.
pub(crate) struct Reader {
	groups: moq_net::track::Ordered,
	group: Option<moq_net::group::Consumer>,
	container: moq_mux::catalog::hang::Wire,
	decoder: moq_audio::decode::Decoder,
	channels: usize,
	rate: u32,
	scale: moq_net::Timescale,
	/// Decoded chunks not yet returned, from a packet that decoded to several outputs.
	ready: std::collections::VecDeque<Chunk>,
	/// Source audio this read gave up on, in microseconds, which it never heard.
	skipped: Vec<std::ops::Range<u64>>,
	/// Where a gap still running starts: it ends where the next group read starts.
	gap: Option<u64>,
	/// Where the audio decoded so far ends, in microseconds.
	end: u64,
	/// Whether a chunk was returned yet, so a skip before the first one breaks nothing.
	started: bool,
	/// Audio was skipped since the last chunk returned.
	broke: bool,
}

impl Reader {
	async fn open(source: &Source, subscription: Subscription) -> Result<Self, Error> {
		let track = source.broadcast.track(&source.track)?;
		let groups = track.subscribe(subscription).await?.ordered();
		let decoder = moq_audio::decode::Decoder::new(&source.config, &moq_audio::decode::Config::default())?;
		Ok(Self {
			groups,
			group: None,
			container: moq_mux::catalog::hang::Wire::try_from(&source.config)?,
			channels: decoder.layout().channels() as usize,
			rate: decoder.sample_rate(),
			scale: source.scale,
			decoder,
			ready: Default::default(),
			skipped: Vec::new(),
			gap: None,
			end: 0,
			started: false,
			broke: false,
		})
	}

	/// The source audio this read skipped before `end`, in microseconds, oldest first: groups it
	/// gave up on, which a later read may still get.
	pub fn skipped(&self, end: u64) -> impl Iterator<Item = std::ops::Range<u64>> + '_ {
		self.skipped.iter().cloned().chain(self.gap.map(|start| start..end))
	}

	/// Forget the skipped audio ending by `end`, which the caller has accounted for.
	pub fn forget(&mut self, end: u64) {
		self.skipped.retain(|skipped| skipped.end > end);
	}

	/// A group key in microseconds.
	fn micros(&self, key: u64) -> Result<u64, Error> {
		Ok(moq_net::Timestamp::new(key, self.scale)?
			.convert(hang::container::TIMESCALE)?
			.value())
	}

	/// The sample rate it decodes at, which the backend is sent.
	pub fn rate(&self) -> u32 {
		self.rate
	}

	/// The next decoded chunk, or `None` once the subscription ends.
	pub async fn next(&mut self) -> Result<Option<Chunk>, Error> {
		loop {
			if let Some(mut chunk) = self.ready.pop_front() {
				let broke = std::mem::take(&mut self.broke);
				chunk.skipped = self.started && broke;
				self.started = true;
				return Ok(Some(chunk));
			}
			let Some(group) = &mut self.group else {
				match self.groups.next_item().await? {
					Some(moq_net::track::Item::Group(group)) => {
						// A group cut short after its last frame lost nothing.
						if let Some(start) = self.gap.take()
							&& let end = self.micros(group.start)?
							&& end > start
						{
							self.skipped.push(start..end);
							self.broke = true;
						}
						self.group = Some(group);
					}
					Some(moq_net::track::Item::Gap { range, .. }) => {
						if self.gap.is_none() {
							self.gap = Some(self.micros(range.start)?);
						}
					}
					Some(_) => {}
					None => return Ok(None),
				}
				continue;
			};
			let key = group.start;
			let frame = match group.read_frame().await {
				Ok(Some(frame)) => frame,
				Ok(None) => {
					self.group = None;
					continue;
				}
				// A group cut short, as by a reset or expiring mid-read, is a gap from where its
				// audio stopped: the read goes on with the next group.
				Err(err) => {
					tracing::debug!(%err, "source group cut short");
					let start = self.micros(key)?.max(self.end);
					self.gap.get_or_insert(start);
					self.group = None;
					continue;
				}
			};
			for frame in self.container.decode(frame)? {
				// An endpoint marker bounds the media before it and carries none.
				if self.container.end(&frame).is_some() || frame.payload.is_empty() {
					continue;
				}
				let mut timestamp = frame.timestamp.convert(hang::container::TIMESCALE)?.value();
				self.decoder.decode(&frame.payload)?;
				while let Some(decoded) = self.decoder.receive()? {
					let samples = mono(&decoded.samples, self.channels);
					let len = (samples.len() / 2) as u64;
					self.ready.push_back(Chunk {
						timestamp,
						samples,
						skipped: false,
					});
					timestamp += len * 1_000_000 / u64::from(self.rate);
					self.end = self.end.max(timestamp);
				}
			}
		}
	}
}

/// Interleaved `f32` samples of `channels` channels, averaged to mono signed 16-bit little-endian.
fn mono(samples: &[f32], channels: usize) -> Bytes {
	let channels = channels.max(1);
	let mut out = BytesMut::with_capacity(samples.len() / channels * 2);
	for frame in samples.chunks_exact(channels) {
		let sum: f32 = frame.iter().sum();
		let sample = (sum / channels as f32).clamp(-1.0, 1.0);
		out.put_i16_le((sample * f32::from(i16::MAX)) as i16);
	}
	out.freeze()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn stereo_averages_to_mono() {
		let samples = mono(&[1.0, 0.0, -1.0, -1.0, 2.0, 2.0], 2);
		let values: Vec<i16> = samples
			.as_chunks::<2>()
			.0
			.iter()
			.map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
			.collect();
		assert_eq!(values, vec![i16::MAX / 2, -i16::MAX, i16::MAX]);
	}
}
