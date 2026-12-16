//! Raw-audio import/export via [`moq_audio`].
//!
//! Sibling to `moq_publish_media_*` / `moq_consume_audio`
//! (those handle already-encoded frames). These functions accept and
//! return raw PCM, with Opus encode/decode happening inside the FFI
//! boundary.
//!
//! Format / sample rate / channel count are fixed at producer or
//! consumer construction via [`moq_audio_encoder_input`] /
//! [`moq_audio_encoder_output`] / [`moq_audio_decoder_output`], so
//! each [`moq_audio_frame`] carries only payload bytes and a
//! timestamp.

use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::decode::Read;
use crate::ffi::OnStatus;
use crate::{moq_decode_gap, moq_decode_read_kind, moq_decode_start, moq_timestamp};

use crate::task::Task;
use crate::{Error, Id, NonZeroSlab, Shared, State, ffi};

// ---- C-visible types ----

/// Raw PCM sample layout, mirroring WebCodecs `AudioData.format`.
///
/// The enum is exposed in the C header for readability, but ABI
/// fields/parameters that carry it are typed `u32`. A C caller
/// passing an unknown discriminant gets `Error::InvalidCode` instead
/// of UB.
///
/// <https://developer.mozilla.org/en-US/docs/Web/API/AudioData/format>
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_audio_sample_format {
	/// Unsigned 8-bit PCM samples, interleaved by channel.
	MOQ_AUDIO_SAMPLE_FORMAT_U8 = 0,
	/// Signed 16-bit PCM samples, interleaved by channel.
	MOQ_AUDIO_SAMPLE_FORMAT_S16 = 1,
	/// Signed 32-bit PCM samples, interleaved by channel.
	MOQ_AUDIO_SAMPLE_FORMAT_S32 = 2,
	/// 32-bit floating-point PCM samples, interleaved by channel.
	MOQ_AUDIO_SAMPLE_FORMAT_F32 = 3,
	/// Unsigned 8-bit PCM samples, one plane per channel.
	MOQ_AUDIO_SAMPLE_FORMAT_U8_PLANAR = 4,
	/// Signed 16-bit PCM samples, one plane per channel.
	MOQ_AUDIO_SAMPLE_FORMAT_S16_PLANAR = 5,
	/// Signed 32-bit PCM samples, one plane per channel.
	MOQ_AUDIO_SAMPLE_FORMAT_S32_PLANAR = 6,
	/// 32-bit floating-point PCM samples, one plane per channel.
	MOQ_AUDIO_SAMPLE_FORMAT_F32_PLANAR = 7,
}

fn audio_format_from_u32(value: u32) -> Result<moq_audio::Format, Error> {
	use moq_audio::Format;
	Ok(match value {
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_U8 as u32 => Format::U8,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_S16 as u32 => Format::S16,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_S32 as u32 => Format::S32,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32 => Format::F32,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_U8_PLANAR as u32 => Format::U8Planar,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_S16_PLANAR as u32 => Format::S16Planar,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_S32_PLANAR as u32 => Format::S32Planar,
		v if v == moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32_PLANAR as u32 => Format::F32Planar,
		_ => return Err(Error::InvalidCode),
	})
}

/// PCM layout the caller hands to [`moq_encode_audio_frame`].
#[repr(C)]
pub struct moq_audio_encoder_input {
	/// `moq_audio_sample_format` discriminant.
	pub format: u32,
	/// The number of PCM samples per second.
	pub sample_rate: u32,
	/// The channel count, which also names the speaker layout by the
	/// WAVE convention: 1 mono, 2 stereo, 3 2.1, 4 quad, 5 5.0, 6 5.1, 7 6.1,
	/// 8 7.1, in front left, front right, center, LFE, back, side order.
	pub channels: u32,
}

/// Output audio codec for [`moq_encode_audio`].
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_audio_codec {
	/// Opus (RFC 6716).
	MOQ_AUDIO_CODEC_OPUS = 0,
	/// Uncompressed interleaved little-endian 32-bit float PCM.
	MOQ_AUDIO_CODEC_PCM = 1,
	/// AAC-LC (`mp4a.40.2`), through the platform's encoder, so a host without one refuses it.
	MOQ_AUDIO_CODEC_AAC = 2,
}

pub(crate) fn audio_codec_from_u32(value: u32) -> Result<moq_audio::encode::Codec, Error> {
	use moq_audio::encode::Codec;
	Ok(match value {
		v if v == moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32 => Codec::Opus,
		v if v == moq_audio_codec::MOQ_AUDIO_CODEC_PCM as u32 => Codec::Pcm,
		v if v == moq_audio_codec::MOQ_AUDIO_CODEC_AAC as u32 => Codec::Aac,
		_ => return Err(Error::InvalidCode),
	})
}

/// Codec-side configuration for [`moq_encode_audio`]. Every knob spells "unset" as 0;
/// `sample_rate` / `channels` = 0 match the input, snapping the rate up to a
/// libopus-supported value if necessary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_audio_encoder_output {
	/// `moq_audio_codec` discriminant.
	pub codec: u32,
	/// 0 = derive from input.
	pub sample_rate: u32,
	/// 0 = derive from input.
	pub channels: u32,
	/// Target bitrate in bits per second. 0 = the codec's default.
	pub bitrate: u64,
	/// Encoded frame duration in microseconds. Opus accepts exactly
	/// 2500/5000/10000/20000/40000/60000 us. 0 = the codec's default: 20 ms for
	/// Opus, which matches the JS publish path, and 1024 samples for AAC.
	pub frame_duration_us: u64,
}

/// Rate control for [`moq_encode_audio`].
///
/// NULL or zeroed reserves no bandwidth share. New fields always append, so a zeroed struct
/// keeps meaning the defaults.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_audio_encode_options {
	/// A handle from [`crate::moq_session_allocator`] the encoder reserves its bitrate
	/// against, or 0 to leave the configured bitrate unclaimed.
	pub bandwidth: u32,
}

/// PCM layout the caller wants out of [`moq_decode_audio`].
#[repr(C)]
pub struct moq_audio_decoder_output {
	/// The moq_audio_sample_format discriminant.
	pub format: u32,
	/// 0 = deliver at the codec's native sample rate.
	pub sample_rate: u32,
	/// 0 = deliver at the codec's native channel count. A count names its
	/// layout as `moq_audio_encoder_input.channels` describes, and the decoder
	/// remixes to it.
	pub channels: u32,
	/// How far behind the live edge to play. Same knob as `moq_consume_audio`'s
	/// `delay`. A stated `min_us` floors the playout delay, which is otherwise measured
	/// from arrival timing, and sets where a cold join starts. `max_us` bounds
	/// group staleness and adds no buffering. Zeroed: a `MOQ_DECODE_START_LATEST`
	/// join reaches back by the estimate's cold start plus the warmup, and skips
	/// aggressively (the moq-mux default).
	pub delay: crate::api::moq_delay,
	/// Zero selects `MOQ_DECODE_START_OLDEST`, reaching back by `delay.max_us` plus audio warmup.
	/// To decode every cached group, set `delay.max_unlimited = true` and leave
	/// `delay.min_stated` false. Live players use `MOQ_DECODE_START_LATEST`.
	pub start: u32,
	/// Hold exactly `delay.min_us` as the playout delay. False measures it from arrival
	/// timing, never below `delay.min_us`, and reports it in each read's `delay_us`.
	pub fixed: bool,
}

/// One audio frame: payload bytes plus a presentation timestamp.
///
/// `data` is owned by the consume slab (see
/// [`moq_decode_audio_read_free`]) or borrowed by the publish call
/// (the publisher copies before returning).
#[repr(C)]
pub struct moq_audio_frame {
	/// The presentation timestamp.
	pub timestamp: moq_timestamp,
	/// The raw frame bytes in the configured layout.
	pub data: *const u8,
	/// The length in bytes of `data`.
	pub data_size: usize,
}

/// One read from [`moq_decode_audio`]: decoded PCM, or a break in it. `kind` says which
/// field is filled; the others are zeroed.
#[repr(C)]
pub struct moq_audio_read {
	/// Which kind of read this is.
	pub kind: moq_decode_read_kind,
	/// The decoded PCM, for [moq_decode_read_kind::MOQ_DECODE_READ_FRAME].
	pub frame: moq_audio_frame,
	/// The lost span, for [moq_decode_read_kind::MOQ_DECODE_READ_GAP]. What follows does
	/// not continue what came before.
	pub gap: moq_decode_gap,
	/// Where the stopped encoder's media stops, for
	/// [moq_decode_read_kind::MOQ_DECODE_READ_END]. Frames that follow and start before it
	/// are the stopped encoder's remaining media; the first at or past it comes from a fresh
	/// encoder.
	pub end: moq_timestamp,
	/// The playout delay in microseconds to hold ahead of the playhead when this read was
	/// delivered: `delay.min`, or unless `fixed`, the estimate from every frame read so far.
	/// The estimate measures when each read is delivered, so handle reads promptly and let
	/// the playback buffer absorb the jitter, rather than pacing them to the speaker.
	pub delay_us: u64,
}

// ---- State extensions (used internally by lib.rs) ----

/// An audio producer, shared so the Opus encode in `write` runs with the global
/// lock released. See [`Shared`].
pub(crate) struct AudioEncoder {
	producer: moq_audio::encode::Producer,
	reservation: Option<Arc<moq_net::bandwidth::Reservation>>,
	children: crate::publish::Children,
}

type AudioProducer = Shared<AudioEncoder>;

/// Resolved PCM output for a delivered audio read.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_audio_read_format {
	/// Samples per second per channel, after resampling.
	pub sample_rate: u32,
	/// Channel count after remixing. Native layouts can share a count.
	pub channels: u32,
}

struct AudioRead {
	read: Read<moq_audio::Frame>,
	delay: std::time::Duration,
	format: moq_audio_read_format,
}

#[derive(Default)]
/// The audio encoder, decoder, and decoded frame handle tables.
pub struct Audio {
	producers: NonZeroSlab<AudioProducer>,
	consumer_tasks: NonZeroSlab<Task>,
	reads: NonZeroSlab<AudioRead>,
}

impl Audio {
	/// Encode PCM frames into an audio track and return its handle.
	pub fn publish(
		&mut self,
		target: crate::publish::Target<'_>,
		opened: moq_audio::encode::Opened,
		options: &moq_audio::encode::Options,
		reserve: bool,
	) -> Result<Id, Error> {
		let producer = opened.publish(target.producer, target.catalog.clone())?;
		self.insert(target.children, producer, options, reserve)
	}

	/// Encode PCM frames onto the track a subscriber's `request` asks for and return its handle.
	///
	/// An encoder that failed to open rejects the request as not found: this configuration
	/// won't be served.
	pub(crate) fn publish_requested(
		&mut self,
		requested: crate::publish::Requested,
		opened: Result<moq_audio::encode::Opened, moq_audio::Error>,
		options: &moq_audio::encode::Options,
		reserve: bool,
	) -> Result<Id, Error> {
		let crate::publish::Requested {
			request,
			catalog,
			children,
		} = requested;
		let producer = match opened {
			Ok(opened) => opened.requested(request, catalog)?,
			Err(err) => {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
				return Err(err.into());
			}
		};
		self.insert(&children, producer, options, reserve)
	}

	fn insert(
		&mut self,
		children: &crate::publish::Children,
		producer: moq_audio::encode::Producer,
		options: &moq_audio::encode::Options,
		reserve: bool,
	) -> Result<Id, Error> {
		let reservation = reserve.then(|| Arc::new(options.bandwidth.reserve(&producer.demand(), producer.bitrate())));
		let encoder = Shared::new(AudioEncoder {
			producer,
			reservation,
			children: children.clone(),
		});
		children.insert(&mut self.producers, encoder, crate::publish::Child::Audio)
	}

	pub(crate) fn reservation(&self, id: Id) -> Result<Option<Arc<moq_net::bandwidth::Reservation>>, Error> {
		Ok(self
			.producer(id)?
			.lock()
			.as_ref()
			.ok_or(Error::MediaNotFound)?
			.reservation
			.clone())
	}

	/// A watch-only handle to the encoded track's subscriber demand.
	pub(crate) fn demand(&self, id: Id) -> Result<moq_net::track::Demand, Error> {
		Ok(self
			.producer(id)?
			.lock()
			.as_ref()
			.ok_or(Error::MediaNotFound)?
			.producer
			.demand())
	}

	/// Resolve a producer handle, so the caller can encode with the global lock
	/// released.
	///
	/// Bind the result before locking it: a temporary [`State`] guard lives to the
	/// end of the statement that created it, so resolving and locking in one
	/// expression would put the encode back under the global lock.
	pub(crate) fn producer(&self, id: Id) -> Result<AudioProducer, Error> {
		self.producers.get(id).cloned().ok_or(Error::MediaNotFound)
	}

	/// Resolve a producer and drop its id, so nothing can be published to it after.
	pub(crate) fn remove(&mut self, id: Id) -> Result<AudioProducer, Error> {
		self.producers.remove(id).ok_or(Error::MediaNotFound)
	}

	/// Decode a rendition and deliver read handles to the callback.
	pub fn consume(
		&mut self,
		rendition: crate::consume::Rendition<hang::catalog::AudioConfig>,
		config: moq_audio::decode::Options,
		on_frame: OnStatus,
	) -> Result<Id, Error> {
		let crate::consume::Rendition {
			broadcast,
			origin,
			config: catalog,
			name,
			driver,
		} = rendition;

		// Decoder setup subscribes (blocking on SUBSCRIBE_OK), so run it
		// inside the task to keep this entrypoint non-blocking.
		self.consumer_tasks.spawn(
			on_frame,
			|state| &mut state.audio.consumer_tasks,
			|mut close| async move {
				driver
					.watch(async move {
						// The rendition may live in a sibling broadcast that is never announced, and
						// SUBSCRIBE_OK may never come, so the close races both steps.
						let setup = async {
							let prepared = moq_audio::decode::Consumer::prepare(&catalog, config)?;
							let binding = crate::consume::Rendition::resolve(broadcast, origin, &catalog)?;
							Ok(prepared.subscribe(&binding, name).await?)
						};
						let Some(consumer) = crate::consume::Consume::until_closed(&mut close, setup).await? else {
							return Ok(());
						};
						Self::run(on_frame, consumer, close).await
					})
					.await
			},
		)
	}

	async fn run(
		callback: OnStatus,
		mut consumer: moq_audio::decode::Consumer,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		let format = moq_audio_read_format {
			sample_rate: consumer.sample_rate(),
			channels: consumer.layout().channels(),
		};
		loop {
			// `biased` so a pending close always wins over a ready read.
			let read = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				read = consumer.read() => match read {
					Ok(Some(moq_audio::decode::Read::Frame(frame))) => Read::Frame(frame),
					Ok(Some(moq_audio::decode::Read::Gap { timestamp, duration, .. })) => Read::gap(timestamp, duration)?,
					Ok(Some(moq_audio::decode::Read::End { end, .. })) => Read::end(end),
					// A read this binding predates carries nothing its callback can report.
					Ok(Some(_)) => continue,
					Ok(None) => return Ok(()),
					Err(err) => return Err(err.into()),
				},
			};

			// Hold the lock only to buffer the read; release it before the callback.
			let read_id = State::lock().audio.reads.insert(AudioRead {
				read,
				delay: consumer.delay(),
				format,
			})?;
			callback.call(Ok(read_id));
		}
	}

	/// Stop decoding and release the consumer handle.
	pub fn consume_close(&mut self, id: Id) -> Result<(), Error> {
		self.consumer_tasks.close(id, Error::TrackNotFound)
	}

	/// Borrow a delivered read, and a frame's samples, until its handle is freed.
	pub fn read_info(&self, id: Id, dst: &mut moq_audio_read) -> Result<(), Error> {
		let AudioRead { read, delay, .. } = self.reads.get(id).ok_or(Error::FrameNotFound)?;
		let (kind, gap, end) = read.info();
		let frame = match read {
			Read::Frame(frame) => moq_audio_frame {
				timestamp: frame.timestamp.into(),
				data: frame.data.as_ptr(),
				data_size: frame.data.len(),
			},
			_ => moq_audio_frame {
				timestamp: moq_timestamp::default(),
				data: std::ptr::null(),
				data_size: 0,
			},
		};
		*dst = moq_audio_read {
			kind,
			frame,
			gap,
			end,
			delay_us: delay.as_micros().try_into().unwrap_or(u64::MAX),
		};
		Ok(())
	}

	/// Release a delivered read handle.
	pub fn read_free(&mut self, id: Id) -> Result<(), Error> {
		self.reads.remove(id).ok_or(Error::FrameNotFound)?;
		Ok(())
	}
}

// ---- C entry points ----

/// Open an audio track on a broadcast, encoding the PCM frames you publish to it.
///
/// The encoder configuration is fixed at construction; subsequent
/// frame writes pass only payload + timestamp via
/// [`moq_encode_audio_frame`]. A NULL or empty `name` names the track after the codec.
///
/// Returns a non-zero handle on success or a negative error code.
///
/// # Safety
/// - `name` must be NULL or point to `name_len` bytes of UTF-8.
/// - `input` / `output` must point to fully populated structs.
/// - `options` may be NULL, or must point at a readable [`moq_audio_encode_options`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_encode_audio(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	input: *const moq_audio_encoder_input,
	output: *const moq_audio_encoder_output,
	options: *const moq_audio_encode_options,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str_optional(name, name_len)? }.map(str::to_string);
		let (input, mut encode) = unsafe { encode_options(input, output)? };
		encode.track = name;

		let bandwidth = unsafe { encode_bandwidth(options)? };
		{
			let mut state = State::lock();
			// Looked up first, so a stale handle opens nothing.
			state.publish.target(broadcast)?;
			if let Some(id) = bandwidth {
				encode.bandwidth = state.bandwidth.allocator(id)?;
			}
		}
		// With the global lock released, so every other call doesn't wait behind the codec.
		let opened = moq_audio::encode::Opened::new(input, &encode)?;

		// Published and registered under one lock, so a racing close either finds the track among
		// the broadcast's children or comes first and leaves no track to publish on.
		let mut state = State::lock();
		let State { publish, audio, .. } = &mut *state;
		audio.publish(publish.target(broadcast)?, opened, &encode, bandwidth.is_some())
	})
}

/// Accept a track request as an audio track, encoding the PCM frames you publish to it.
///
/// Consumes the request handle and returns the same kind of handle as [moq_encode_audio], or a
/// negative code on failure. The request names the track. This is how an on-demand publisher
/// serves a track asked for again after its handle was freed while read: accept it with the
/// configuration it was first published with. One that changes the track info its readers hold
/// ends the track and fails here; nothing checks the codec settings, which its readers decode
/// with, so keep those too. A configuration the codec refuses rejects the request. A failure before the request is
/// taken, such as invalid arguments or an unknown allocator, leaves its handle open: retry, or
/// release it with [moq_track_request_free](crate::moq_track_request_free).
///
/// # Safety
/// - As [moq_encode_audio], for `input`, `output`, and `options`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_encode_audio(
	request: u32,
	input: *const moq_audio_encoder_input,
	output: *const moq_audio_encoder_output,
	options: *const moq_audio_encode_options,
) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let (input, mut encode) = unsafe { encode_options(input, output)? };

		let bandwidth = unsafe { encode_bandwidth(options)? };
		{
			let mut state = State::lock();
			// A request that can't be served is refused first, so it opens nothing.
			state.publish.track_request_check(request)?;
			if let Some(id) = bandwidth {
				encode.bandwidth = state.bandwidth.allocator(id)?;
			}
		}
		// Opened with the global lock released, as moq_encode_audio does, and before the request
		// is taken, so a racing close finds it still pending.
		let opened = moq_audio::encode::Opened::new(input, &encode);

		// Taken, accepted, and registered under one lock: a close that came first rejects the
		// request as `Unroutable`, and one that comes after finds the track among its children.
		let mut state = State::lock();
		let State { publish, audio, .. } = &mut *state;
		audio.publish_requested(
			publish.track_request_take(request)?,
			opened,
			&encode,
			bandwidth.is_some(),
		)
	})
}

/// The allocator `options` names, if any.
///
/// # Safety
/// - As [moq_encode_audio], for `options`.
unsafe fn encode_bandwidth(options: *const moq_audio_encode_options) -> Result<Option<Id>, Error> {
	let options = unsafe { options.as_ref() }.copied().unwrap_or_default();
	ffi::parse_id_optional(options.bandwidth)
}

/// The encoder input and options `input` and `output` describe, with no track name.
///
/// # Safety
/// - As [moq_encode_audio], for `input` and `output`.
unsafe fn encode_options(
	input: *const moq_audio_encoder_input,
	output: *const moq_audio_encoder_output,
) -> Result<(moq_audio::encode::Input, moq_audio::encode::Options), Error> {
	let raw_input = unsafe { input.as_ref() }.ok_or(Error::InvalidPointer)?;
	let raw_output = unsafe { output.as_ref() }.ok_or(Error::InvalidPointer)?;

	let layout = moq_audio::Layout::from_channels(raw_input.channels)?;
	let mut encoder_input = moq_audio::encode::Input::new(raw_input.sample_rate, layout);
	encoder_input.format = audio_format_from_u32(raw_input.format)?;

	let mut options = moq_audio::encode::Options::default();
	options.config = encoder_config(raw_output, &encoder_input)?;
	Ok((encoder_input, options))
}

/// The codec configuration `output` describes, matching `input` where it leaves a knob 0.
pub(crate) fn encoder_config(
	output: &moq_audio_encoder_output,
	input: &moq_audio::encode::Input,
) -> Result<moq_audio::encode::Config, Error> {
	// The C ABI spells "unset" as 0, so map it onto the Rust options here rather than leaking
	// the convention.
	// Defaults derive at the output rate, so an AAC frame left 0 is 1024 samples of that rate.
	let mut rated = input.clone();
	if let Some(sample_rate) = zeroable(output.sample_rate) {
		rated.sample_rate = sample_rate;
	}
	let mut config = moq_audio::encode::Config::from_input(audio_codec_from_u32(output.codec)?, &rated);
	// Opus snaps the rated input to a rate it codes, so an explicit rate still wins here.
	if let Some(sample_rate) = zeroable(output.sample_rate) {
		config.sample_rate = sample_rate;
	}
	if let Some(channels) = zeroable(output.channels) {
		config.layout = moq_audio::Layout::from_channels(channels)?;
	}
	config.bitrate = zeroable(output.bitrate).map(moq_net::bandwidth::Rate::from_bps);
	if let Some(micros) = zeroable(output.frame_duration_us) {
		config.frame_duration = Duration::from_micros(micros);
	}
	Ok(config)
}

/// This encoder's bandwidth reservation, or 0 if it was published without one.
///
/// The handle views the encoder's claim: closing it does not release the claim, and
/// keeping it does not hold it past [moq_encode_audio_finish], after which it reads no rate.
#[unsafe(no_mangle)]
pub extern "C" fn moq_encode_audio_reservation(producer: u32) -> i32 {
	ffi::enter(move || {
		let producer = ffi::parse_id(producer)?;
		let mut state = State::lock();
		match state.audio.reservation(producer)? {
			Some(reservation) => Ok(i32::from(state.bandwidth.borrow(&reservation)?)),
			None => Ok(0),
		}
	})
}

/// Watch whether the encoded audio track has subscribers. The encoder publishes every
/// sample written, subscribed or not; opting in to run the microphone and encoder
/// only while someone listens saves that work but leaves a late subscriber nothing
/// to fetch from before it arrived. See [`crate::moq_publish_media_demand`] for the
/// callback contract.
///
/// Returns a non-zero watcher handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_demand` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_demand` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_encode_audio_demand(
	producer: u32,
	on_demand: crate::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let producer = ffi::parse_id(producer)?;
		let on_demand = unsafe { OnStatus::new(user_data, on_demand)? };
		let mut state = State::lock();
		let demand = state.audio.demand(producer)?;
		state.publish.demand(demand, on_demand)
	})
}

/// Release an audio producer without draining or finishing it, along with its bandwidth
/// reservation; see [`crate::moq_publish_track_free`] for how its track ends.
///
/// Returns zero, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_encode_audio_free(producer: u32) -> i32 {
	ffi::enter(move || {
		let id = ffi::parse_id(producer)?;
		let shared = State::lock().audio.producer(id)?;
		let released = shared.lock().take().ok_or(Error::MediaNotFound)?;
		released.children.forget(crate::publish::Child::Audio(id));
		// A racing close may have released the id already.
		let _ = State::lock().audio.remove(id);
		drop(released);
		Ok(())
	})
}

/// The C ABI spells an unset `u32` knob as 0, which no field here accepts as a
/// real value.
fn zeroable<T: Default + PartialEq>(value: T) -> Option<T> {
	(value != T::default()).then_some(value)
}

/// Push one audio frame.
///
/// `frame->data` is borrowed for the duration of the call; the
/// producer copies before returning.
///
/// # Safety
/// - `frame` must point to a valid [`moq_audio_frame`].
/// - `frame->data` must point to `frame->data_size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_encode_audio_frame(producer: u32, frame: *const moq_audio_frame) -> i32 {
	ffi::enter(move || {
		let producer = ffi::parse_id(producer)?;
		let frame = unsafe { frame.as_ref() }.ok_or(Error::InvalidPointer)?;
		let data = unsafe { ffi::parse_slice(frame.data, frame.data_size)? };

		let owned = moq_audio::Frame::new(frame.timestamp.try_into()?, Bytes::copy_from_slice(data));

		let producer = State::lock().audio.producer(producer)?;
		producer
			.lock()
			.as_mut()
			.ok_or(Error::MediaNotFound)?
			.producer
			.write(&owned)?;
		Ok(())
	})
}

/// Re-anchor an audio producer's timeline to the next frame's timestamp.
///
/// Call this before writing after an idle gap, so the gap stays visible in the audio PTS
/// instead of being compressed out by the running sample count.
#[unsafe(no_mangle)]
pub extern "C" fn moq_encode_audio_reanchor(producer: u32) -> i32 {
	ffi::enter(move || {
		let producer = ffi::parse_id(producer)?;
		let producer = State::lock().audio.producer(producer)?;
		producer
			.lock()
			.as_mut()
			.ok_or(Error::MediaNotFound)?
			.producer
			.reanchor();
		Ok(())
	})
}

/// Flush any pending samples and finalize an audio producer.
///
/// The broadcast keeps the finished track, catalog rendition included, until it closes, so a
/// late subscriber can still drain it.
#[unsafe(no_mangle)]
pub extern "C" fn moq_encode_audio_finish(producer: u32) -> i32 {
	ffi::enter(move || {
		let id = ffi::parse_id(producer)?;
		// The id stays until the flush ends, so a racing moq_publish_close waits it out
		// instead of missing a track that still publishes. A call queued behind the flush
		// finds the encoder gone.
		let shared = State::lock().audio.producer(id)?;
		let finished: Result<(), Error> = (|| {
			let mut guard = shared.lock();
			let AudioEncoder { producer, children, .. } = guard.take().ok_or(Error::MediaNotFound)?;
			match producer.finish() {
				// The broadcast keeps the finished track, so its finish still holds it.
				Ok(finished) => {
					children.keep(crate::publish::Child::Audio(id), finished);
					Ok(())
				}
				// A failed finish already ended the track with an error, so readers see the
				// failure rather than `Dropped`, as a failed video drain does.
				Err(err) => {
					children.forget(crate::publish::Child::Audio(id));
					Err(err.into())
				}
			}
		})();
		// A racing close may have released the id already.
		let _ = State::lock().audio.remove(id);
		finished
	})
}

/// Subscribe to an audio track and decode it into PCM.
///
/// The catalog `index` identifies which audio rendition to subscribe
/// to, matching the existing `moq_consume_audio` selection
/// model. TODO: a future API will pick the right rendition
/// automatically (ABR).
///
/// A rendition's codec, layout, or description refused during setup reports
/// [`MOQ_ERROR_UNSUPPORTED_CONFIG`](crate::MOQ_ERROR_UNSUPPORTED_CONFIG) on the terminal callback.
/// An unsupported output channel count returns that code directly, without a callback.
///
/// Returns a non-zero handle on success or a negative error code.
///
/// `on_read` is called with a positive read id per decoded frame, gap, or encoder
/// end (see [`moq_decode_audio_read`]), then exactly once more with a terminal
/// code: `0` (closed cleanly) or a negative error. After the terminal (`<= 0`)
/// callback, `on_read` is never called again and `user_data` is never touched
/// again, so release `user_data` there. The terminal callback fires even after
/// [`moq_decode_audio_cancel`].
///
/// `output->start` picks where it starts on a track that already holds groups.
///
/// A packet the codec cannot decode is logged and skipped rather than ending
/// the subscription, so a single bad frame costs that frame and not the stream.
///
/// # Safety
/// - `output` must point to a valid [`moq_audio_decoder_output`].
/// - `user_data` must stay valid until the terminal (`<= 0`) `on_read` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_decode_audio(
	catalog: u32,
	index: u32,
	output: *const moq_audio_decoder_output,
	on_read: crate::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let raw = unsafe { output.as_ref() }.ok_or(Error::InvalidPointer)?;

		let mut config = moq_audio::decode::Options::default();
		config.start = match moq_decode_start::from_u32(raw.start)? {
			moq_decode_start::MOQ_DECODE_START_OLDEST => moq_audio::decode::Start::Oldest,
			moq_decode_start::MOQ_DECODE_START_LATEST => moq_audio::decode::Start::Latest,
		};
		config.output.format = audio_format_from_u32(raw.format)?;
		config.output.sample_rate = zeroable(raw.sample_rate);
		config.output.layout = zeroable(raw.channels)
			.map(moq_audio::Layout::from_channels)
			.transpose()
			.map_err(|err| Error::UnsupportedConfig(err.to_string()))?;
		config.delay = raw.delay.into();
		config.estimate = !raw.fixed;

		let on_read = unsafe { OnStatus::new(user_data, on_read)? };

		let mut state = State::lock();
		let rendition = state.consume.rendition(catalog, index as usize)?;

		let State { audio, .. } = &mut *state;
		audio.consume(rendition, config, on_read)
	})
}

/// Stop an audio (raw PCM) consumer's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`; the on-read callback still fires once more with a
/// terminal `0` (or a negative error), which is where `user_data` should be
/// released. Read ids already delivered to the callback are likewise not freed;
/// release each with [`moq_decode_audio_read_free`].
#[unsafe(no_mangle)]
pub extern "C" fn moq_decode_audio_cancel(consumer: u32) -> i32 {
	ffi::enter(move || {
		let consumer = ffi::parse_id(consumer)?;
		State::lock().audio.consume_close(consumer)
	})
}

/// Copy a delivered read into `dst`: its kind, and the frame, gap, or end it carries.
///
/// The written `dst->frame.data` pointer remains valid until the same `id`
/// is released with [`moq_decode_audio_read_free`].
///
/// # Safety
/// - `dst` must point to a writable [`moq_audio_read`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_decode_audio_read(id: u32, dst: *mut moq_audio_read) -> i32 {
	ffi::enter(move || {
		let id = ffi::parse_id(id)?;
		let dst = unsafe { dst.as_mut() }.ok_or(Error::InvalidPointer)?;
		State::lock().audio.read_info(id, dst)
	})
}

/// Copy the resolved PCM rate and channel count into `dst`, even after the terminal
/// callback. The read id stays valid until [`moq_decode_audio_read_free`].
///
/// # Safety
/// - `dst` must point to a writable [`moq_audio_read_format`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_decode_audio_read_format(id: u32, dst: *mut moq_audio_read_format) -> i32 {
	ffi::enter(move || {
		let id = ffi::parse_id(id)?;
		// SAFETY: The caller provides writable storage, and as_mut checks for null.
		let dst = unsafe { dst.as_mut() }.ok_or(Error::InvalidPointer)?;
		*dst = State::lock().audio.reads.get(id).ok_or(Error::FrameNotFound)?.format;
		Ok(())
	})
}

/// Free a read previously delivered through the decode callback.
/// Required for every delivered read id; closing the parent consumer
/// is not enough.
#[unsafe(no_mangle)]
pub extern "C" fn moq_decode_audio_read_free(id: u32) -> i32 {
	ffi::enter(move || {
		let id = ffi::parse_id(id)?;
		State::lock().audio.read_free(id)
	})
}
