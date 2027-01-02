use super::*;
use moq_net::frame::Frame;

use crate::ffi::ReturnCode;
use std::ffi::{c_char, c_void};
use std::sync::mpsc;
use std::time::Duration;

mod out_param;
mod parity;

const TIMEOUT: Duration = Duration::from_secs(10);

/// A timestamp of `value` microseconds.
fn micros(value: u64) -> moq_timestamp {
	moq_timestamp {
		value,
		scale: 1_000_000,
		has_scale: true,
	}
}

/// Append a raw group whose first frame is `payload` at `timestamp`.
fn track_group(track: u32, payload: &[u8], timestamp: moq_timestamp) -> i32 {
	unsafe { moq_publish_track_group(track, payload.as_ptr(), payload.len(), &timestamp) }
}

/// The timestamp a read points at, which is never NULL.
fn read_timestamp(timestamp: *const moq_timestamp) -> moq_timestamp {
	*unsafe { timestamp.as_ref() }.expect("a read always carries a timestamp")
}

/// Fill `dst` with a raw read's frame, failing the test on a gap. Its pointers borrow the read.
///
/// # Safety
/// `dst` must point to a writable [moq_frame].
unsafe fn raw_frame(read: u32, dst: *mut moq_frame) -> i32 {
	let mut raw: moq_raw_read = unsafe { std::mem::zeroed() };
	let code = unsafe { moq_consume_track_read(read, &mut raw) };
	if code == 0 {
		assert_eq!(
			raw.kind,
			moq_raw_read_kind::MOQ_RAW_READ_FRAME,
			"a gap where a frame was due"
		);
		unsafe { dst.write(raw.frame) };
	}
	code
}

/// The broadcast clock's current time, which every write on the broadcast is stamped from.
fn catalog_now(broadcast: u32) -> moq_timestamp {
	let mut now = moq_timestamp::default();
	assert_eq!(unsafe { moq_publish_catalog_now(broadcast, &mut now) }, 0);
	now
}

/// A ten-second max delay, the media consumers' usual budget here.
const TEN_SECONDS: moq_delay = moq_delay {
	min_us: 0,
	max_us: 10_000_000,
	max_unlimited: false,
	min_stated: true,
};

/// Convert a positive `i32` return value to `u32`, panicking on error.
fn id(raw: i32) -> u32 {
	assert!(raw > 0, "expected positive id, got {raw}");
	raw as u32
}

/// Create a route at `path` on `origin`, returning its route and broadcast fill handles.
fn create_route(origin: u32, path: &[u8], options: Option<&moq_route_options>) -> (u32, u32) {
	let options = options.map_or(std::ptr::null(), |options| options as *const _);
	let route = id(unsafe { moq_origin_route(origin, path.as_ptr() as *const c_char, path.len(), options) });
	(route, id(moq_route_broadcast(route)))
}

/// Create a visible route at `path` on `origin`, keeping only the fill handle. The route handle
/// stays registered for the rest of the test process, so the path stays announced until the
/// broadcast closes.
fn publish_broadcast(origin: u32, path: &[u8]) -> u32 {
	create_route(origin, path, None).1
}

/// Request a published broadcast via `moq_origin_request` and return its handle.
fn request_broadcast(origin: u32, path: &[u8]) -> u32 {
	let code = request_once(origin, path);
	assert!(code > 0, "requesting the broadcast failed: {code}");
	code as u32
}

/// Request `path` once and return the first callback code: a broadcast handle, or
/// the negative error that ended the request.
fn request_once(origin: u32, path: &[u8]) -> i32 {
	let cb = Callback::new();
	let _task = id(unsafe {
		moq_origin_request(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(channel_callback),
			cb.ptr,
		)
	});
	let code = cb.recv();
	if code > 0 {
		cb.recv_terminal();
	}
	code
}

/// RAII guard that calls a closure on drop.
struct Guard<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for Guard<F> {
	fn drop(&mut self) {
		if let Some(f) = self.0.take() {
			f();
		}
	}
}

/// Heap-allocated callback sender with RAII cleanup.
struct Callback {
	rx: mpsc::Receiver<i32>,
	ptr: *mut c_void,
}

impl Callback {
	fn new() -> Self {
		let (tx, rx) = mpsc::channel();
		let ptr = Box::into_raw(Box::new(tx)) as *mut c_void;
		Self { rx, ptr }
	}

	fn recv(&self) -> i32 {
		// Delivery depends on the runtime and codec threads; nextest guards hangs.
		self.rx.recv().expect("callback channel closed")
	}

	/// Wait for the next request while `reader` keeps reading.
	fn recv_reading(&self, reader: &mut moq_net::track::Subscriber) -> i32 {
		let waiter = kio::Waiter::noop();
		loop {
			let _ = reader.poll_recv_group(&waiter);
			match self.rx.recv_timeout(std::time::Duration::from_millis(10)) {
				Ok(code) => return code,
				Err(mpsc::RecvTimeoutError::Timeout) => continue,
				Err(mpsc::RecvTimeoutError::Disconnected) => panic!("callback channel closed"),
			}
		}
	}

	fn recv_terminal(&self) -> i32 {
		let code = self.recv();
		assert!(code <= 0, "expected terminal code <= 0, got {code}");
		code
	}
}

impl Callback {
	/// Wait for the next announce event.
	fn recv_route(&self) -> (u32, moq_announce_event) {
		let announced = id(self.recv());
		(announced, announce_info(announced))
	}
}

/// Read an announce event delivered to an `on_announce` callback.
fn announce_info(announced: u32) -> moq_announce_event {
	let mut info = moq_announce_event {
		prefix: std::ptr::null(),
		prefix_len: 0,
		kind: moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT,
		route: moq_route_info {
			cost: 0,
			identity: 0,
			available: false,
		},
	};
	assert_eq!(unsafe { moq_origin_announced_info(announced, &mut info) }, 0);
	info
}

impl Drop for Callback {
	fn drop(&mut self) {
		unsafe { drop(Box::from_raw(self.ptr as *mut mpsc::Sender<i32>)) };
	}
}

/// FFI callback that forwards the status code through an `mpsc::Sender`.
extern "C" fn channel_callback(user_data: *mut c_void, code: i32) {
	// Terminal delivery lets the receiver free user_data and its channel while send still runs.
	let tx = unsafe { &*(user_data as *const mpsc::Sender<i32>) }.clone();
	let _ = tx.send(code);
}

/// FFI callback for tests that only inspect the registrar's immediate return code.
extern "C" fn ignore_callback(_user_data: *mut c_void, _code: i32) {}

/// A [moq_connection_state] copied out of an `on_state` callback.
#[derive(Debug)]
struct Seen {
	phase: moq_connection_phase,
	connects: u64,
	failure: i32,
	/// What `moq_error` said about `failure` during the callback.
	error: Option<String>,
	/// What `moq_error_protocol` said about `failure` during the callback.
	protocol: Option<moq_protocol_error>,
	version: String,
}

/// Collects every snapshot a session's `on_state` delivers.
struct States {
	rx: mpsc::Receiver<Seen>,
	ptr: *mut c_void,
}

/// The `user_data` behind [`States`].
struct StateSink {
	tx: mpsc::Sender<Seen>,
	/// Set by the terminal snapshot. A snapshot after it panics in the callback, which aborts
	/// the test whenever it lands rather than only within a window the test waits out.
	closed: std::sync::atomic::AtomicBool,
}

impl States {
	fn new() -> Self {
		let (tx, rx) = mpsc::channel();
		let sink = StateSink {
			tx,
			closed: Default::default(),
		};
		let ptr = Box::into_raw(Box::new(sink)) as *mut c_void;
		Self { rx, ptr }
	}

	fn recv(&self) -> Seen {
		self.rx.recv_timeout(TIMEOUT).expect("state callback timed out")
	}

	/// Skip to the terminal snapshot, which [`state_callback`] makes the last one.
	fn recv_terminal(&self) -> Seen {
		loop {
			let seen = self.recv();
			if seen.phase == moq_connection_phase::MOQ_CONNECTION_PHASE_CLOSED {
				return seen;
			}
		}
	}
}

impl Drop for States {
	fn drop(&mut self) {
		unsafe { drop(Box::from_raw(self.ptr as *mut StateSink)) };
	}
}

extern "C" fn state_callback(user_data: *mut c_void, state: *const moq_connection_state) {
	let sink = unsafe { &*(user_data as *const StateSink) };
	let state = unsafe { &*state };
	let terminal = state.phase == moq_connection_phase::MOQ_CONNECTION_PHASE_CLOSED;
	assert!(
		!sink.closed.swap(terminal, std::sync::atomic::Ordering::SeqCst),
		"a snapshot followed the terminal one"
	);
	let mut protocol = moq_protocol_error {
		scope: 0,
		code: 0,
		kind: 0,
	};
	use moq_connection_phase::*;
	// Flatten the phase data: a phase without a failure reports zero, one without a version empty.
	let data = &state.data;
	let (failure, version) = unsafe {
		match state.phase {
			MOQ_CONNECTION_PHASE_CONNECTING => (data.connecting.failure, None),
			MOQ_CONNECTION_PHASE_CONNECTED => (0, Some(data.connected.version)),
			MOQ_CONNECTION_PHASE_DISCONNECTED => (data.disconnected.failure, None),
			MOQ_CONNECTION_PHASE_MIGRATING => (data.migrating.failure, Some(data.migrating.version)),
			MOQ_CONNECTION_PHASE_CLOSED => (data.closed.failure, None),
		}
	};
	let failed = failure < 0;
	let error = failed.then(|| {
		unsafe { std::ffi::CStr::from_ptr(moq_error()) }
			.to_string_lossy()
			.into_owned()
	});
	let protocol = (failed && unsafe { moq_error_protocol(&mut protocol) } == 0).then_some(protocol);
	let _ = sink.tx.send(Seen {
		phase: state.phase,
		connects: state.connects,
		failure,
		error,
		protocol,
		version: version
			.and_then(|version| borrowed_string(version.data, version.len))
			.unwrap_or_default(),
	});
}

/// FFI state callback for tests that only inspect the immediate return code.
extern "C" fn ignore_state(_user_data: *mut c_void, _state: *const moq_connection_state) {}

/// Build a valid OpusHead init buffer (RFC 7845 §5.1).
fn opus_head() -> Vec<u8> {
	let mut head = Vec::with_capacity(19);
	head.extend_from_slice(b"OpusHead");
	head.push(1); // version
	head.push(2); // channel count (stereo)
	head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
	head.extend_from_slice(&48000u32.to_le_bytes()); // sample rate
	head.extend_from_slice(&0u16.to_le_bytes()); // output gain
	head.push(0); // channel mapping family
	head
}

/// H.264 Annex B init with SPS + PPS extracted from Big Buck Bunny (1280x720, High profile, Level 3.1).
fn h264_init() -> Vec<u8> {
	let mut init = Vec::new();
	init.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
	init.extend_from_slice(&[
		0x67, 0x64, 0x00, 0x1f, 0xac, 0x24, 0x84, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40,
		0x00, 0x00, 0x0c, 0x23, 0xc6, 0x0c, 0x92,
	]);
	init.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
	init.extend_from_slice(&[0x68, 0xee, 0x32, 0xc8, 0xb0]);
	init
}

fn label_ptr(label: Option<&[u8]>) -> (*const c_char, usize) {
	label
		.map(|label| (label.as_ptr() as *const c_char, label.len()))
		.unwrap_or((std::ptr::null(), 0))
}

fn init_ptr(init: &[u8]) -> *const u8 {
	if init.is_empty() {
		std::ptr::null()
	} else {
		init.as_ptr()
	}
}

fn publish_audio(broadcast: u32, format: moq_audio_format, init: &[u8], label: Option<&[u8]>) -> i32 {
	let (label, label_len) = label_ptr(label);
	let config = moq_audio_init {
		format: format as u32,
		init: init_ptr(init),
		init_len: init.len(),
		label,
		label_len,
		hint: moq_audio_hint::default(),
	};

	unsafe { moq_publish_audio(broadcast, &config) }
}

fn publish_video(broadcast: u32, format: moq_video_format, init: &[u8], label: Option<&[u8]>) -> i32 {
	let (label, label_len) = label_ptr(label);
	let config = moq_video_init {
		lower: 0,
		format: format as u32,
		init: init_ptr(init),
		init_len: init.len(),
		label,
		label_len,
		hint: moq_video_hint::default(),
	};

	unsafe { moq_publish_video(broadcast, &config) }
}

fn publish_container(broadcast: u32, format: moq_container_format, init: &[u8]) -> i32 {
	let config = moq_container_init {
		format: format as u32,
		init: init_ptr(init),
		init_len: init.len(),
		timebase: 0,
	};

	unsafe { moq_publish_container(broadcast, &config) }
}
#[test]
fn last_error_reports_reason() {
	// A failed call records a retrievable reason string for moq_error().
	assert!(moq_origin_close(9999) < 0);
	let ptr = moq_error();
	assert!(!ptr.is_null(), "expected a recorded error message");
	let msg = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str().unwrap();
	assert_eq!(msg, "origin not found");
}
#[test]
fn last_error_set_before_callback() {
	use crate::Error;
	use crate::ffi::OnStatus;

	// A binding reads moq_error() from inside the callback; the reason for a
	// negative status must already be recorded by the time the callback runs.
	extern "C" fn capture(user_data: *mut c_void, code: i32) {
		assert!(code < 0, "expected a negative status, got {code}");
		let slot = unsafe { &mut *(user_data as *mut Option<String>) };
		let ptr = moq_error();
		*slot = (!ptr.is_null()).then(|| unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str().unwrap().to_owned());
	}

	let mut captured: Option<String> = None;
	let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
	cb.call(Err::<(), Error>(Error::OriginNotFound));

	assert_eq!(captured.as_deref(), Some("origin not found"));
}
#[test]
fn status_callback_refuses_null() {
	let callback = unsafe { crate::ffi::OnStatus::new(std::ptr::null_mut(), None) };
	assert!(matches!(callback, Err(Error::InvalidPointer)));
}
#[test]
fn last_error_protocol_is_none_for_a_local_failure() {
	assert!(moq_origin_close(9999) < 0);
	let mut out = moq_protocol_error {
		scope: 99,
		code: 99,
		kind: 99,
	};
	assert!(unsafe { moq_error_protocol(&mut out) } < 0);
	assert_eq!(out.scope, 99, "a non-protocol error must not write the record");
	assert_eq!(moq_error_retry(), moq_retry::MOQ_RETRY_NEVER as i32);
}
#[test]
fn last_error_retry_set_before_callback() {
	use crate::ffi::OnStatus;

	extern "C" fn capture(user_data: *mut c_void, code: i32) {
		assert!(code < 0, "expected a negative status, got {code}");
		unsafe { *(user_data as *mut i32) = moq_error_retry() };
	}

	let mut captured = 0;
	let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
	cb.call(Err::<(), Error>(Error::Moq(moq_net::Error::Stream(
		moq_net::StreamError::Unroutable,
	))));
	assert_eq!(captured, moq_retry::MOQ_RETRY_REROUTE as i32);
}
#[test]
fn last_error_records_a_message_with_a_nul() {
	use crate::ffi::OnStatus;

	extern "C" fn capture(user_data: *mut c_void, _code: i32) {
		let message = unsafe { std::ffi::CStr::from_ptr(moq_error()) }
			.to_str()
			.unwrap()
			.to_owned();
		unsafe { *(user_data as *mut (String, i32)) = (message, moq_error_retry()) };
	}

	let mut captured = (String::new(), 0);
	let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
	cb.call(Err::<(), Error>(Error::Moq(moq_net::Error::Stream(
		moq_net::StreamError::Unroutable,
	))));
	let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
	cb.call(Err::<(), Error>(Error::UnknownFormat("a\0b".into())));
	assert_eq!(captured.0, "unknown format: a\\0b");
	assert_eq!(captured.1, moq_retry::MOQ_RETRY_NEVER as i32);
}
#[test]
fn last_error_protocol_captures_a_stream_app_code() {
	use crate::Error;
	use crate::ffi::OnStatus;

	extern "C" fn capture(user_data: *mut c_void, code: i32) {
		assert!(code < 0, "expected a negative status, got {code}");
		let slot = unsafe { &mut *(user_data as *mut Option<moq_protocol_error>) };
		// SAFETY: the callback has a protocol error and a successful call fills the record.
		*slot = Some(unsafe { out_param::filled(0, |dst| moq_error_protocol(dst)) });
	}

	let mut captured: Option<moq_protocol_error> = None;
	let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
	cb.call(Err::<(), Error>(Error::Moq(moq_net::StreamError::App(404).into())));

	let protocol = captured.expect("expected a protocol error");
	assert_eq!(protocol.scope, moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32);
	assert_eq!(protocol.code, 64 + 404);
	assert_eq!(protocol.kind, moq_protocol_kind::MOQ_PROTOCOL_KIND_APP as u32);
}
#[test]
fn last_error_protocol_captures_session_known_app_and_unknown() {
	use crate::Error;
	use crate::ffi::OnStatus;

	extern "C" fn capture(user_data: *mut c_void, code: i32) {
		assert!(code < 0, "expected a negative status, got {code}");
		let slot = unsafe { &mut *(user_data as *mut Option<moq_protocol_error>) };
		let mut out = moq_protocol_error {
			scope: 0,
			code: 0,
			kind: 0,
		};
		assert_eq!(unsafe { moq_error_protocol(&mut out) }, 0);
		*slot = Some(out);
	}

	for (err, scope, code, kind) in [
		(
			moq_net::Error::from(moq_net::SessionError::Cancel),
			moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
			0,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_CANCEL as u32,
		),
		(
			moq_net::Error::from(moq_net::StreamError::Internal),
			moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32,
			0,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_INTERNAL as u32,
		),
		(
			moq_net::Error::from(moq_net::SessionError::Unauthorized),
			moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
			0x2,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_UNAUTHORIZED as u32,
		),
		(
			moq_net::Error::from(moq_net::SessionError::Expired),
			moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
			0x18,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_EXPIRED as u32,
		),
		(
			moq_net::Error::from(moq_net::StreamError::Unauthorized),
			moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32,
			0x3b,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_UNAUTHORIZED as u32,
		),
		(
			moq_net::Error::from(moq_net::SessionError::App(7)),
			moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
			64 + 7,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_APP as u32,
		),
		(
			moq_net::Error::from(moq_net::SessionError::Unknown(0x1f)),
			moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
			0x1f,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_UNKNOWN as u32,
		),
		(
			moq_net::Error::from(moq_net::StreamError::App(404)),
			moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32,
			64 + 404,
			moq_protocol_kind::MOQ_PROTOCOL_KIND_APP as u32,
		),
	] {
		let mut captured: Option<moq_protocol_error> = None;
		let cb = unsafe { OnStatus::new(&mut captured as *mut _ as *mut c_void, Some(capture)) }.unwrap();
		cb.call(Err::<(), Error>(Error::Moq(err)));
		let protocol = captured.expect("expected a protocol error");
		assert_eq!(protocol.scope, scope);
		assert_eq!(protocol.code, code);
		assert_eq!(protocol.kind, kind);
	}
}
#[test]
fn publish_media_rejects_a_null_config() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"publish-media-null-config");

	assert!(unsafe { moq_publish_audio(broadcast, std::ptr::null()) } < 0);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn container_and_media_handles_are_not_interchangeable() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"publish-container-handles");

	let container = id(publish_container(
		broadcast,
		moq_container_format::MOQ_CONTAINER_FORMAT_FMP4,
		&[],
	));
	let media = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));

	// Each handle is rejected by the other's calls rather than acted on.
	assert!(
		moq_publish_media_finish(container) < 0,
		"a container is not a media track"
	);
	assert!(
		moq_publish_container_finish(media) < 0,
		"a media track is not a container"
	);

	assert_eq!(moq_publish_container_finish(container), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

fn borrowed_string(ptr: *const c_char, len: usize) -> Option<String> {
	if ptr.is_null() {
		return None;
	}

	Some(
		unsafe { std::str::from_utf8(std::slice::from_raw_parts(ptr.cast::<u8>(), len)) }
			.unwrap()
			.to_string(),
	)
}
#[test]
fn publish_catalog_config_invalid_broadcast() {
	let name = "video";
	let codec = "vp8";
	let video = moq_video_config {
		preference: 0,
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 0,
		coded_height: 0,
		container: moq_container::default(),
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert!(unsafe { moq_publish_video_config(0, &video) } < 0);
	assert!(unsafe { moq_publish_video_properties(0, &moq_video_properties::default()) } < 0);

	let audio_codec = "opus";
	let audio = moq_audio_config {
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: audio_codec.as_ptr() as *const c_char,
		codec_len: audio_codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 48000,
		channel_count: 2,
		container: moq_container::default(),
		jitter_us: 0,
		has_jitter: false,
		warmup_us: 0,
		has_warmup: false,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert!(unsafe { moq_publish_audio_config(0, &audio) } < 0);

	assert!(unsafe { moq_publish_video_remove(0, name.as_ptr() as *const c_char, name.len()) } < 0);
	assert!(unsafe { moq_publish_audio_remove(0, name.as_ptr() as *const c_char, name.len()) } < 0);
}
#[test]
fn publish_catalog_config_null_pointer() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"publish-catalog-config-null-pointer");
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, std::ptr::null()) },
		-6,
		"null config should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe { moq_publish_video_properties(broadcast, std::ptr::null()) },
		-6,
		"null properties should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe { moq_publish_audio_config(broadcast, std::ptr::null()) },
		-6,
		"null config should return InvalidPointer (-6)"
	);
	assert_eq!(moq_publish_close(broadcast), 0);
}
#[test]
fn track_info_timescale() {
	let info = |timescale| moq_track_info {
		timescale,
		..c_track_info(&moq_net::track::Info::default())
	};
	let timescale = |info: moq_track_info| moq_net::track::Info::try_from(&info).unwrap().timescale;

	assert_eq!(
		unsafe { crate::api::parse_track_info(std::ptr::null()) }
			.unwrap()
			.timescale,
		None
	);
	assert_eq!(timescale(info(0)), None);
	assert_eq!(timescale(MICRO_TRACK), Some(moq_net::Timescale::MICRO));
	assert_eq!(timescale(info(90_000)), Some(moq_net::Timescale::new(90_000).unwrap()));
}
#[test]
fn track_info_max_age() {
	let zeroed = || moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: false,
		timescale: 0,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let max_age = |info: moq_track_info| moq_net::track::Info::try_from(&info).unwrap().max_age;

	assert_eq!(max_age(zeroed()), Some(Duration::ZERO));
	let stated = moq_track_info {
		max_age_us: 5_000_000,
		..zeroed()
	};
	assert_eq!(max_age(stated), Some(Duration::from_secs(5)));
	let unlimited = moq_track_info {
		max_age_unlimited: true,
		..zeroed()
	};
	assert_eq!(max_age(unlimited), None);
	let both = moq_track_info {
		max_age_us: 5_000_000,
		max_age_unlimited: true,
		..zeroed()
	};
	assert_eq!(max_age(both), None);
}
#[test]
fn timestamps_round_trip_exactly() {
	let origin = id(moq_origin_create());
	let path = b"exact-timestamps";
	let broadcast = publish_broadcast(origin, path);
	let consume = request_broadcast(origin, path);

	let tick = moq_timestamp {
		value: 1,
		scale: 90_000,
		has_scale: true,
	};
	let zero = moq_timestamp {
		value: 0,
		scale: 90_000,
		has_scale: true,
	};
	for (name, written) in [("tick", tick), ("zero", zero), ("unscaled", moq_timestamp::unscaled(0))] {
		let scale = written.has_scale.then_some(written.scale);
		let info =
			moq_net::track::Info::default().with_timescale(scale.map(|scale| moq_net::Timescale::new(scale).unwrap()));
		let create = |name: &str| -> u32 {
			let mut state = State::lock();
			state
				.publish
				.track(Id::try_from(broadcast).unwrap(), name, Some(info.clone()))
				.unwrap()
				.into()
		};
		// Through the C API: a zero timescale is a scale-less track.
		let c_info = moq_track_info {
			timescale: scale.unwrap_or_default(),
			..c_track_info(&moq_net::track::Info::default())
		};
		let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr().cast(), name.len(), &c_info) });
		let datagram_track = with_frozen_datagram_clock(|| {
			id(unsafe {
				moq_publish_datagrams(
					broadcast,
					name.as_ptr().cast(),
					name.len(),
					&moq_datagram_info {
						priority: 0,
						timescale: scale.unwrap_or_default(),
					},
				)
			})
		});
		let json_name = format!("{name}.json");
		let json_track = create(&json_name);

		let frames = Callback::new();
		let frame_consumer = id(unsafe {
			moq_consume_track(
				consume,
				name.as_ptr().cast(),
				name.len(),
				std::ptr::null(),
				Some(channel_callback),
				frames.ptr,
			)
		});
		let datagrams = Callback::new();
		let datagram_consumer = id(unsafe {
			moq_consume_datagrams(
				consume,
				name.as_ptr().cast(),
				name.len(),
				0,
				Some(channel_callback),
				datagrams.ptr,
			)
		});
		let values = Callback::new();
		let value_consumer = id(unsafe {
			moq_consume_json_stream(
				consume,
				json_name.as_ptr().cast(),
				json_name.len(),
				Some(channel_callback),
				values.ptr,
			)
		});

		let timestamp = std::ptr::from_ref(&written);
		let payload = b"payload";
		assert_eq!(
			unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), timestamp) },
			0
		);
		let frame_id = id(frames.recv());
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: &tick,
			keyframe: false,
		};
		assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
		assert_eq!(read_timestamp(frame.timestamp), written, "{name} frame");
		assert_eq!(moq_consume_track_read_free(frame_id), 0);

		// The datagram consumer is live once its subscription is answered.
		wait_datagram_reader(datagram_track);
		assert_eq!(
			unsafe { moq_publish_datagrams_write(datagram_track, payload.as_ptr(), payload.len(), timestamp) },
			0
		);
		let datagram_id = id(datagrams.recv());
		// SAFETY: the first datagram proves the subscription was answered. Both reads fill
		// their whole destination, and the payload and timestamp still have a live owner.
		let info = unsafe { out_param::filled(1, |dst| moq_consume_datagrams_info(datagram_consumer, dst)) };
		assert_eq!((info.priority, info.timescale), (0, scale.unwrap_or_default()));
		let datagram = unsafe { out_param::filled(0, |dst| moq_consume_datagram(datagram_id, dst)) };
		assert_eq!(datagram.payload_size, payload.len());
		assert_eq!(read_timestamp(datagram.timestamp), written, "{name} datagram");
		assert_eq!(moq_consume_datagram_free(datagram_id), 0);

		let producer = State::lock()
			.publish
			.track_producer(Id::try_from(json_track).unwrap())
			.unwrap()
			.clone();
		let mut json = moq_json::stream::Producer::<serde_json::Value>::new(producer, Default::default());
		json.append(&serde_json::json!(1), written.try_into().unwrap()).unwrap();
		let value_id = id(values.recv());
		// SAFETY: a successful read fills the record, borrowing the live value.
		let value = unsafe { out_param::filled(0, |dst| moq_consume_json_value(value_id, dst)) };
		assert_eq!(borrowed_string(value.json, value.json_len).unwrap(), "1");
		assert_eq!(read_timestamp(value.timestamp), written, "{name} JSON value");
		assert_eq!(moq_consume_json_value_free(value_id), 0);

		assert_eq!(moq_consume_track_cancel(frame_consumer), 0);
		assert_eq!(frames.recv_terminal(), 0);
		assert_eq!(moq_consume_datagrams_cancel(datagram_consumer), 0);
		assert_eq!(datagrams.recv_terminal(), 0);
		assert_eq!(moq_consume_json_cancel(value_consumer), 0);
		assert_eq!(values.recv_terminal(), 0);
	}

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn timestamp_writes_refuse_out_of_range_and_mismatch() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"timestamp-refusals");
	let name = b"data";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	for invalid in [
		moq_timestamp {
			value: 0,
			scale: 0,
			has_scale: true,
		},
		moq_timestamp {
			value: 0,
			scale: 1 << 62,
			has_scale: true,
		},
		moq_timestamp {
			value: 1 << 61,
			scale: 1_000_000,
			has_scale: true,
		},
	] {
		assert_eq!(
			unsafe { moq_publish_track_frame(track, name.as_ptr(), name.len(), &invalid) },
			MOQ_ERROR_TIMESTAMP_OVERFLOW,
			"{invalid:?}"
		);
	}
	assert_eq!(
		unsafe { moq_publish_track_frame(track, name.as_ptr(), name.len(), std::ptr::null()) },
		MOQ_ERROR_INVALID_POINTER
	);
	assert_eq!(
		unsafe { moq_publish_track_frame(track, name.as_ptr(), name.len(), &moq_timestamp::unscaled(0)) },
		MOQ_ERROR_MOQ
	);

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn raw_track_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"raw-track";
	let broadcast = publish_broadcast(origin, path);

	// A raw, non-media track: arbitrary bytes, no codec/container/catalog.
	let track_name = b"data";
	let track = id(unsafe {
		moq_publish_track(
			broadcast,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			&MICRO_TRACK,
		)
	});

	let consume = request_broadcast(origin, path);

	let frame_cb = Callback::new();
	// This round trip verifies every published frame. Allow the first group to
	// finish draining if the second becomes visible while the callback runs.
	let subscription = moq_subscription {
		delay: moq_delay {
			max_us: 1_000_000,
			..moq_delay::default()
		},
		ranges: std::ptr::null(),
		ranges_len: 0,
	};
	let consumer = id(unsafe {
		moq_consume_track(
			consume,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			&subscription,
			Some(channel_callback),
			frame_cb.ptr,
		)
	});

	// One-frame-per-group convenience write with an explicit timestamp.
	let payload = b"hello raw track";
	let timestamp_us = 12_345;
	assert_eq!(
		unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(timestamp_us)) },
		0
	);

	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: true, // should be overwritten with false
	};
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, payload);
	assert_eq!(read_timestamp(frame.timestamp), micros(timestamp_us));
	assert!(!frame.keyframe, "raw frames have no keyframe flag");
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	// Multi-frame group via the explicit group API, starting at a time converted to the
	// track's microseconds. A start that doesn't move past the last group is refused.
	let parts: [(&[u8], u64); 2] = [(b"part-0", 20_000), (b"part-1", 30_000)];
	assert!(unsafe { moq_publish_track_group(track, parts[0].0.as_ptr(), parts[0].0.len(), std::ptr::null()) } < 0);
	assert!(track_group(track, parts[0].0, micros(timestamp_us)) < 0);
	let start = moq_timestamp {
		value: 20,
		scale: 1_000,
		has_scale: true,
	};
	let group = id(track_group(track, parts[0].0, start));
	let mut key = 0;
	assert_eq!(unsafe { moq_publish_group_start(group, &mut key) }, 0);
	assert_eq!(key, 20_000);
	for (part, timestamp_us) in &parts[1..] {
		let (part, timestamp_us) = (*part, *timestamp_us);
		assert_eq!(
			unsafe { moq_publish_group_frame(group, part.as_ptr(), part.len(), &micros(timestamp_us)) },
			0
		);
	}
	assert_eq!(moq_publish_group_finish(group), 0);

	for (expected, timestamp_us) in parts {
		let frame_id = id(frame_cb.recv());
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: std::ptr::null(),
			keyframe: false,
		};
		assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
		let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
		assert_eq!(received, expected);
		assert_eq!(read_timestamp(frame.timestamp), micros(timestamp_us));
		assert_eq!(moq_consume_track_read_free(frame_id), 0);
	}

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	// The task delivers one final terminal callback after close; drain it
	// before the Callback (user_data) drops.
	assert_eq!(frame_cb.recv_terminal(), 0, "clean close delivers terminal 0");
	assert!(moq_consume_track_cancel(consumer) < 0, "double-close should fail");
	assert_eq!(moq_publish_track_finish(track), 0);
	assert!(moq_publish_track_finish(track) < 0, "double-close should fail");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A datagram track captures its clock at creation, including on the first request.
/// Freeze just that clock so a descheduled callback cannot lose the only datagram to
/// expiry. Leave the runtime and subscription deadlines alone.
fn with_frozen_datagram_clock<T>(create: impl FnOnce() -> T) -> T {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	create()
}

/// Wait until a datagram producer has a reader.
fn wait_datagram_reader(track: u32) {
	let mut datagrams = State::lock()
		.publish
		.datagram_producer(Id::try_from(track).unwrap())
		.expect("a datagram track");
	let reader = kio::wait(|waiter| {
		loop {
			if std::task::ready!(datagrams.poll_priority_changed(waiter)).is_some() {
				return std::task::Poll::Ready(());
			}
		}
	});
	crate::ffi::RUNTIME
		.block_on(async { kio::clock::timeout(TIMEOUT, reader).await })
		.expect("no datagram reader arrived");
}
#[test]
fn json_snapshot_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"json-snapshot";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"meta";
	let config = moq_json_snapshot_config { deltas: true };
	let producer = id(unsafe {
		moq_publish_json_snapshot(
			broadcast,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			&config,
		)
	});

	let consume = request_broadcast(origin, path);

	let value_cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_json_snapshot(
			consume,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			Some(channel_callback),
			value_cb.ptr,
		)
	});

	let mut last = 0;
	for expected in [r#"{"a":1}"#, r#"{"a":2}"#] {
		// Nothing stamps a write for the caller, so a NULL timestamp publishes nothing.
		assert_eq!(
			unsafe {
				moq_publish_json_snapshot_update(producer, r#"{"a":0}"#.as_ptr() as *const c_char, 7, std::ptr::null())
			},
			MOQ_ERROR_INVALID_POINTER
		);
		let now = catalog_now(broadcast);
		assert_eq!(
			unsafe {
				moq_publish_json_snapshot_update(producer, expected.as_ptr() as *const c_char, expected.len(), &now)
			},
			0
		);
		let value_id = id(value_cb.recv());
		let mut value = moq_json_value {
			json: std::ptr::null(),
			json_len: 0,
			timestamp: std::ptr::null(),
		};
		assert_eq!(unsafe { moq_consume_json_value(value_id, &mut value) }, 0);
		let at = read_timestamp(value.timestamp);
		assert!(at.value >= last);
		last = at.value;
		let received = unsafe { std::slice::from_raw_parts(value.json.cast::<u8>(), value.json_len) };
		assert_eq!(
			serde_json::from_slice::<serde_json::Value>(received).unwrap(),
			serde_json::from_str::<serde_json::Value>(expected).unwrap()
		);
		assert_eq!(moq_consume_json_value_free(value_id), 0);
	}

	assert_eq!(moq_consume_json_cancel(consumer), 0);
	assert_eq!(value_cb.recv_terminal(), 0, "clean close delivers terminal 0");
	assert!(moq_consume_json_cancel(consumer) < 0, "double-close should fail");
	assert_eq!(moq_publish_json_snapshot_finish(producer), 0);
	assert!(
		moq_publish_json_snapshot_finish(producer) < 0,
		"double-close should fail"
	);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn json_stream_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"json-stream";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"events";
	let producer =
		id(unsafe { moq_publish_json_stream(broadcast, track_name.as_ptr() as *const c_char, track_name.len()) });

	let consume = request_broadcast(origin, path);

	let value_cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_json_stream(
			consume,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			Some(channel_callback),
			value_cb.ptr,
		)
	});

	let mut last = 0;
	for expected in [r#"{"n":0}"#, r#"{"n":1}"#, r#"{"n":2}"#] {
		// Nothing stamps a write for the caller, so a NULL timestamp appends nothing.
		assert_eq!(
			unsafe {
				moq_publish_json_stream_append(producer, r#"{"n":-1}"#.as_ptr() as *const c_char, 8, std::ptr::null())
			},
			MOQ_ERROR_INVALID_POINTER
		);
		let now = catalog_now(broadcast);
		assert_eq!(
			unsafe {
				moq_publish_json_stream_append(producer, expected.as_ptr() as *const c_char, expected.len(), &now)
			},
			0
		);
		let value_id = id(value_cb.recv());
		let mut value = moq_json_value {
			json: std::ptr::null(),
			json_len: 0,
			timestamp: std::ptr::null(),
		};
		assert_eq!(unsafe { moq_consume_json_value(value_id, &mut value) }, 0);
		let at = read_timestamp(value.timestamp);
		assert!(at.value >= last);
		last = at.value;
		let received = unsafe { std::slice::from_raw_parts(value.json.cast::<u8>(), value.json_len) };
		assert_eq!(
			serde_json::from_slice::<serde_json::Value>(received).unwrap(),
			serde_json::from_str::<serde_json::Value>(expected).unwrap()
		);
		assert_eq!(moq_consume_json_value_free(value_id), 0);
	}

	// A timestamp at another scale is floored to the track's milliseconds.
	let expected = r#"{"n":3}"#;
	let at = moq_timestamp {
		value: (last + 1_000) * 90 + 45,
		scale: 90_000,
		has_scale: true,
	};
	assert_eq!(
		unsafe { moq_publish_json_stream_append(producer, expected.as_ptr() as *const c_char, expected.len(), &at) },
		0
	);
	let value_id = id(value_cb.recv());
	let mut value = moq_json_value {
		json: std::ptr::null(),
		json_len: 0,
		timestamp: std::ptr::null(),
	};
	assert_eq!(unsafe { moq_consume_json_value(value_id, &mut value) }, 0);
	let read = read_timestamp(value.timestamp);
	assert_eq!((read.value, read.scale), (last + 1_000, 1_000));
	assert_eq!(moq_consume_json_value_free(value_id), 0);

	assert_eq!(moq_consume_json_cancel(consumer), 0);
	assert_eq!(value_cb.recv_terminal(), 0, "clean close delivers terminal 0");
	assert!(moq_consume_json_cancel(consumer) < 0, "double-close should fail");
	assert_eq!(moq_publish_json_stream_finish(producer), 0);
	assert!(moq_publish_json_stream_finish(producer) < 0, "double-close should fail");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// C keeps its one-push-per-callback contract, including a late join at a multi-record header.
#[test]
fn json_window_checkpoint_callbacks() {
	let origin = id(moq_origin_create());
	let path = b"json-window";
	let broadcast = publish_broadcast(origin, path);
	let name = b"events";
	let track = publish_named_track(broadcast, name);
	let group = id(track_group(track, br#"{"offset":7,"records":[10,20]}"#, micros(100)));
	let push = br#"{"push":30}"#;
	assert_eq!(
		unsafe { moq_publish_group_frame(group, push.as_ptr(), push.len(), &micros(200)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(moq_publish_track_finish(track), 0);

	let consume = request_broadcast(origin, path);
	let cb = Callback::new();
	id(unsafe {
		moq_consume_json_window(
			consume,
			name.as_ptr().cast(),
			name.len(),
			Some(channel_callback),
			cb.ptr,
		)
	});
	for (index, value, at) in [(7, b"10", 100), (8, b"20", 100), (9, b"30", 200)] {
		let handle = id(cb.recv());
		let mut event: moq_json_window_event = unsafe { std::mem::zeroed() };
		assert_eq!(unsafe { moq_consume_json_window_event(handle, &mut event) }, 0);
		assert_eq!(event.kind, moq_json_window_kind::MOQ_JSON_WINDOW_KIND_PUSH);
		assert_eq!(event.start..event.end, index..index + 1);
		assert_eq!(read_timestamp(event.timestamp), micros(at));
		assert_eq!(
			unsafe { std::slice::from_raw_parts(event.json.cast::<u8>(), event.json_len) },
			value
		);
		assert_eq!(moq_consume_json_window_event_free(handle), 0);
	}
	assert_eq!(cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn close_invalid_or_zero_ids() {
	assert!(moq_origin_close(9999) < 0);
	assert!(moq_session_close(9999) < 0);
	assert!(moq_publish_close(9999) < 0);
	assert!(moq_consume_close(9999) < 0);
	assert!(moq_consume_read_free(9999) < 0);

	assert!(moq_origin_close(0) < 0);
	assert!(moq_session_close(0) < 0);
	assert!(moq_publish_close(0) < 0);
}
#[test]
fn publish_close_releases_the_handle() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"close/twice");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert!(moq_publish_close(broadcast) < 0, "a closed handle is released");
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn announced_free_lifecycle() {
	let origin = id(moq_origin_create());
	let path = b"announced-free";
	let broadcast = publish_broadcast(origin, path);

	let ann_cb = Callback::new();
	let ann_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), ann_cb.ptr) });

	// The first callback is the announcement for our broadcast.
	let (announced, mut info) = ann_cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	let got = unsafe { std::slice::from_raw_parts(info.prefix.cast::<u8>(), info.prefix_len) };
	assert_eq!(got, path, "announced prefix should match");

	// Freeing the record succeeds once; the handle is then unknown.
	assert_eq!(moq_origin_announced_free(announced), 0);
	assert!(moq_origin_announced_free(announced) < 0, "double-free should fail");
	assert!(
		unsafe { moq_origin_announced_info(announced, &mut info) } < 0,
		"info on a freed handle should fail"
	);

	// Stop the listener and drain its terminal callback before the Callback drops.
	assert_eq!(moq_origin_announced_cancel(ann_task), 0);
	ann_cb.recv_terminal();

	assert_eq!(moq_origin_close(origin), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}
#[test]
fn double_close_all_resource_types() {
	let origin = id(moq_origin_create());
	assert_eq!(moq_origin_close(origin), 0);
	assert!(moq_origin_close(origin) < 0);

	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"double-close-all-resource-types");
	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media = id(publish_audio(broadcast, format, &init, None));

	assert_eq!(moq_publish_media_finish(media), 0);
	assert!(moq_publish_media_finish(media) < 0);
	assert_eq!(moq_publish_close(broadcast), 0);

	let origin = id(moq_origin_create());
	let path = b"double-close-test";
	let broadcast = publish_broadcast(origin, path);
	let init = opus_head();
	let media = id(publish_audio(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });

	let catalog_id = id(catalog_cb.recv());

	let frame_cb = Callback::new();
	let track = id(unsafe { moq_consume_audio(catalog_id, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	let payload = b"test";
	assert_eq!(
		unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(1_000_000)) },
		0
	);
	let frame_id = id(frame_cb.recv());

	assert_eq!(moq_consume_read_free(frame_id), 0);
	assert!(moq_consume_read_free(frame_id) < 0);

	assert_eq!(moq_consume_audio_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "audio close delivers terminal 0");
	assert!(moq_consume_audio_cancel(track) < 0);

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert!(moq_consume_catalog_free(catalog_id) < 0);

	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert!(moq_consume_catalog_cancel(catalog_task) < 0);

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn unknown_format() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"unknown-format");
	let _guard = Guard(Some(|| {
		moq_publish_close(broadcast);
	}));

	// A format is an enum now, so the only bad value C can still supply is an out-of-range
	// code. That must be an error rather than a transmute into an invalid discriminant.
	let config = moq_audio_init {
		format: 9999,
		init: std::ptr::null(),
		init_len: 0,
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_audio_hint::default(),
	};
	let ret = unsafe { moq_publish_audio(broadcast, &config) };
	assert!(ret < 0, "an out-of-range format code should fail");
}

const MICRO_TRACK: moq_track_info = moq_track_info {
	priority: 0,
	max_age_us: 0,
	max_age_unlimited: false,
	timescale: 1_000_000,
	refresh: 0,
	refresh_present: false,
	refresh_interval_us: 0,
	refresh_interval_present: false,
	compression: 0,
};

/// The C form of `info`, for accepting a request with the info a track was first published with.
fn c_track_info(info: &moq_net::track::Info) -> moq_track_info {
	let refresh = info.refresh;
	moq_track_info {
		priority: info.priority,
		max_age_us: info.max_age.map_or(0, |age| age.as_micros() as u64),
		max_age_unlimited: info.max_age.is_none(),
		timescale: info.timescale.map_or(0, |scale| scale.as_u64()),
		refresh: refresh.ratio.unwrap_or(0),
		refresh_present: refresh.ratio.is_some(),
		refresh_interval_us: refresh.interval.map_or(0, |interval| interval.as_micros() as u64),
		refresh_interval_present: refresh.interval.is_some(),
		compression: moq_compression::MOQ_COMPRESSION_NONE as u32,
	}
}
#[test]
fn video_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"video-test";
	let broadcast = publish_broadcast(origin, path);

	let init = h264_init();
	let format = moq_video_format::MOQ_VIDEO_FORMAT_H264;
	let media = id(publish_video(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });

	let catalog_id = id(catalog_cb.recv());

	let mut video_cfg = moq_video_config {
		preference: 0,
		name: std::ptr::null(),
		name_len: 0,
		label: std::ptr::null(),
		label_len: 0,
		codec: std::ptr::null(),
		codec_len: 0,
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 0,
		coded_height: 0,
		container: moq_container::default(),
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(
		unsafe { moq_consume_video_config(catalog_id, 0, &mut video_cfg) },
		0,
		"video config should succeed for avc3 H.264 track"
	);

	let codec = unsafe {
		std::str::from_utf8(std::slice::from_raw_parts(
			video_cfg.codec.cast::<u8>(),
			video_cfg.codec_len,
		))
	}
	.unwrap();
	assert!(
		codec.starts_with("avc1.") || codec.starts_with("avc3."),
		"codec should be avc1/avc3, got {codec}"
	);

	assert_eq!(video_cfg.coded_width, 1280);
	assert_eq!(video_cfg.coded_height, 720);

	let mut audio_cfg = moq_audio_config {
		name: std::ptr::null(),
		name_len: 0,
		label: std::ptr::null(),
		label_len: 0,
		codec: std::ptr::null(),
		codec_len: 0,
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 0,
		channel_count: 0,
		container: moq_container::default(),
		jitter_us: 0,
		has_jitter: false,
		warmup_us: 0,
		has_warmup: false,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert!(
		unsafe { moq_consume_audio_config(catalog_id, 0, &mut audio_cfg) } < 0,
		"audio config should fail (no audio tracks)"
	);

	let frame_cb = Callback::new();
	let track = id(unsafe { moq_consume_video(catalog_id, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	let keyframe = [0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC];
	assert_eq!(
		unsafe { moq_publish_media_frame(media, keyframe.as_ptr(), keyframe.len(), micros(0)) },
		0
	);

	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { encoded_frame(frame_id, &mut frame) }, 0);
	assert_eq!(read_timestamp(frame.timestamp), micros(0));
	assert!(frame.payload_size > 0, "frame should have payload data");

	assert_eq!(moq_consume_read_free(frame_id), 0);
	assert_eq!(moq_consume_video_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "video close delivers terminal 0");
	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn audio_raw_publish() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"audio-raw-publish-test");

	let name = b"audio";
	let input = moq_audio_encoder_input {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 48_000,
		channels: 2,
	};
	let output = moq_audio_encoder_output {
		codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
		sample_rate: 0,
		channels: 0,
		bitrate: 0,
		frame_duration_us: 20_000,
	};
	let producer = id(unsafe {
		moq_encode_audio(
			broadcast,
			name.as_ptr() as *const c_char,
			name.len(),
			&input,
			&output,
			std::ptr::null(),
		)
	});

	// 20 ms of silence: interleaved stereo f32 at 48 kHz, one encoded frame's worth.
	let samples = vec![0.0f32; 960 * 2];
	let pcm = unsafe { std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), std::mem::size_of_val(&samples[..])) };
	let frame = moq_audio_frame {
		timestamp: micros(0),
		data: pcm.as_ptr(),
		data_size: pcm.len(),
	};
	assert_eq!(unsafe { moq_encode_audio_frame(producer, &frame) }, 0);

	assert_eq!(moq_encode_audio_finish(producer), 0);
	assert!(moq_encode_audio_finish(producer) < 0, "double-finish should fail");
	assert!(
		unsafe { moq_encode_audio_frame(producer, &frame) } < 0,
		"a finished producer should take no more frames"
	);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A mid-gray RGBA frame, encodable without a camera.
fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
	vec![0x80u8; width as usize * height as usize * 4]
}
#[test]
fn video_raw_publish_rejects_frame_size_mismatch() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"video-raw-mismatch-test");

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let producer = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });

	// A 640x480 buffer against a 320x240 encoder: the frame carries no dimensions
	// of its own, so this is caught as a wrong-sized picture.
	let rgba = gray_rgba(640, 480);
	let frame = moq_video_encoder_frame {
		timestamp: micros(0),
		data: rgba.as_ptr(),
		data_size: rgba.len(),
	};
	assert!(unsafe { moq_encode_video_frame(producer, &frame) } < 0);

	assert_eq!(moq_encode_video_finish(producer), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn video_raw_publish_rejects_invalid_config() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"video-raw-invalid-test");

	let valid_input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let valid_output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};

	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				std::ptr::null(),
				&valid_output,
				std::ptr::null(),
			)
		} < 0
	);
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&valid_input,
				std::ptr::null(),
				std::ptr::null(),
			)
		} < 0
	);

	let bad_format = moq_video_encoder_input {
		format: 99,
		..valid_input
	};
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&bad_format,
				&valid_output,
				std::ptr::null(),
			)
		} < 0
	);

	let zero_framerate = moq_video_encoder_input {
		framerate: moq_video_frame_rate {
			numerator: 0,
			denominator: 1,
		},
		..valid_input
	};
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&zero_framerate,
				&valid_output,
				std::ptr::null(),
			)
		} < 0
	);
	let zero_denominator = moq_video_encoder_input {
		framerate: moq_video_frame_rate {
			numerator: 30_000,
			denominator: 0,
		},
		..valid_input
	};
	let refused = unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&zero_denominator,
			&valid_output,
			std::ptr::null(),
		)
	};
	assert!(refused < 0 && refused != MOQ_ERROR_PANIC);

	// Regression: dimensions arrive as a raw `u32` pair, and their product used to
	// overflow the default-bitrate estimate inside the encoder. It has to be refused
	// as invalid, not reach the host as a caught panic.
	let unrepresentable = moq_video_encoder_input {
		width: u32::MAX - 1,
		height: u32::MAX - 1,
		..valid_input
	};
	let refused = unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&unrepresentable,
			&valid_output,
			std::ptr::null(),
		)
	};
	assert!(refused < 0 && refused != MOQ_ERROR_PANIC, "{refused}");

	// A size no encoder can take, but whose arithmetic is fine, is the backend's
	// call rather than the boundary's: it must not be swept up by the check above.
	// Asserted on the reason, not just the code, since a backend refusing it looks
	// the same from the outside as the boundary refusing it. Wide rather than
	// huge: the probe fills a frame of this size before the backend refuses it, so
	// 65534x65534 costs seconds here, and moq-video's `validate_encodable` test
	// already pins that its arithmetic passes.
	let merely_huge = moq_video_encoder_input {
		width: 65534,
		height: 2,
		..valid_input
	};
	let huge = unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&merely_huge,
			&valid_output,
			std::ptr::null(),
		)
	};
	if huge > 0 {
		assert_eq!(moq_encode_video_finish(id(huge)), 0);
	} else {
		let reason = unsafe { std::ffi::CStr::from_ptr(moq_error()) }.to_str().unwrap();
		assert!(
			!reason.contains("too large to represent"),
			"the representability check rejected a size it should have left to the backend: {reason}"
		);
	}

	let bad_codec = moq_video_encoder_output {
		codec: 99,
		..valid_output
	};
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&valid_input,
				&bad_codec,
				std::ptr::null(),
			)
		} < 0
	);

	let bad_kind = moq_video_encoder_output {
		backend: 99,
		..valid_output
	};
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&valid_input,
				&bad_kind,
				std::ptr::null(),
			)
		} < 0
	);

	// Handles for a producer that was never created.
	assert!(moq_encode_video_cut(0) < 0);
	assert!(moq_encode_video_bitrate(0, 1_000_000) < 0);
	assert!(moq_encode_video_finish(0) < 0);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
#[test]
fn null_pointer_handling() {
	assert_eq!(
		unsafe { encoded_frame(9999, std::ptr::null_mut()) },
		-6,
		"null dst should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe { moq_consume_video_config(9999, 0, std::ptr::null_mut()) },
		-6,
		"null dst should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe { moq_consume_audio_config(9999, 0, std::ptr::null_mut()) },
		-6,
		"null dst should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe { moq_origin_announced_info(9999, std::ptr::null_mut()) },
		-6,
		"null dst should return InvalidPointer (-6)"
	);
}
#[test]
fn session_connect_invalid_url() {
	let url = b"not a valid url!!!";
	let ret = unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			std::ptr::null(),
			0,
			0,
			None,
			std::ptr::null_mut(),
		)
	};
	assert!(ret < 0, "connecting with an invalid URL should fail immediately");
}

/// Borrow a `&str` as the `moq_string` the list setters take.
fn moq_str(s: &str) -> moq_string {
	moq_string {
		data: s.as_ptr() as *const c_char,
		len: s.len(),
	}
}

/// A zeroed config, which is what a C caller gets from `memset` or `{0}` and must
/// mean "the defaults" for every knob.
fn client_config() -> moq_client_config {
	unsafe { std::mem::zeroed() }
}

/// Dial `moqt://localhost:1` with `config` and return the raw status.
fn dial(config: Option<&moq_client_config>) -> i32 {
	let url = b"moqt://localhost:1";
	unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			config.map_or(std::ptr::null(), |c| c as *const _),
			0,
			0,
			Some(ignore_state),
			std::ptr::null_mut(),
		)
	}
}

/// The native config a zeroed struct produces, which is the thing every default
/// assertion below is really about.
fn parsed(config: &moq_client_config) -> crate::client::Config {
	unsafe { crate::parse_client(Some(config)) }.expect("config should parse")
}
#[test]
fn a_null_config_dials_with_the_defaults() {
	let defaults = crate::client::Config::default();
	let parsed = unsafe { crate::parse_client(None) }.expect("NULL is the defaults");
	assert_eq!(parsed.connect.backoff.initial, defaults.connect.backoff.initial);
	assert_eq!(
		parsed.connect.websocket.resolve().enabled,
		defaults.connect.websocket.resolve().enabled
	);
}
#[test]
fn a_zeroed_config_is_the_defaults() {
	let defaults = crate::client::Config::default();
	let parsed = parsed(&client_config());

	assert_eq!(parsed.connect.backoff.initial, defaults.connect.backoff.initial);
	assert_eq!(parsed.connect.backoff.multiplier, defaults.connect.backoff.multiplier);
	assert_eq!(parsed.connect.backoff.max, defaults.connect.backoff.max);
	assert_eq!(parsed.connect.backoff.timeout, defaults.connect.backoff.timeout);
	assert_eq!(
		parsed.connect.websocket.resolve().enabled,
		defaults.connect.websocket.resolve().enabled
	);
	assert_eq!(
		parsed.connect.websocket.resolve().delay,
		defaults.connect.websocket.resolve().delay
	);
	assert_eq!(parsed.connect.version, defaults.connect.version);
	assert_eq!(parsed.connect.bind, defaults.connect.bind);
	assert!(parsed.connect.tls.fingerprint.is_empty());
	assert!(parsed.connect.tls.root.is_empty());
	assert!(parsed.quic.gso.is_none());
	assert!(parsed.quic.mtu_discovery.is_none());
	assert!(parsed.quic.resolve().keylog.is_none());
}
#[test]
fn config_versions_round_trip() {
	let versions = [moq_str("moq-lite-05"), moq_str("moq-transport-22")];
	let mut config = client_config();
	config.versions = versions.as_ptr();
	config.versions_len = versions.len();
	assert_eq!(parsed(&config).connect.version.len(), 2);

	// An empty list is no pin at all, so the default set is offered.
	let mut config = client_config();
	config.versions_len = 0;
	assert_eq!(
		parsed(&config).connect.version,
		crate::client::Config::default().connect.version
	);
}
#[test]
fn config_rejects_an_unknown_version() {
	let versions = [moq_str("moq-lite-05"), moq_str("moq-carrier-pigeon-01")];
	let mut config = client_config();
	config.versions = versions.as_ptr();
	config.versions_len = versions.len();

	assert_eq!(dial(Some(&config)), Error::InvalidConfig(String::new()).code());
}
#[test]
fn config_rejects_a_bad_bind_address() {
	let good = "127.0.0.1:0";
	let mut config = client_config();
	config.bind = good.as_ptr() as *const c_char;
	config.bind_len = good.len();
	assert_eq!(parsed(&config).connect.bind, Some(good.parse().unwrap()));

	let bad = "not-an-address";
	let mut config = client_config();
	config.bind = bad.as_ptr() as *const c_char;
	config.bind_len = bad.len();
	assert_eq!(dial(Some(&config)), Error::InvalidConfig(String::new()).code());
}
#[test]
fn config_optional_strings_are_unset_when_null_or_empty() {
	let name = "relay.example.com";
	let mut config = client_config();
	config.tls_host_name = name.as_ptr() as *const c_char;
	config.tls_host_name_len = name.len();
	assert_eq!(parsed(&config).connect.tls.host_name.as_deref(), Some(name));

	// NULL and empty both mean "unset".
	let config = client_config();
	assert_eq!(parsed(&config).connect.tls.host_name, None);

	let mut config = client_config();
	config.tls_host_name = "".as_ptr() as *const c_char;
	config.tls_host_name_len = 0;
	assert_eq!(parsed(&config).connect.tls.host_name, None);
}
#[test]
fn config_rejects_malformed_tls_fingerprints() {
	for invalid in ["not-hex", "abcd"] {
		let fingerprints = [moq_str(invalid)];
		let mut config = client_config();
		config.tls_fingerprints = fingerprints.as_ptr();
		config.tls_fingerprints_len = fingerprints.len();
		assert_eq!(dial(Some(&config)), Error::InvalidConfig(String::new()).code());
	}

	let valid_value = "ab".repeat(32);
	let valid = [moq_str(&valid_value)];
	let mut config = client_config();
	config.tls_fingerprints = valid.as_ptr();
	config.tls_fingerprints_len = valid.len();
	assert_eq!(parsed(&config).connect.tls.fingerprint, vec![valid_value]);
}
#[test]
fn config_rejects_unknown_congestion_control() {
	let bogus = "sideways";
	let mut config = client_config();
	config.quic_congestion_control = bogus.as_ptr() as *const c_char;
	config.quic_congestion_control_len = bogus.len();
	assert_eq!(dial(Some(&config)), Error::InvalidConfig(String::new()).code());

	// A released family name is refused like any unknown word.
	let delay = "delay";
	let mut config = client_config();
	config.quic_congestion_control = delay.as_ptr() as *const c_char;
	config.quic_congestion_control_len = delay.len();
	assert_eq!(dial(Some(&config)), Error::InvalidConfig(String::new()).code());

	let kbr = "kbr";
	let mut config = client_config();
	config.quic_congestion_control = kbr.as_ptr() as *const c_char;
	config.quic_congestion_control_len = kbr.len();
	assert_eq!(
		parsed(&config).quic.congestion_control,
		Some(moq_tokio::quic::CongestionControl::Kbr)
	);

	let cubic = "cubic";
	let mut config = client_config();
	config.quic_congestion_control = cubic.as_ptr() as *const c_char;
	config.quic_congestion_control_len = cubic.len();
	assert_eq!(
		parsed(&config).quic.congestion_control,
		Some(moq_tokio::quic::CongestionControl::Cubic)
	);

	// NULL leaves it on the backend default, so the knob can stay automatic.
	assert!(parsed(&client_config()).quic.congestion_control.is_none());
}

fn publish_named_track(broadcast: u32, name: &[u8]) -> u32 {
	id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) })
}

fn listen(cb: &Callback) -> (u32, String, String) {
	let bind = "127.0.0.1:0";
	let generate = [moq_str("localhost")];
	let mut config: moq_server_config = unsafe { std::mem::zeroed() };
	config.bind = bind.as_ptr() as *const c_char;
	config.bind_len = bind.len();
	config.tls_generate = generate.as_ptr();
	config.tls_generate_len = generate.len();
	let server = id(unsafe { moq_server_listen(&config, Some(channel_callback), cb.ptr) });

	let mut addr = moq_str("");
	assert_eq!(unsafe { moq_server_addr(server, &mut addr) }, 0);
	let addr = borrowed_string(addr.data, addr.len).unwrap();

	let count = unsafe { moq_server_fingerprints(server, std::ptr::null_mut(), 0) };
	assert!(count > 0, "a generated certificate has a fingerprint, got {count}");
	let mut fingerprints = vec![moq_str(""); count as usize];
	assert_eq!(
		unsafe { moq_server_fingerprints(server, fingerprints.as_mut_ptr(), fingerprints.len()) },
		count
	);
	let fingerprint = borrowed_string(fingerprints[0].data, fingerprints[0].len).unwrap();

	(server, addr, fingerprint)
}

/// Dial `url`, pinning `fingerprint`, announcing `publish` to the peer and with `consume`
/// receiving the peer's broadcasts.
fn dial_pinned(url: &str, fingerprint: &str, publish: u32, consume: u32, user_data: *mut c_void) -> u32 {
	let fingerprints = [moq_str(fingerprint)];
	let mut config = client_config();
	config.tls_fingerprints = fingerprints.as_ptr();
	config.tls_fingerprints_len = fingerprints.len();
	config.tls_host_name = "localhost".as_ptr() as *const c_char;
	config.tls_host_name_len = "localhost".len();
	id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			&config,
			publish,
			consume,
			Some(state_callback),
			user_data,
		)
	})
}
#[tokio::test]
async fn a_background_panic_reaches_the_terminal_callback_and_keeps_another_origin_working() {
	let callback = Callback::new();
	let status = unsafe { crate::ffi::OnStatus::new(callback.ptr, Some(channel_callback)) }.unwrap();
	let origin = id(moq_origin_create());
	let task = crate::ffi::RUNTIME.spawn(async move {
		let result = crate::ffi::run(async {
			panic!("injected background panic");
			#[expect(
				unreachable_code,
				reason = "the panic is the point; the `Ok` names the future's output type"
			)]
			Ok::<(), Error>(())
		})
		.await;
		status.call(result);
	});
	assert!(task.await.is_ok(), "background panic lost the terminal callback");
	assert_eq!(callback.rx.try_recv().unwrap(), MOQ_ERROR_PANIC);
	let broadcast = publish_broadcast(origin, b"survivor");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

// Existing payload controls require a frame, while the tagged-read control covers breaks.
unsafe fn encoded_frame(id: u32, dst: *mut moq_frame) -> i32 {
	if dst.is_null() {
		return unsafe { moq_consume_read(id, std::ptr::null_mut()) };
	}
	let mut read = std::mem::MaybeUninit::<moq_media_read>::uninit();
	let status = unsafe { moq_consume_read(id, read.as_mut_ptr()) };
	if status == 0 {
		let read = unsafe { read.assume_init() };
		assert_eq!(read.kind, moq_decode_read_kind::MOQ_DECODE_READ_FRAME);
		unsafe {
			*dst = read.frame;
		}
	}
	status
}
#[test]
fn header_declares_every_enum() {
	let header = include_str!(concat!(env!("OUT_DIR"), "/include/moq.h"));
	for name in ["moq_order", "moq_refresh", "moq_demand", "moq_compression"] {
		assert!(
			header.contains(&format!("typedef enum {name} {{")),
			"{name} missing from moq.h"
		);
	}
}

#[test]
fn unpublishable_catalog_containers_are_rejected() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"container-reject");

	let name = "video";
	let codec = "vp8";
	let config = |container| moq_video_config {
		preference: 0,
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 0,
		coded_height: 0,
		container,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};

	// UNKNOWN only ever comes out of a catalog: we keep none of the original JSON, so
	// there is nothing to write back.
	let unknown = config(moq_container {
		kind: moq_container_kind::MOQ_CONTAINER_KIND_UNKNOWN as u32,
		init: std::ptr::null(),
		init_len: 0,
	});
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &unknown) },
		-15,
		"unknown container should return InvalidCode (-15)"
	);

	let garbage = config(moq_container {
		kind: 12345,
		init: std::ptr::null(),
		init_len: 0,
	});
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &garbage) },
		-15,
		"out of range container should return InvalidCode (-15)"
	);

	let cmaf = config(moq_container {
		kind: moq_container_kind::MOQ_CONTAINER_KIND_CMAF as u32,
		init: std::ptr::null(),
		init_len: 0,
	});
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &cmaf) },
		-6,
		"cmaf without an init segment should return InvalidPointer (-6)"
	);

	// CTS is decode-only: nothing this library writes produces it, so it is never advertised.
	let cts = config(moq_container {
		kind: moq_container_kind::MOQ_CONTAINER_KIND_CTS as u32,
		init: std::ptr::null(),
		init_len: 0,
	});
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &cts) },
		crate::MOQ_ERROR_UNSUPPORTED_CONFIG
	);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn subscription_ranges_parse() {
	let parse = |ranges: &[moq_range], null: bool| {
		let subscription = moq_subscription {
			delay: moq_delay::default(),
			ranges: if null { std::ptr::null() } else { ranges.as_ptr() },
			ranges_len: ranges.len(),
		};
		unsafe { crate::api::parse_subscription(&subscription) }.map(|(subscription, _)| subscription.ranges)
	};
	let span = moq_range {
		start: time(1_500),
		start_present: true,
		end: time(1_999),
		end_present: true,
		..Default::default()
	};
	assert_eq!(
		parse(&[span], false).unwrap(),
		vec![moq_net::track::Range::from(moq_net::track::Start::Time(1_500)).with_end(1_999)]
	);
	assert_eq!(parse(&[], false).unwrap(), Vec::new());
	assert_eq!(
		parse(&[], true).unwrap(),
		[moq_net::track::Range::ALL],
		"NULL is one range with no start, which the delay places"
	);

	assert_eq!(
		parse(&[moq_range::default()], false).unwrap(),
		vec![moq_net::track::Range::ALL]
	);
	// An absent time is never read, so its scale is never checked.
	assert_eq!(
		parse(
			&[moq_range {
				start: micros(1),
				start_present: false,
				end: micros(1),
				end_present: false,
				..Default::default()
			}],
			false
		)
		.unwrap(),
		vec![moq_net::track::Range::ALL]
	);
	assert!(matches!(
		parse(&[moq_range { end: micros(1), ..span }], false),
		Err(crate::Error::Moq(_))
	));
}

#[test]
fn a_stalled_encode_does_not_block_unrelated_calls() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"video-raw-stall-test");

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let stalled = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });
	let other = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });

	let consume = consume_local(broadcast);
	let (reader, frames) = subscribe_named_track(consume, b"1.avc3");
	wait_video_viewer(other);

	// Hold the lock a publish takes for the duration of its encode.
	let handle = State::lock().video.producer(Id::try_from(stalled).unwrap()).unwrap();
	let held = handle.lock();

	let rgba = std::sync::Arc::new(gray_rgba(320, 240));
	let stalling = {
		let rgba = rgba.clone();
		std::thread::spawn(move || publish_gray(stalled, &rgba))
	};

	// Wait until it has resolved the handle, so it is genuinely inside the stalled
	// call rather than still on its way in: the slab holds one reference, this test
	// a second, and the parked publish is the third.
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	while handle.holders() < 3 {
		assert!(kio::clock::now() < deadline, "the publish never reached the encoder");
		std::thread::yield_now();
	}

	// Unrelated work must not be queued behind it. On its own thread so a
	// regression fails this assertion rather than hanging the test.
	let (tx, rx) = mpsc::channel();
	let unrelated = {
		let rgba = rgba.clone();
		std::thread::spawn(move || {
			let _ = tx.send((moq_origin_create(), publish_gray(other, &rgba)));
		})
	};
	let (created, published) = rx
		.recv_timeout(TIMEOUT)
		.expect("an unrelated call was waiting on the stalled encode");
	assert!(created > 0, "creating an origin failed while a producer was stalled");
	assert_eq!(
		published, 0,
		"a second producer could not encode while the first stalled"
	);
	unrelated.join().unwrap();

	// ...and the stalled publish was still in flight the whole time, so the calls
	// above really did overlap it.
	assert_eq!(handle.holders(), 3, "the stalled publish finished early");

	drop(held);
	assert_eq!(stalling.join().unwrap(), 0);

	cancel_track(reader, &frames);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(id(created)), 0);
	assert_eq!(moq_encode_video_finish(stalled), 0);
	assert_eq!(moq_encode_video_finish(other), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn closing_a_broadcast_does_not_block_unrelated_calls_behind_its_encoder() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"video-close-stall-test");

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let stalled = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });

	// Hold the lock an encode takes for the duration of its codec call.
	let handle = State::lock().video.producer(Id::try_from(stalled).unwrap()).unwrap();
	let held = handle.lock();
	let closing = std::thread::spawn(move || moq_publish_close(broadcast));

	// Once the close released the broadcast, unrelated calls must not wait on the encoder. On
	// its own thread so a regression fails this assertion rather than hanging the test.
	let (tx, rx) = mpsc::channel();
	let unrelated = std::thread::spawn(move || {
		let broadcast = Id::try_from(broadcast).unwrap();
		while State::lock().publish.catalog_snapshot(broadcast).is_ok() {
			std::thread::yield_now();
		}
		let _ = tx.send(moq_origin_create());
	});
	let created = rx
		.recv_timeout(TIMEOUT)
		.expect("an unrelated call was waiting on the closing encoder");
	assert!(created > 0, "creating an origin failed while a close was waiting");
	unrelated.join().unwrap();

	drop(held);
	assert_eq!(closing.join().unwrap(), 0);
	assert!(moq_encode_video_finish(stalled) < 0, "the close released the encoder");
	assert_eq!(moq_origin_close(id(created)), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn defaults_report_what_a_zeroed_config_dials() {
	let config = moq_client_defaults();

	let expected = crate::client::Config::default();
	let quic = moq_tokio::quic::Resolved::default();
	let connect = expected.connect.resolve();

	assert!(config.has_connect_timeout);
	assert_eq!(
		config.connect_timeout_us,
		connect.timeout.unwrap_or_default().as_micros() as u64
	);
	assert!(config.has_failover_delay);
	assert_eq!(config.failover_delay_us, connect.race.as_micros() as u64);
	assert!(config.has_resolution_delay);
	assert_eq!(config.resolution_delay_us, connect.resolution_delay.as_micros() as u64);

	assert!(config.has_backoff_initial);
	assert_eq!(
		config.backoff_initial_us,
		expected.connect.backoff.initial().as_micros() as u64
	);
	assert!(config.has_backoff_multiplier);
	assert_eq!(config.backoff_multiplier, expected.connect.backoff.multiplier);
	assert_eq!(
		config
			.has_backoff_max
			.then(|| std::time::Duration::from_micros(config.backoff_max_us)),
		expected.connect.backoff.max()
	);
	assert!(!config.backoff_max_unlimited);
	// No give-up is both the default and the absent value.
	assert!(!config.has_backoff_timeout);
	assert_eq!(expected.connect.backoff.timeout(), None);

	let websocket = expected.connect.websocket.resolve();
	assert!(config.has_websocket_enabled);
	assert_eq!(config.websocket_enabled, websocket.enabled);
	assert!(config.has_websocket_delay);
	assert_eq!(config.websocket_delay_us, websocket.delay.as_micros() as u64);

	assert!(config.has_quic_max_streams);
	assert_eq!(config.quic_max_streams, quic.max_streams);
	// Absent, so passing it back leaves each transport at its own idle timeout, which
	// `moq_idle_timeout_defaults` reports.
	assert!(!config.has_quic_idle_timeout);
	assert_eq!(config.quic_idle_timeout_us, 0);
	let idle = moq_idle_timeout_defaults();
	let back = parsed(&config).quic;
	assert_eq!(back.idle_timeout, None);
	assert_eq!(
		back.resolve().idle_timeout.map(|d| d.as_micros() as u64),
		Some(idle.quic_us)
	);
	assert_eq!(idle.qmux_us, 30_000_000);
	assert_eq!(
		config.has_quic_ping_interval.then_some(config.quic_ping_interval_us),
		quic.ping_interval.map(|d| d.as_micros() as u64)
	);

	// The backend-dependent knobs have no single value to report, so they come
	// back unset rather than guessing one.
	assert!(!config.has_quic_gso);
	assert!(!config.has_quic_mtu_discovery);
	assert!(!config.has_tls_system_roots);
	assert!(config.quic_congestion_control.is_null());

	// And what it reports must round-trip: dialing with it is dialing with the defaults.
	let expected = crate::client::Config::default();
	let reparsed = parsed(&config);
	assert_eq!(reparsed.connect.backoff.initial(), expected.connect.backoff.initial());
	assert_eq!(reparsed.connect.backoff.max(), expected.connect.backoff.max());
	assert_eq!(reparsed.connect.backoff.timeout(), expected.connect.backoff.timeout());
	assert_eq!(
		reparsed.connect.websocket.resolve().enabled,
		expected.connect.websocket.resolve().enabled
	);
}

#[test]
fn zero_with_a_flag_set_maps_onto_moq_tokio() {
	let mut config = client_config();
	config.quic_ping_interval_us = 0;
	config.has_quic_ping_interval = true;
	config.quic_idle_timeout_us = 0;
	config.has_quic_idle_timeout = true;
	config.connect_timeout_us = 0;
	config.has_connect_timeout = true;
	let out = parsed(&config);
	assert_eq!(out.connect.resolve().timeout, None);
	let quic = out.quic;
	assert!(quic.validate().is_ok());
	let quic = quic.resolve();
	assert_eq!(quic.ping_interval, None);
	assert_eq!(quic.idle_timeout, None);

	// Without the flags the idle timeout is the default.
	assert!(parsed(&client_config()).quic.resolve().idle_timeout.is_some());
}

#[test]
fn a_backoff_bound_is_unset_off_zero_or_a_value() {
	let defaults = crate::client::Config::default().connect.backoff;
	let three = std::time::Duration::from_secs(3);
	let bounds = |config: &moq_client_config| {
		let backoff = parsed(config).connect.backoff;
		(backoff.max(), backoff.timeout())
	};

	assert_eq!(bounds(&client_config()), (defaults.max(), defaults.timeout()));
	assert_eq!(defaults.timeout(), None, "absent is already off");

	let mut off = client_config();
	off.backoff_max_unlimited = true;
	assert_eq!(bounds(&off), (None, None));

	for value in [std::time::Duration::ZERO, three] {
		let mut set = client_config();
		set.backoff_max_us = value.as_micros() as u64;
		set.has_backoff_max = true;
		set.backoff_timeout_us = value.as_micros() as u64;
		set.has_backoff_timeout = true;
		assert_eq!(bounds(&set), (Some(value), Some(value)), "{value:?}");
	}

	let mut both = client_config();
	both.has_backoff_max = true;
	both.backoff_max_unlimited = true;
	assert!(unsafe { crate::parse_client(Some(&both)) }.is_err());
}

#[test]
fn config_quic_and_backoff_knobs_apply() {
	let mut config = client_config();
	config.backoff_initial_us = 500_000;
	config.has_backoff_initial = true;
	config.backoff_multiplier = 3;
	config.has_backoff_multiplier = true;
	config.backoff_max_us = 10_000_000;
	config.has_backoff_max = true;

	config.quic_max_streams = 4096;
	config.has_quic_max_streams = true;
	config.quic_idle_timeout_us = 15_000_000;
	config.has_quic_idle_timeout = true;
	config.quic_gso = false;
	config.has_quic_gso = true;
	config.quic_mtu_discovery = true;
	config.has_quic_mtu_discovery = true;
	config.quic_keylog = true;

	let dir = "/tmp/qlog";
	config.quic_qlog = dir.as_ptr() as *const c_char;
	config.quic_qlog_len = dir.len();

	let parsed = parsed(&config);
	assert_eq!(
		parsed.connect.backoff.initial,
		Some(std::time::Duration::from_micros(500_000).into())
	);
	assert_eq!(parsed.connect.backoff.multiplier, 3);
	assert_eq!(
		parsed.connect.backoff.max,
		Some(std::time::Duration::from_micros(10_000_000).into())
	);
	assert_eq!(parsed.quic.max_streams, Some(4096));
	assert_eq!(
		parsed.quic.idle_timeout,
		Some(std::time::Duration::from_millis(15_000).into())
	);
	assert_eq!(parsed.quic.gso, Some(false));
	assert_eq!(parsed.quic.mtu_discovery, Some(true));
	assert_eq!(parsed.quic.qlog.as_deref(), Some(std::path::Path::new(dir)));
	assert_eq!(
		parsed.quic.keylog,
		Some(std::env::var_os("SSLKEYLOGFILE").unwrap_or_default().into())
	);
}

#[test]
fn json_tracks_are_advertised_in_the_catalog() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"json-catalog");

	let status = b"status";
	let snapshot = id(unsafe {
		moq_publish_json_snapshot(
			broadcast,
			status.as_ptr() as *const c_char,
			status.len(),
			&moq_json_snapshot_config { deltas: true },
		)
	});
	let events = b"events";
	let stream = id(unsafe { moq_publish_json_stream(broadcast, events.as_ptr() as *const c_char, events.len()) });

	let catalog = published_catalog(broadcast);
	let entry = catalog.json.tracks.get("status").expect("snapshot track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Snapshot);
	let entry = catalog.json.tracks.get("events").expect("stream track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Stream);

	// Finishing a track retires its entry; the other stays.
	assert_eq!(moq_publish_json_snapshot_finish(snapshot), 0);
	let catalog = published_catalog(broadcast);
	assert!(
		!catalog.json.tracks.contains_key("status"),
		"finished track still advertised"
	);
	assert!(catalog.json.tracks.contains_key("events"));

	assert_eq!(moq_publish_json_stream_finish(stream), 0);
	assert!(published_catalog(broadcast).json.tracks.is_empty());

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

fn time(value: u64) -> moq_timestamp {
	moq_timestamp::unscaled(value)
}

fn consume_local(broadcast: u32) -> u32 {
	let mut state = State::lock();
	let consumer = state
		.publish
		.producer(Id::try_from(broadcast).unwrap())
		.unwrap()
		.consume();
	i32::from(state.consume.start(consumer, None).unwrap()) as u32
}

fn cancel_track(consumer: u32, cb: &Callback) {
	assert_eq!(moq_consume_track_cancel(consumer), 0);
	loop {
		let code = cb.recv();
		if code <= 0 {
			assert_eq!(code, 0);
			return;
		}
		assert_eq!(moq_consume_track_read_free(id(code)), 0);
	}
}

fn wait_video_viewer(producer: u32) {
	let cb = Callback::new();
	let watcher = id(unsafe { moq_encode_video_demand(producer, Some(channel_callback), cb.ptr) });
	let first = cb.recv();
	let wanted = if first == moq_demand::MOQ_DEMAND_UNWANTED as i32 {
		cb.recv()
	} else {
		first
	};
	assert_eq!(wanted, moq_demand::MOQ_DEMAND_WANTED as i32);
	assert_eq!(moq_publish_demand_cancel(watcher), 0);
	assert_eq!(cb.recv_terminal(), 0);
}

fn publish_gray(producer: u32, rgba: &[u8]) -> i32 {
	let frame = moq_video_encoder_frame {
		timestamp: micros(0),
		data: rgba.as_ptr(),
		data_size: rgba.len(),
	};
	unsafe { moq_encode_video_frame(producer, &frame) }
}

fn subscribe_named_track(consume: u32, name: &[u8]) -> (u32, Callback) {
	let cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_track(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			std::ptr::null(),
			Some(channel_callback),
			cb.ptr,
		)
	});
	(consumer, cb)
}

fn published_catalog(broadcast: u32) -> moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra> {
	let id = crate::Id::try_from(broadcast).expect("valid broadcast id");
	crate::State::lock()
		.publish
		.catalog_snapshot(id)
		.expect("broadcast exists")
}

#[test]
fn session_connect_and_close() {
	crate::ffi::start_host_clock();
	let cb = States::new();
	let url = b"moqt://localhost:1";
	let session = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			std::ptr::null(),
			0,
			0,
			Some(state_callback),
			cb.ptr,
		)
	});

	// close() requests shutdown; the task still delivers exactly one terminal snapshot, after
	// which user_data is safe to free and the handle is already gone.
	assert_eq!(moq_session_close(session), 0);
	let terminal = cb.recv_terminal();
	assert_eq!(terminal.failure, 0, "a requested close is clean: {terminal:?}");
	assert!(
		moq_session_close(session) < 0,
		"the terminal snapshot released the handle"
	);
}

#[test]
fn a_credential_needs_a_token_and_a_session() {
	assert_eq!(
		unsafe { moq_session_credential(1, std::ptr::null(), 0) },
		MOQ_ERROR_INVALID_CONFIG
	);
	let token = b"token";
	assert!(unsafe { moq_session_credential(u32::MAX >> 1, token.as_ptr(), token.len()) } < 0);
	assert_eq!(
		unsafe { moq_credential_answered(u32::MAX >> 1, Some(ignore_callback), std::ptr::null_mut()) },
		MOQ_ERROR_NOT_FOUND
	);
}

#[test]
fn freeing_a_pending_credential_ends_its_callback() {
	crate::ffi::start_host_clock();
	let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
	let port = listener.local_addr().expect("local addr").port();
	let (accepted_tx, accepted_rx) = mpsc::channel();
	std::thread::spawn(move || {
		let (stream, _) = listener.accept().expect("accept");
		accepted_tx.send(stream).expect("send stream");
	});
	let url = format!("ws://127.0.0.1:{port}/");
	let states = States::new();
	let session = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			std::ptr::null(),
			0,
			0,
			Some(state_callback),
			states.ptr,
		)
	});
	let _stream = accepted_rx.recv().expect("connection");
	let token = b"pending";
	let credential = id(unsafe { moq_session_credential(session, token.as_ptr(), token.len()) });
	let callback = Callback::new();
	assert_eq!(
		unsafe { moq_credential_answered(credential, Some(channel_callback), callback.ptr) },
		0
	);
	assert_eq!(moq_credential_free(credential), 0);
	assert_eq!(callback.recv(), MOQ_ERROR_MOQ);
	assert!(moq_credential_free(credential) < 0);
	assert_eq!(moq_session_close(session), 0);
	states.recv_terminal();
}

#[test]
fn a_failing_dial_reports_its_failure() {
	crate::ffi::start_host_clock();
	// Hang up on every connection, so a WebSocket dial fails fast. Holding the listener
	// keeps a parallel test from taking the port.
	let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
	let port = listener.local_addr().expect("local addr").port();
	std::thread::spawn(move || {
		for stream in listener.incoming() {
			drop(stream);
		}
	});
	let url = format!("ws://127.0.0.1:{port}/");
	let cb = States::new();
	let session = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			std::ptr::null(),
			0,
			0,
			Some(state_callback),
			cb.ptr,
		)
	});

	// The first dial never retries, so its failure is the terminal snapshot.
	let failed = cb.recv_terminal();
	assert_eq!(failed.connects, 0);
	assert!(failed.failure < 0, "the refused dial reports why: {failed:?}");
	assert!(
		failed.error.is_some_and(|error| !error.is_empty()),
		"moq_error describes the failure during the callback"
	);
	assert!(failed.version.is_empty(), "nothing is serving");
	let _ = failed.protocol;
	// The terminal snapshot already released the handle.
	assert!(moq_session_close(session) < 0);
}

#[test]
fn freeing_watched_datagrams_frees_their_name_at_once() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"datagram-reopen");
	let name = b"events";
	let track = id(unsafe { moq_publish_datagrams(broadcast, name.as_ptr().cast(), name.len(), std::ptr::null()) });
	let demand_cb = Callback::new();
	let watcher = id(unsafe { moq_publish_datagrams_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);

	// One lock hold, so the watcher's task cannot run between the free and the reopen.
	let reopened = {
		let mut state = State::lock();
		state.publish.datagrams_free(Id::try_from(track).unwrap()).unwrap();
		// The watcher still reads the priority it delivered, until its terminal callback.
		assert!(matches!(
			state.publish.datagram_demand_priority(Id::try_from(watcher).unwrap()),
			Ok(None)
		));
		state
			.publish
			.datagrams(Id::try_from(broadcast).unwrap(), "events", Default::default())
	};
	let reopened = reopened.expect("the freed track still held its name");
	assert_eq!(demand_cb.recv_terminal(), 0);

	assert_eq!(moq_publish_datagrams_free(u32::from(reopened)), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn a_demand_callback_reads_its_priority_after_the_track_is_freed() {
	use crate::ffi::OnStatus;

	/// What the callback saw: its code, then the priority query's return code and result.
	struct Query {
		// Set once the test has the ID; the runtime may run the callback before then.
		watcher: std::sync::OnceLock<u32>,
		tx: mpsc::Sender<(i32, i32, bool, i8)>,
	}

	extern "C" fn query(user_data: *mut c_void, code: i32) {
		let query = unsafe { &*(user_data as *const Query) };
		let (mut present, mut priority) = (false, 0);
		let ret = match code > 0 {
			true => unsafe { moq_datagram_demand_priority(*query.watcher.wait(), &mut present, &mut priority) },
			false => 0,
		};
		let _ = query.tx.send((code, ret, present, priority));
	}

	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"datagram-freed-demand");
	let name = b"events";
	let track = id(unsafe { moq_publish_datagrams(broadcast, name.as_ptr().cast(), name.len(), std::ptr::null()) });
	let consume = consume_local(broadcast);
	let dg_cb = Callback::new();
	let _consumer = id(unsafe {
		moq_consume_datagrams(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			5,
			Some(channel_callback),
			dg_cb.ptr,
		)
	});
	wait_datagram_reader(track);

	let (tx, rx) = mpsc::channel();
	let user_data = Box::into_raw(Box::new(Query {
		watcher: Default::default(),
		tx,
	}));
	{
		// One lock hold, so the watcher's task first runs after the track is gone. Its callback's
		// query takes the same lock, so it always reads after the free.
		let _runtime = crate::ffi::RUNTIME.enter();
		let mut state = State::lock();
		let callback = unsafe { OnStatus::new(user_data.cast(), Some(query)) }.unwrap();
		let watcher = state
			.publish
			.datagrams_demand(Id::try_from(track).unwrap(), callback)
			.unwrap();
		unsafe { &*user_data }.watcher.set(u32::from(watcher)).unwrap();
		state.publish.datagrams_free(Id::try_from(track).unwrap()).unwrap();
	}

	assert_eq!(rx.recv().unwrap(), (moq_demand::MOQ_DEMAND_WANTED as i32, 0, true, 5));
	assert_eq!(rx.recv().unwrap().0, 0, "then the terminal callback");
	drop(unsafe { Box::from_raw(user_data) });
	assert!(dg_cb.recv_terminal() < 0, "the freed track ends its reader");

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn route_broadcast_survives_id_reuse() {
	let origin = id(moq_origin_create());
	let (route, broadcast) = create_route(origin, b"stale", None);
	assert_eq!(moq_publish_close(broadcast), 0);

	// Nextest runs each test in its own process, so nothing else draws from the counter.
	crate::id::NEXT_ID.store(broadcast, std::sync::atomic::Ordering::Relaxed);
	let (fresh_route, fresh) = create_route(origin, b"fresh", None);
	assert_eq!(fresh, broadcast, "the new broadcast reuses the closed one's id");

	assert_eq!(
		moq_route_broadcast(route),
		MOQ_ERROR_NOT_FOUND,
		"the stale route must not name the new broadcast"
	);
	assert_eq!(id(moq_route_broadcast(fresh_route)), fresh);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_route_free(fresh_route), 0);
	assert_eq!(moq_publish_close(fresh), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn a_group_request_nobody_reads_is_withdrawn() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-dynamic-narrowed");
	let name = b"data";
	// No publisher age limit, so the requested groups behind the live one stay fresh.
	let info = moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: true,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
	let group_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });

	let ascending = |start, end: Option<u64>| {
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(
			start,
		))
		.with_end(end)
		.with_order(moq_net::track::Order::Ascending)])
	};
	let mut reader = {
		let mut state = State::lock();
		let writer = state.publish.writer(Id::try_from(dynamic).unwrap()).unwrap();
		let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
		let reader = producer.subscribe(ascending(7, None));
		// Created, so the handler still owes the history below it.
		let group = writer
			.create_group(Frame::new(moq_net::Timestamp::from_micros(10).unwrap(), &b"live"[..]))
			.unwrap();
		group.finish().unwrap();
		reader
	};
	let first = id(group_cb.recv_reading(&mut reader));
	let mut start = 0u64;
	assert_eq!(unsafe { moq_group_request_start(first, &mut start) }, 0);
	assert_eq!(start, 7);

	// Reading only 8, so the fill owes nothing once 8 is let go.
	reader.update(ascending(8, Some(8))).unwrap();
	let next = id(group_cb.recv_reading(&mut reader));
	assert_eq!(unsafe { moq_group_request_start(next, &mut start) }, 0);
	assert_eq!(start, 8, "group 7, which nobody reads, held the fill back");
	assert!(moq_group_request_accept(first) < 0, "the withdrawn request");

	assert_eq!(moq_group_request_free(next), 0);
	drop(reader);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn a_handler_ended_by_its_broadcast_withdraws_its_unanswered_group_request() {
	let outstanding = outstanding_group_request(b"track-dynamic-withdrawn");
	assert_eq!(moq_publish_track_free(outstanding.track), 0);
	assert_eq!(moq_publish_close(outstanding.broadcast), 0);
	assert_eq!(outstanding.group_cb.recv_terminal(), 0);
	let mut start = 0u64;
	assert!(
		unsafe { moq_group_request_start(outstanding.request, &mut start) } < 0,
		"withdrawn with its handler"
	);
	drop(outstanding.reader);
	assert_eq!(moq_origin_close(outstanding.origin), 0);
}

#[test]
fn a_cancelled_handler_keeps_its_delivered_group_request() {
	let outstanding = outstanding_group_request(b"track-dynamic-cancelled");
	assert_eq!(moq_publish_requests_cancel(outstanding.dynamic), 0);
	assert_eq!(outstanding.group_cb.recv_terminal(), 0);
	let mut start = 0u64;
	assert_eq!(unsafe { moq_group_request_start(outstanding.request, &mut start) }, 0);
	assert_eq!(start, 7);
	assert_eq!(moq_group_request_free(outstanding.request), 0);
	drop(outstanding.reader);
	assert_eq!(moq_publish_track_finish(outstanding.track), 0);
	assert_eq!(moq_publish_close(outstanding.broadcast), 0);
	assert_eq!(moq_origin_close(outstanding.origin), 0);
}

struct Outstanding {
	origin: u32,
	broadcast: u32,
	track: u32,
	dynamic: u32,
	group_cb: Callback,
	reader: moq_net::track::Subscriber,
	request: u32,
}

fn outstanding_group_request(path: &[u8]) -> Outstanding {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, path);
	let name = b"data";
	let info = moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: true,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
	let group_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });
	let mut reader = {
		let mut state = State::lock();
		let writer = state.publish.writer(Id::try_from(dynamic).unwrap()).unwrap();
		let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
		let reader =
			producer.subscribe(
				moq_net::track::Subscription::default()
					.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(7))
						.with_order(moq_net::track::Order::Ascending)]),
			);
		let group = writer
			.create_group(Frame::new(moq_net::Timestamp::from_micros(10).unwrap(), &b"live"[..]))
			.unwrap();
		group.finish().unwrap();
		reader
	};
	let request = id(group_cb.recv_reading(&mut reader));
	Outstanding {
		origin,
		broadcast,
		track,
		dynamic,
		group_cb,
		reader,
		request,
	}
}

#[test]
fn session_snapshot_error_preserves_destination() {
	let mut dst: moq_connection_snapshot = unsafe { std::mem::zeroed() };
	dst.stats.rtt_us = 123;
	dst.version.len = 456;
	assert!(unsafe { moq_session_snapshot(0, &mut dst) } < 0);
	assert_eq!(dst.stats.rtt_us, 123);
	assert_eq!(dst.version.len, 456);
}

#[test]
fn publish_track_invalid_broadcast() {
	let name = b"data";
	assert!(unsafe { moq_publish_track(0, name.as_ptr() as *const c_char, name.len(), std::ptr::null()) } < 0);
	let info = moq_track_info {
		priority: 1,
		max_age_us: 0,
		max_age_unlimited: false,
		timescale: 0,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	assert!(unsafe { moq_publish_track(0, name.as_ptr() as *const c_char, name.len(), &info) } < 0);
	assert!(track_group(9999, name, micros(0)) < 0);
	assert!(create_group(9999, 0) < 0);
	assert!(unsafe { moq_publish_track_frame(9999, name.as_ptr(), name.len(), &micros(0)) } < 0);
	assert!(unsafe { moq_publish_group_frame(9999, name.as_ptr(), name.len(), &micros(0)) } < 0);
	assert!(moq_publish_track_finish(9999) < 0);
	assert!(moq_publish_group_finish(9999) < 0);

	let subscription = moq_subscription {
		delay: moq_delay {
			max_unlimited: true,
			..moq_delay::default()
		},
		ranges: std::ptr::null(),
		ranges_len: 0,
	};
	assert!(unsafe { moq_consume_track_update(9999, &subscription) } < 0);
}

#[test]
fn raw_track_free_and_group_abort_consume_their_handles() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-track-free-and-group-abort-consume-their-handles");
	let name = b"aborted";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let group = id(track_group(track, b"", micros(0)));
	assert_eq!(moq_publish_group_abort(group), 0);
	assert!(moq_publish_group_finish(group) < 0);
	assert_eq!(moq_publish_track_free(track), 0);
	assert!(moq_publish_track_finish(track) < 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}

#[test]
fn raw_track_reads_past_an_aborted_group() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-track-reads-past-an-aborted-group");
	let name = b"cut";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let consume = consume_local(broadcast);
	let frame_cb = Callback::new();
	let _reader = consume_track(consume, name, &frame_cb);

	let group = id(track_group(track, b"cut", micros(0)));
	assert_eq!(moq_consume_track_read_free(id(frame_cb.recv())), 0);
	assert_eq!(moq_publish_group_abort(group), 0);
	// The reader is told the group was given up.
	let cancel = moq_protocol_kind::MOQ_PROTOCOL_KIND_CANCEL as u32;
	let stream = moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32;
	let (range, code, protocol) = raw_gap(id(frame_cb.recv()));
	assert_eq!((range, code), (0..1, MOQ_ERROR_MOQ));
	assert_eq!(protocol.map(|(scope, _, kind)| (scope, kind)), Some((stream, cancel)));

	assert_eq!(
		unsafe { moq_publish_track_frame(track, b"next".as_ptr(), 4, &micros(1)) },
		0
	);
	let read = id(frame_cb.recv());
	let mut frame: moq_frame = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { raw_frame(read, &mut frame) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) },
		b"next"
	);
	assert_eq!(moq_consume_track_read_free(read), 0);

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "only the track's end ends the read");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn meta_reads_dropped_groups_as_gaps() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"meta-reads-dropped-groups-as-gaps");
	let name = b"video";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let consume = consume_local(broadcast);
	// From the oldest group, so the read waits on the groups below the head.
	let ranges = [moq_range {
		start: time(0),
		start_present: true,
		..moq_range::default()
	}];
	let subscription = moq_subscription {
		delay: moq_delay {
			max_unlimited: true,
			..moq_delay::default()
		},
		ranges: ranges.as_ptr(),
		ranges_len: ranges.len(),
	};
	let (meta, rx, tx) = consume_meta_with(consume, name, &subscription);

	let requests_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), requests_cb.ptr) });
	assert_eq!(moq_publish_requests_drop(dynamic, 0, 3), 0);
	assert_eq!(moq_publish_group_finish(id(append_group(track, 3))), 0);
	assert_eq!(rx.recv().expect("gap"), MetaEvent::Gap(0..3, MOQ_ERROR_MOQ));
	assert!(matches!(rx.recv().expect("header"), MetaEvent::Header(3, 0, _, 3)));

	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(requests_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(rx.recv().expect("terminal"), MetaEvent::End(0));
	assert!(moq_consume_meta_cancel(meta) < 0, "the task already ended");
	drop(unsafe { Box::from_raw(tx) });
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn dynamic_refuses_a_missing_callback() {
	let origin = id(moq_origin_create());
	let prefix = b"live";
	let code = unsafe {
		moq_origin_claim(
			origin,
			prefix.as_ptr() as *const c_char,
			prefix.len(),
			std::ptr::null(),
			None,
			std::ptr::null_mut(),
		)
	};
	assert!(code < 0, "a missing on_request must be refused, got {code}");
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn media_demand_refuses_a_container() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"media-demand");

	let container = id(publish_container(
		broadcast,
		moq_container_format::MOQ_CONTAINER_FORMAT_FMP4,
		&[],
	));
	let media = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));

	let cb = Callback::new();
	assert!(
		unsafe { moq_publish_media_demand(container, Some(channel_callback), cb.ptr) } < 0,
		"a container has no single demand"
	);
	assert!(
		unsafe { moq_publish_media_demand(media, None, cb.ptr) } < 0,
		"a missing on_demand must be refused"
	);

	let _watcher = id(unsafe { moq_publish_media_demand(media, Some(channel_callback), cb.ptr) });
	assert_eq!(cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_container_finish(container), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(cb.recv_terminal(), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn media_free_refuses_a_container() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"media-free-container");
	let container = id(publish_container(
		broadcast,
		moq_container_format::MOQ_CONTAINER_FORMAT_FMP4,
		&[],
	));
	assert!(moq_publish_media_free(container) < 0);
	assert_eq!(moq_publish_container_finish(container), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn encode_finish_releases_a_reservation_the_caller_keeps() {
	let (bandwidth, estimate) = test_allocator();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	let origin = id(moq_origin_create());
	let path = b"finish-releases";
	let broadcast = publish_broadcast(origin, path);
	let consume = request_broadcast(origin, path);

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 4_000_000,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let video = id(unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&input,
			&output,
			&moq_video_encode_options { bandwidth, lower: 0 },
		)
	});
	let audio_input = moq_audio_encoder_input {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 48_000,
		channels: 1,
	};
	let audio_output = moq_audio_encoder_output {
		codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
		sample_rate: 0,
		channels: 0,
		bitrate: 0,
		frame_duration_us: 0,
	};
	let audio = id(unsafe {
		moq_encode_audio(
			broadcast,
			c"audio".as_ptr(),
			5,
			&audio_input,
			&audio_output,
			&moq_audio_encode_options { bandwidth },
		)
	});
	let video_claim = id(moq_encode_video_reservation(video));
	let audio_claim = id(moq_encode_audio_reservation(audio));

	let (_, video_cb) = subscribe_named_track(consume, b"0.avc3");
	let (_, audio_cb) = subscribe_named_track(consume, b"audio");
	let sibling_track = publish_named_track(broadcast, b"sibling");
	let (sibling_sub, sibling_cb) = subscribe_named_track(consume, b"sibling");
	let sibling = id(moq_allocator_reserve(bandwidth, sibling_track, 4_000_000));
	// Media outranks a default track, so its tier takes the whole estimate.

	assert_eq!(moq_encode_video_finish(video), 0);
	assert_eq!(moq_encode_audio_finish(audio), 0);
	assert_eq!(rate(sibling), Some(4_000_000));
	for claim in [video_claim, audio_claim] {
		assert_eq!(rate(claim), None);
		assert_eq!(moq_reservation_update(claim, 1_000_000), 0);
		let policy = moq_rate_policy {
			max_bps: 1_000_000,
			lower_bps: 0,
			has_lower: false,
		};
		assert!(moq_rate_control_create(claim, policy) < 0);
		assert_eq!(moq_reservation_close(claim), 0);
	}

	assert_eq!(moq_reservation_close(sibling), 0);
	// Finishing ended the media subscriptions; only the sibling's is still open.
	assert_eq!(moq_consume_track_cancel(sibling_sub), 0);
	for cb in [video_cb, audio_cb, sibling_cb] {
		let _ = cb.recv_terminal();
	}
	assert_eq!(moq_allocator_close(bandwidth), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn server_listen_refuses_bad_config() {
	assert_eq!(
		unsafe { moq_server_listen(std::ptr::null(), Some(ignore_callback), std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_POINTER
	);

	let mut config: moq_server_config = unsafe { std::mem::zeroed() };
	let bind = "not an address";
	config.bind = bind.as_ptr() as *const c_char;
	config.bind_len = bind.len();
	assert_eq!(
		unsafe { moq_server_listen(&config, Some(ignore_callback), std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_CONFIG
	);

	// No certificate at all is refused at bind, not at the first handshake.
	let bind = "127.0.0.1:0";
	config.bind = bind.as_ptr() as *const c_char;
	config.bind_len = bind.len();
	assert_eq!(
		unsafe { moq_server_listen(&config, Some(ignore_callback), std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_CONFIG
	);
}

fn append_group(track: u32, us: u64) -> i32 {
	unsafe { moq_publish_track_group(track, std::ptr::null(), 0, &micros(us)) }
}

fn create_group(dynamic: u32, us: u64) -> i32 {
	unsafe { moq_publish_requests_create_group(dynamic, std::ptr::null(), 0, &micros(us)) }
}

fn raw_gap(read: u32) -> (std::ops::Range<u64>, i32, Option<(u32, u32, u32)>) {
	let mut raw: moq_raw_read = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { moq_consume_track_read(read, &mut raw) }, 0);
	assert_eq!(
		raw.kind,
		moq_raw_read_kind::MOQ_RAW_READ_GAP,
		"a frame where a gap was due"
	);
	assert!(!raw.gap.reason.is_null() && raw.gap.reason_len > 0, "a gap says why");
	let protocol = raw.gap.protocol;
	let protocol = raw
		.gap
		.has_protocol
		.then_some((protocol.scope, protocol.code, protocol.kind));
	let gap = (raw.gap.start..raw.gap.end, raw.gap.code, protocol);
	assert_eq!(moq_consume_track_read_free(read), 0);
	gap
}

extern "C" fn meta_callback(user_data: *mut c_void, read: *const moq_meta_read, code: i32) {
	let tx = unsafe { &*(user_data as *const mpsc::Sender<MetaEvent>) }.clone();
	let event = match unsafe { read.as_ref() } {
		Some(read) => match read.kind {
			moq_raw_read_kind::MOQ_RAW_READ_FRAME => {
				let h = read.header;
				MetaEvent::Header(h.group, h.frame, h.size, h.timestamp.value)
			}
			moq_raw_read_kind::MOQ_RAW_READ_GAP => {
				assert!(!read.gap.reason.is_null() && read.gap.reason_len > 0, "a gap says why");
				MetaEvent::Gap(read.gap.start..read.gap.end, read.gap.code)
			}
		},
		None => MetaEvent::End(code),
	};
	let _ = tx.send(event);
}

fn consume_meta_with(
	consume: u32,
	name: &[u8],
	subscription: &moq_subscription,
) -> (u32, mpsc::Receiver<MetaEvent>, *mut mpsc::Sender<MetaEvent>) {
	let (tx, rx) = mpsc::channel::<MetaEvent>();
	let tx = Box::into_raw(Box::new(tx));
	let meta = id(unsafe {
		moq_consume_meta(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			subscription,
			Some(meta_callback),
			tx as *mut c_void,
		)
	});
	(meta, rx, tx)
}

fn consume_track(consume: u32, name: &[u8], cb: &Callback) -> u32 {
	id(unsafe {
		moq_consume_track(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			std::ptr::null(),
			Some(channel_callback),
			cb.ptr,
		)
	})
}

fn test_allocator() -> (u32, moq_net::bandwidth::Producer) {
	let estimate = moq_net::bandwidth::Producer::new();
	let allocator = moq_net::bandwidth::Allocator::new(estimate.consume());
	let bandwidth = {
		let mut state = State::lock();
		id(i32::from(state.bandwidth.insert(allocator).unwrap()))
	};
	(bandwidth, estimate)
}

fn rate(reservation: u32) -> Option<u64> {
	let mut bps = 0;
	let mut present = false;
	assert_eq!(unsafe { moq_reservation_rate(reservation, &mut bps, &mut present) }, 0);
	present.then_some(bps)
}

#[derive(Debug, PartialEq, Eq)]
enum MetaEvent {
	Header(u64, u64, u64, u64),
	Gap(std::ops::Range<u64>, i32),
	End(i32),
}

#[test]
fn named_consumers_cancel_while_subscribing() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"cancel-subscribing");
	// Unknown tracks become requests, which leave each subscribe pending until answered.
	let request_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });
	let datagram_cb = Callback::new();
	let datagram_dynamic =
		id(unsafe { moq_publish_datagrams_requests(broadcast, Some(channel_callback), datagram_cb.ptr) });
	let consume = consume_local(broadcast);

	for (name, consumer, cancel) in NAMED_CONSUMERS {
		let cb = Callback::new();
		let task = id(consumer(consume, name, cb.ptr));
		let datagrams = name == b"datagrams";
		let request = id(if datagrams {
			datagram_cb.recv()
		} else {
			request_cb.recv()
		});

		// SAFETY: each successful call fills the record and the request is still held.
		let actual = unsafe {
			out_param::filled(0, |dst| {
				if datagrams {
					moq_datagram_request_name(request, dst)
				} else {
					moq_track_request_name(request, dst)
				}
			})
		};
		assert_eq!(out_param::text(actual).as_bytes(), name);
		assert_eq!(cancel(task), 0);
		assert_eq!(cb.recv_terminal(), 0, "a cancelled subscribe ends cleanly");
		assert_eq!(
			if datagrams {
				moq_datagram_request_free(request)
			} else {
				moq_track_request_free(request)
			},
			0
		);
	}

	assert_eq!(moq_publish_requests_cancel(datagram_dynamic), 0);
	assert_eq!(datagram_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn catalog_cancel_while_subscribing() {
	// A bare moq-net broadcast has no catalog track, so its subscribe waits on the handler.
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut requests = broadcast.requests();
	let consume = i32::from(State::lock().consume.start(broadcast.consume(), None).unwrap()) as u32;

	let cb = Callback::new();
	let catalog = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), cb.ptr) });
	let _unanswered = crate::ffi::RUNTIME.block_on(requests.requested_track()).unwrap();

	assert_eq!(moq_consume_catalog_cancel(catalog), 0);
	assert_eq!(cb.recv_terminal(), 0, "a cancelled subscribe ends cleanly");
	assert_eq!(moq_consume_close(consume), 0);
}

type NamedConsumer = (
	&'static [u8],
	fn(u32, &[u8], *mut c_void) -> i32,
	extern "C" fn(u32) -> i32,
);

const NAMED_CONSUMERS: [NamedConsumer; 5] = [
	(
		b"datagrams",
		|consume, name, user_data| unsafe {
			moq_consume_datagrams(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				0,
				Some(channel_callback),
				user_data,
			)
		},
		moq_consume_datagrams_cancel,
	),
	(
		b"raw",
		|consume, name, user_data| unsafe {
			moq_consume_track(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				std::ptr::null(),
				Some(channel_callback),
				user_data,
			)
		},
		moq_consume_track_cancel,
	),
	(
		b"snapshot",
		|consume, name, user_data| unsafe {
			moq_consume_json_snapshot(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				Some(channel_callback),
				user_data,
			)
		},
		moq_consume_json_cancel,
	),
	(
		b"stream",
		|consume, name, user_data| unsafe {
			moq_consume_json_stream(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				Some(channel_callback),
				user_data,
			)
		},
		moq_consume_json_cancel,
	),
	(
		b"window",
		|consume, name, user_data| unsafe {
			moq_consume_json_window(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				Some(channel_callback),
				user_data,
			)
		},
		moq_consume_json_cancel,
	),
];
