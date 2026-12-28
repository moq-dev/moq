//! Packet clocks are independent of group cuts. A decoder can hold PCM past
//! a packet, and a converter or encoder can hold it past a group.

use std::ops::Range;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use hang::catalog::AudioConfig;
use moq_audio::{Converter, decode, encode};
use moq_mux::container::Container as _;
use moq_net::{TimeOverflow, Timescale, Timestamp};
use tokio::sync::broadcast::Sender;

use super::Target;
use crate::Error;
use crate::feed::{Item, Source};
use crate::rung::{Fetched, Live, Media, Rung, Writing, fetch_frame};

// Keep consecutive packets within playback’s 1001 µs continuity tolerance.
const MAX_SHIFT_STEP_US: i128 = 500;

/// An absolute sample clock. Rounding each frame duration independently drifts at 44.1 kHz.
struct Clock {
	at: Timestamp,
	// A slow source clock can move the extrapolated origin below zero
	// even while every packet is well past it.
	shift: i128,
	pending_shift: i128,
	frames: u64,
	rate: u32,
}

impl Clock {
	fn new(at: Timestamp, rate: u32) -> Self {
		Self {
			at,
			shift: 0,
			pending_shift: 0,
			frames: 0,
			rate,
		}
	}

	fn origin(&self) -> i128 {
		i128::from(self.at.value()) + self.shift
	}

	fn time(&self) -> Result<Timestamp, Error> {
		let offset = Timestamp::from_scale(self.frames, self.rate.into())?.convert(Timescale::MICRO)?;
		let micros = u64::try_from(self.origin() + i128::from(offset.value())).map_err(|_| TimeOverflow)?;
		Ok(Timestamp::from_micros(micros)?)
	}

	fn advance(&mut self, frames: usize) -> Result<(), Error> {
		self.frames = self.frames.checked_add(frames as u64).ok_or(TimeOverflow)?;
		Ok(())
	}

	fn alignment(&self, frame: usize, delay: u64) -> u64 {
		let residual = (delay % frame as u64 * 1_000_000).div_ceil(u64::from(self.rate));
		residual.saturating_sub(self.at.value())
	}

	fn stop(&self, frames: u64, frame: usize, delay: u64, end: Option<Timestamp>) -> Result<Timestamp, Error> {
		let stop = Clock {
			frames,
			shift: self.shift + self.pending_shift,
			..*self
		}
		.time()?;
		// Clamp in source time before moving the endpoint with the packets.
		let stop = end.filter(|end| *end < stop).unwrap_or(stop);
		Ok(stop.checked_add(Timestamp::from_micros(self.alignment(frame, delay))?)?)
	}

	fn packet_time(&mut self, frame: usize, delay: u64) -> Result<Option<Timestamp>, Error> {
		let start = self.frames;
		self.advance(frame)?;
		// AudioToolbox can return whole packets of priming before the first
		// sample. Drop those, fold only the residual delay, and shift the whole
		// packet clock together if even that residual would precede zero.
		if self.frames <= delay {
			return Ok(None);
		}
		let step = self.pending_shift.clamp(-MAX_SHIFT_STEP_US, MAX_SHIFT_STEP_US);
		self.shift += step;
		self.pending_shift -= step;
		let base = self.origin() + i128::from(self.alignment(frame, delay));
		let offset = ((i128::from(start) - i128::from(delay)) * 1_000_000).div_euclid(i128::from(self.rate));
		let micros = u64::try_from((base + offset).max(0)).map_err(|_| TimeOverflow)?;
		Ok(Some(Timestamp::from_micros(micros)?))
	}
}

#[derive(Clone)]
pub(crate) enum Pcm {
	Samples(Timestamp, Arc<[f32]>),
	Shift(i128),
	Reset,
	End(Timestamp),
}

pub(crate) struct Decoder {
	codec: decode::Decoder,
	clock: Option<Clock>,
	// Packet spacing includes any pre-skip removed by the decoder. Output above
	// counts only real samples, so these are deliberately different clocks.
	expected: Option<PacketClock>,
	terminal: Option<Timestamp>,
	// MP4 can shorten the last AAC sample below a full access unit. Legacy
	// transport retains that bound only on GROUP_END, after the packet.
	aac: bool,
	held: Option<Vec<f32>>,
	end: Option<Timestamp>,
}

struct PacketClock {
	// Compare adjacent packets for a break, and elapsed samples for drift.
	next: Timestamp,
	sampled: Clock,
}

impl Decoder {
	fn new(config: &AudioConfig) -> Result<Self, Error> {
		Ok(Self {
			codec: decode::Decoder::new(config, &decode::Config::new())?,
			clock: None,
			expected: None,
			terminal: None,
			aac: matches!(config.codec, hang::catalog::AudioCodec::AAC(_)),
			held: None,
			end: None,
		})
	}

	fn push(
		&mut self,
		frame: moq_mux::container::Frame,
		emit: &mut impl FnMut(Pcm) -> Result<(), Error>,
	) -> Result<(), Error> {
		self.end = None;
		self.release(None, emit)?;
		let at = frame.timestamp.convert(Timescale::MICRO)?;
		if frame.payload.is_empty() {
			// A legacy audio endpoint precedes the last (padded) packets in its group.
			self.terminal = Some(at);
			return Ok(());
		}
		// Legacy ingests may have been quantized to milliseconds. As in the audio
		// consumer, allow one such tick and one rounding unit, less than one Opus packet.
		if self.terminal.is_none()
			&& let Some(expected) = &mut self.expected
		{
			if expected.next.value().abs_diff(at.value()) > 1001 {
				self.reset()?;
				emit(Pcm::Reset)?;
			} else {
				// Follow slow drift without losing prediction or buffered samples.
				let shift = i128::from(at.value()) - i128::from(expected.sampled.time()?.value());
				if shift.abs() > 1001 {
					expected.sampled.shift += shift;
					if let Some(clock) = &mut self.clock {
						clock.shift += shift;
					}
					emit(Pcm::Shift(shift))?;
				}
			}
		}
		let rate = self.codec.sample_rate();
		self.clock.get_or_insert_with(|| Clock::new(at, rate));
		self.codec.decode(&frame.payload)?;
		let frames = self.receive(emit)?;
		let duration = match frame.duration {
			Some(duration) => Some(duration),
			None if frames > 0 => Some(Timestamp::from_scale(frames, rate.into())?),
			None => None,
		};
		self.expected = if let Some(duration) = duration {
			let mut sampled = self.expected.take().map_or_else(|| Clock::new(at, rate), |p| p.sampled);
			let samples = (duration.as_nanos()? * u128::from(rate) + 500_000_000) / 1_000_000_000;
			sampled.advance(usize::try_from(samples).map_err(|_| TimeOverflow)?)?;
			Some(PacketClock {
				next: at.checked_add(duration.convert(Timescale::MICRO)?)?,
				sampled,
			})
		} else {
			None
		};
		Ok(())
	}

	fn receive(&mut self, emit: &mut impl FnMut(Pcm) -> Result<(), Error>) -> Result<u64, Error> {
		let channels = self.codec.layout().channels() as usize;
		let mut frames = 0;
		while let Some(decoded) = self.codec.receive()? {
			self.release(None, emit)?;
			frames += (decoded.samples.len() / channels) as u64;
			self.held = Some(decoded.samples);
			if !self.aac {
				self.release(None, emit)?;
			}
		}
		Ok(frames)
	}

	fn release(
		&mut self,
		end: Option<Timestamp>,
		emit: &mut impl FnMut(Pcm) -> Result<(), Error>,
	) -> Result<(), Error> {
		let Some(mut samples) = self.held.take() else {
			return Ok(());
		};
		let clock = self.clock.as_mut().expect("decoded input has a clock");
		let channels = self.codec.layout().channels() as usize;
		if let Some(end) = self.terminal.or(end) {
			let micros = (i128::from(end.convert(Timescale::MICRO)?.value()) - clock.origin()).max(0) as u128;
			let total = (micros * u128::from(clock.rate) + 500_000) / 1_000_000;
			let left = total.saturating_sub(clock.frames.into());
			if left < (samples.len() / channels) as u128 {
				samples.truncate(left as usize * channels);
			}
		}
		if !samples.is_empty() {
			let at = clock.time()?;
			clock.advance(samples.len() / channels)?;
			emit(Pcm::Samples(at, samples.into()))?;
		}
		Ok(())
	}

	fn finish(&mut self, emit: &mut impl FnMut(Pcm) -> Result<(), Error>) -> Result<(), Error> {
		self.codec.flush()?;
		self.receive(emit)?;
		self.release(self.end, emit)?;
		if let Some(end) = self.terminal {
			emit(Pcm::End(end))?;
			self.reset()?;
		}
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.codec.reset()?;
		self.clock = None;
		self.expected = None;
		self.terminal = None;
		self.end = None;
		self.held = None;
		Ok(())
	}
}

fn publish(sender: &Sender<Item<Pcm>>) -> impl FnMut(Pcm) -> Result<(), Error> {
	|frame| {
		let _ = sender.send(Item::Frame { frame, ready: None });
		Ok(())
	}
}

impl Source for AudioConfig {
	type Options = ();
	type Decoder = Decoder;
	type Frame = Pcm;
	const CONTINUOUS: bool = true;

	fn wire(&self) -> Result<moq_mux::catalog::hang::Wire, Error> {
		Ok(moq_mux::catalog::hang::Wire::try_from(self)?)
	}

	async fn open(&self, _: &()) -> Result<Decoder, Error> {
		Decoder::new(self)
	}

	async fn decode(
		decoder: &mut Decoder,
		frame: moq_mux::container::Frame,
		_: bool,
		sender: &Sender<Item<Pcm>>,
	) -> Result<(), Error> {
		decoder.push(frame, &mut publish(sender))?;
		// A cached group can contain hundreds of packets ready in one poll.
		// Let attached rungs run before the live channel overwrites its head.
		tokio::task::yield_now().await;
		Ok(())
	}

	async fn boundary(
		decoder: &mut Decoder,
		end: Option<(u64, Option<Timestamp>)>,
		sender: &Sender<Item<Pcm>>,
	) -> Result<(), Error> {
		let end = end.and_then(|(_, time)| time);
		decoder.end = end;
		decoder.release(end, &mut publish(sender))?;
		if decoder.terminal.is_some() {
			decoder.finish(&mut publish(sender))?;
		}
		Ok(())
	}

	fn finish(decoder: &mut Decoder, sender: &Sender<Item<Pcm>>) -> Result<(), Error> {
		decoder.finish(&mut publish(sender))
	}

	async fn lost(decoder: &mut Decoder, _: &Sender<Item<Pcm>>) -> Result<(), Error> {
		decoder.reset()
	}
}

/// The source group key is the transport timestamp of frame zero. The legacy
/// prefix carries each packet's own PTS, including a partial frame begun before
/// the cut. A terminal packet rides at its marker, so padding extends no group.
struct Output<'a> {
	group: &'a mut Writing,
	claims: Option<&'a moq_net::track::Requests>,
	scale: Timescale,
}

impl Output<'_> {
	fn write(&mut self, timestamp: Timestamp, payload: Bytes, terminal: bool) -> Result<(), Error> {
		let mut buf = BytesMut::with_capacity(8 + payload.len());
		hang::container::Frame { timestamp, payload }.encode(&mut buf)?;
		let start = Timestamp::new(self.group.1, self.scale)?;
		let latest = self.group.0.as_ref().and_then(|group| group.latest());
		let transport = match latest {
			None => start,
			Some(last) if terminal || timestamp < last => last,
			Some(_) => timestamp,
		};
		let frame = moq_net::frame::Frame::new(transport, buf.freeze());
		if let Some(group) = &mut self.group.0 {
			group.write_frame(frame)?;
		} else if let Some(claims) = self.claims {
			self.group.0 = claims.claim_group(frame)?;
		}
		Ok(())
	}
}

struct Encoder {
	converter: Converter,
	codec: encode::Encoder,
	pending: Vec<f32>,
	clock: Option<Clock>,
}

impl Encoder {
	fn new(target: &Target) -> Result<Self, Error> {
		let config = &target.config;
		Ok(Self {
			converter: Converter::new(
				target.input.rate,
				target.input.layout,
				config.sample_rate,
				config.layout,
			)?,
			codec: encode::Encoder::new(config)?,
			pending: Vec::new(),
			clock: None,
		})
	}

	fn reset(&mut self) {
		self.converter.reset();
		self.pending.clear();
		self.codec.reset();
		self.clock = None;
	}

	fn samples(&mut self, at: Timestamp, samples: &[f32], out: &mut Output<'_>) -> Result<(), Error> {
		let rate = self.codec.codec_rate();
		self.clock.get_or_insert_with(|| Clock::new(at, rate));
		self.pending.extend_from_slice(&self.converter.process(samples)?);
		self.full(out)
	}

	fn full(&mut self, out: &mut Output<'_>) -> Result<(), Error> {
		let size = self.codec.frame_size() * self.codec.codec_channels() as usize;
		let mut used = 0;
		while self.pending.len() - used >= size {
			self.codec.encode(&self.pending[used..used + size])?;
			used += size;
			while let Some(packet) = self.codec.receive()? {
				Self::packet(
					self.clock.as_mut().expect("encoded input has a clock"),
					self.codec.frame_size(),
					self.codec.unsignaled_delay() as u64,
					packet,
					out,
					false,
				)?;
			}
		}
		self.pending.drain(..used);
		Ok(())
	}

	fn packet(
		clock: &mut Clock,
		frame: usize,
		delay: u64,
		packet: encode::Encoded,
		out: &mut Output<'_>,
		terminal: bool,
	) -> Result<(), Error> {
		if let Some(timestamp) = clock.packet_time(frame, delay)? {
			out.write(timestamp, packet.payload, terminal)?;
		}
		Ok(())
	}

	fn finish(mut self, out: &mut Output<'_>, end: Option<Timestamp>) -> Result<(), Error> {
		self.pending.extend(self.converter.drain()?);
		self.full(out)?;
		let Some(mut clock) = self.clock else {
			if let Some(end) = end {
				out.write(end, Bytes::new(), true)?;
			}
			return Ok(());
		};
		let frame = self.codec.frame_size();
		let unsignaled = self.codec.unsignaled_delay() as u64;
		let delay = self.codec.delay() as u64;
		let finish = self.codec.finish(&self.pending)?;
		let frames = clock.frames + finish.packets().len() as u64 * frame as u64;
		let real = frames.saturating_sub(delay + finish.discard_padding() as u64);
		let packets = finish.into_packets();
		let stop = clock.stop(real, frame, unsignaled, end)?;
		if !packets.is_empty() || end.is_some() {
			out.write(stop, Bytes::new(), true)?;
		}
		for packet in packets {
			Self::packet(&mut clock, frame, unsignaled, packet, out, true)?;
		}
		Ok(())
	}
}

#[derive(Default)]
struct Stream(Option<Encoder>);

impl Stream {
	fn push(&mut self, target: &Target, frame: Pcm, out: &mut Output<'_>) -> Result<(), Error> {
		match frame {
			Pcm::Shift(delta) => {
				if let Some(clock) = self.0.as_mut().and_then(|encoder| encoder.clock.as_mut()) {
					clock.pending_shift += delta;
				}
			}
			Pcm::Reset => {
				if let Some(encoder) = &mut self.0 {
					encoder.reset();
				}
			}
			Pcm::End(end) if self.0.is_none() => out.write(end, Bytes::new(), true)?,
			Pcm::End(end) => self.finish(out, Some(end))?,
			Pcm::Samples(at, samples) => {
				let encoder = match &mut self.0 {
					Some(encoder) => encoder,
					None => self.0.insert(Encoder::new(target)?),
				};
				encoder.samples(at, &samples, out)?;
			}
		}
		Ok(())
	}

	fn finish(&mut self, out: &mut Output<'_>, end: Option<Timestamp>) -> Result<(), Error> {
		if let Some(encoder) = self.0.take() {
			encoder.finish(out, end)?;
		}
		Ok(())
	}
}

#[derive(Default)]
pub(super) struct Session {
	stream: Stream,
	live_span_open: bool,
	// Hold only the most recent completed group until we know whether the
	// stream continued or its final drain belongs to this group.
	tail: Option<(Writing, Option<u64>)>,
}

impl Session {
	fn close(live: &mut Live<'_, Target>, drain: bool) -> Result<(), Error> {
		let Some((mut group, end)) = live.session.tail.take() else {
			return Ok(());
		};
		if drain {
			let mut out = Output {
				group: &mut group,
				claims: Some(live.claims),
				scale: live.rung.scale,
			};
			let stop = end
				.map(|end| Timestamp::new(end, live.rung.scale)?.convert(Timescale::MICRO))
				.transpose()?;
			live.session.stream.finish(&mut out, stop)?;
		}
		if group.0.is_none() && !live.claims.has_group(group.1) {
			// The codec has no packet for this short group. Its samples remain
			// in the continuous stream, and an ordered reader can move on.
			let next = group.1.saturating_add(1);
			live.claims.skip_groups(group.1..end.unwrap_or(next).max(next));
		}
		group.close(end)?;
		Ok(())
	}
}

impl Media for Target {
	type Source = AudioConfig;
	type Session = Session;
	const PRIORITY: i8 = hang::catalog::PRIORITY.audio;

	fn sessions(&self) -> Option<&crate::Sessions> {
		None
	}

	fn sealed_span(&self, key: u64) -> Option<Range<u64>> {
		self.history.lock().unwrap().sealed_span(key)
	}

	fn start(&self, _: Option<tokio::sync::OwnedSemaphorePermit>) -> Result<Session, Error> {
		Ok(Session::default())
	}

	async fn item(live: &mut Live<'_, Self>, item: Item<Pcm>) -> Result<(), Error> {
		match item {
			Item::Group(start) => {
				let fresh = live
					.rung
					.media
					.history
					.lock()
					.unwrap()
					.begin(start, live.session.live_span_open);
				Session::close(live, !fresh)?;
				live.session.live_span_open = fresh;
				if fresh {
					live.current = Some(Writing(None, start));
				}
			}
			Item::Frame { frame, .. } => {
				// A platform decoder may release its final packets after the last group end.
				let Some(group) = live
					.current
					.as_mut()
					.or_else(|| live.session.tail.as_mut().map(|(group, _)| group))
				else {
					return Ok(());
				};
				let mut out = Output {
					group,
					claims: Some(live.claims),
					scale: live.rung.scale,
				};
				live.session.stream.push(&live.rung.media, frame, &mut out)?;
			}
			Item::End(end) => {
				if let Some(group) = live.current.take() {
					if let Some(end) = end {
						live.rung.media.history.lock().unwrap().extend_end(end);
					}
					if live.session.stream.0.is_none() && group.0.is_some() {
						// An explicit terminal already drained everything. A mute may
						// have no successor to release the group for a long time.
						group.close(end)?;
					} else {
						live.session.tail = Some((group, end));
					}
				}
			}
			Item::Lost => {
				live.session.live_span_open = false;
				Session::close(live, false)?;
				if let Some(group) = live.current.take() {
					group.abort();
				}
				live.session.stream = Stream::default();
			}
			Item::Finished => {
				live.session.live_span_open = false;
				Session::close(live, true)?;
			}
			// A skip describes unoccupied keys, which need not be a hole in PCM.
			// The decoder detects a media gap from the next packet's timestamp.
			Item::Skip(_) => {}
		}
		Ok(())
	}

	async fn fetch(
		rung: &Rung<Self>,
		fill: &moq_net::track::FillGroups,
		mut source: moq_net::group::Consumer,
		sequence: u64,
	) -> Result<(), Error> {
		let target = &rung.media;
		if !fill.is_wanted(sequence) {
			return Ok(());
		}
		let container = target.input.config.wire()?;
		let mut decoder = Decoder::new(&target.input.config)?;
		let mut stream = Stream::default();
		let mut group = {
			// A time start may resolve below the requested key. Also recheck
			// after lookup in case live won the key while we were waiting.
			let mut history = target.history.lock().unwrap();
			if history.sealed_span(source.start).is_some() {
				fill.refuse_groups(
					sequence..sequence + 1,
					moq_net::Error::Stream(moq_net::StreamError::NotFound),
				);
				return Ok(());
			}
			let Some(group) = fill.accept(source.start, None)? else {
				return Ok(());
			};
			history.last_fill = history.last_fill.max(Some(source.start));
			Writing(Some(group), source.start)
		};
		let demand = group.demand();
		let mut out = Output {
			group: &mut group,
			claims: None,
			scale: rung.scale,
		};
		let mut emit = |frame| stream.push(target, frame, &mut out);
		loop {
			let wire = match fetch_frame(&mut source, &demand).await? {
				Fetched::Frame(wire) => wire,
				Fetched::End => break,
				Fetched::Stalled => {
					group.abort();
					return Ok(());
				}
			};
			for frame in container.decode(wire)? {
				decoder.push(frame, &mut emit)?;
			}
		}
		let stop = source
			.end()
			.map(|end| Timestamp::new(end, rung.scale)?.convert(Timescale::MICRO))
			.transpose()?;
		decoder.end = stop;
		decoder.finish(&mut emit)?;
		stream.finish(&mut out, stop)?;
		Ok(group.close(source.end())?)
	}
}

#[cfg(test)]
mod test;
