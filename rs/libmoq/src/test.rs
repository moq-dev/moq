use super::*;
use moq_net::frame::Frame;

use crate::ffi::ReturnCode;
use std::ffi::{c_char, c_void};
use std::sync::mpsc;
use std::time::Duration;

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

/// Append a raw group whose first frame is empty, at `us` microseconds.
fn append_group(track: u32, us: u64) -> i32 {
	unsafe { moq_publish_track_group(track, std::ptr::null(), 0, &micros(us)) }
}

/// Create a group through track request handler `dynamic`, whose first frame is empty, at
/// `us` microseconds.
fn create_group(dynamic: u32, us: u64) -> i32 {
	unsafe { moq_publish_requests_create_group(dynamic, std::ptr::null(), 0, &micros(us)) }
}

/// A range time at the group containing `value`, unscaled in the track's timescale.
fn time(value: u64) -> moq_timestamp {
	moq_timestamp::unscaled(value)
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

/// A raw read's gap, failing the test on a frame, and the read freed: its groups, code, and
/// protocol error as `(scope, code, kind)`.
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

/// Create a visible route under a borrowed stable identity.
fn stable_route(origin: u32, path: &[u8], cost: u64, name: &str, epoch: u64) -> (u32, u32) {
	let stable = moq_stable_identity {
		id: parse_identity(name),
		epoch,
	};
	let options = moq_route_options {
		cost,
		identity: &stable,
		hidden: false,
	};
	let route = create_route(origin, path, Some(&options));
	assert_eq!(moq_identity_free(stable.id), 0);
	route
}

/// Default route options, created hidden.
fn hidden() -> moq_route_options {
	moq_route_options {
		hidden: true,
		..Default::default()
	}
}

/// A caller-owned handle naming `text`.
fn parse_identity(text: &str) -> u32 {
	id(unsafe { moq_identity_parse(text.as_ptr().cast(), text.len()) })
}

/// The text an identity handle names.
fn identity_text(identity: u32) -> String {
	let mut dst = moq_string {
		data: std::ptr::null(),
		len: 0,
	};
	assert_eq!(unsafe { moq_identity_text(identity, &mut dst) }, 0);
	unsafe { std::str::from_utf8(std::slice::from_raw_parts(dst.data.cast::<u8>(), dst.len)) }
		.unwrap()
		.to_string()
}

/// The text of a caller-owned identity handle, freeing it.
fn take_identity(identity: u32) -> String {
	let text = identity_text(identity);
	assert_eq!(moq_identity_free(identity), 0);
	text
}

/// The identity a route serves.
fn identity_of(route: u32) -> String {
	take_identity(id(moq_route_identity(route)))
}

fn claim_identity_of(claim: u32) -> String {
	take_identity(id(moq_claim_identity(claim)))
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

	/// Wait for the next request while `reader` keeps reading: a time start the cache can't
	/// place is looked up first, which the request handler drops, and the reader asks for its
	/// groups only once it reads again.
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

	/// Wait for the terminal callback (code <= 0) the task delivers after close
	/// or stream end. Must be drained before the Callback (user_data) drops,
	/// since user_data must outlive the final callback.
	fn recv_terminal(&self) -> i32 {
		let code = self.recv();
		assert!(code <= 0, "expected terminal code <= 0, got {code}");
		code
	}

	/// Like [`recv_terminal`](Self::recv_terminal), but first drains any mid-stream catalog
	/// snapshot ids, freeing each. Auto-detected metrics (jitter, bitrate) republish the catalog
	/// while frames flow, so the callback delivers extra snapshots before the terminal.
	fn recv_catalog_terminal(&self) -> i32 {
		loop {
			let code = self.recv();
			if code <= 0 {
				return code;
			}
			assert_eq!(moq_consume_catalog_free(id(code)), 0);
		}
	}
}

impl Callback {
	/// Wait for the next announce event.
	fn recv_route(&self) -> (u32, moq_announce_event) {
		let announced = id(self.recv());
		(announced, announce_info(announced))
	}

	/// Like [`recv_terminal`](Self::recv_terminal), but first frees any announce
	/// events still queued ahead of it.
	fn recv_announce_terminal(&self) -> i32 {
		loop {
			let code = self.recv();
			if code <= 0 {
				return code;
			}
			assert_eq!(moq_origin_announced_free(id(code)), 0);
		}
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

/// A fresh stable identity, as an application would name one.
fn fresh_identity() -> String {
	moq_net::Identity::random().to_string()
}

/// The identity a received route carries, owned by its announcement.
fn route_identity(route: &moq_route_info) -> Option<String> {
	(route.identity != 0).then(|| identity_text(route.identity))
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

/// What [follow_channel_callback] forwards for `MOQ_FOLLOW_EVENT_OFFLINE`, so follow tests read
/// one channel of codes: a handle, this, or a terminal code. Test-only: the ABI reports
/// offline as its own event.
const FOLLOW_OFFLINE: i32 = i32::MAX;

/// The code a follow event forwards as, checking that each event carries what it promises.
fn follow_code(event: moq_follow_event, code: i32) -> i32 {
	match event {
		moq_follow_event::MOQ_FOLLOW_EVENT_ONLINE => {
			assert!(code > 0, "online carries a handle, got {code}");
			code
		}
		moq_follow_event::MOQ_FOLLOW_EVENT_OFFLINE => {
			assert_eq!(code, 0, "offline carries no code");
			FOLLOW_OFFLINE
		}
		moq_follow_event::MOQ_FOLLOW_EVENT_END => {
			assert!(code <= 0, "end carries a terminal code, got {code}");
			code
		}
	}
}

/// [channel_callback] for [moq_origin_follow], forwarding through [follow_code].
extern "C" fn follow_channel_callback(user_data: *mut c_void, event: moq_follow_event, code: i32) {
	channel_callback(user_data, follow_code(event, code));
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

/// Read a delivered video read id, returning the call's code and what it wrote.
fn video_read(id: u32) -> (i32, moq_video_read) {
	let mut read = moq_video_read {
		kind: moq_decode_read_kind::MOQ_DECODE_READ_END,
		frame: moq_video_frame {
			timestamp: moq_timestamp::default(),
			width: 0,
			height: 0,
			data: std::ptr::null(),
			data_size: 0,
			surface: std::ptr::null(),
		},
		gap: moq_decode_gap::default(),
		end: moq_timestamp::default(),
	};
	let code = unsafe { moq_decode_video_read(id, &mut read) };
	(code, read)
}

/// Read a delivered video read id that must be a decoded frame.
fn video_frame(id: u32) -> moq_video_frame {
	let (code, read) = video_read(id);
	assert_eq!(code, 0);
	assert_eq!(read.kind, moq_decode_read_kind::MOQ_DECODE_READ_FRAME);
	read.frame
}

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

/// A status callback reads the verdict for the error it delivers.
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

/// A message quoting a NUL still replaces the last error, so its verdict is never stale.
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
		let mut out = moq_protocol_error {
			scope: 0,
			code: 0,
			kind: 0,
		};
		assert_eq!(unsafe { moq_error_protocol(&mut out) }, 0);
		*slot = Some(out);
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

/// A container gets its own handle space, so a handle from one entry point cannot be fed to the
/// other's calls. That is what stops a container from being handed a frame timestamp it would drop.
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

/// A label describes the rendition without changing its generated track name.
/// Duplicate labels remain valid because the transport identifiers stay unique.
#[test]
fn publish_media_labels_config_without_naming_track() {
	let origin = id(moq_origin_create());
	let path = b"labeled-track";
	let broadcast = publish_broadcast(origin, path);

	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let label = b"English";

	let media1 = id(publish_audio(broadcast, format, &init, Some(label)));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id1 = id(catalog_cb.recv());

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
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id1, 0, &mut audio_cfg) }, 0);
	assert_eq!(
		borrowed_string(audio_cfg.name, audio_cfg.name_len).as_deref(),
		Some("0.opus")
	);
	assert_eq!(
		borrowed_string(audio_cfg.label, audio_cfg.label_len).as_deref(),
		Some("English")
	);

	let media2 = id(publish_audio(broadcast, format, &init, Some(label)));

	let catalog_id2 = id(catalog_cb.recv());
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id2, 0, &mut audio_cfg) }, 0);
	assert_eq!(
		borrowed_string(audio_cfg.name, audio_cfg.name_len).as_deref(),
		Some("0.opus")
	);
	assert_eq!(
		borrowed_string(audio_cfg.label, audio_cfg.label_len).as_deref(),
		Some("English")
	);
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id2, 1, &mut audio_cfg) }, 0);
	assert_eq!(
		borrowed_string(audio_cfg.name, audio_cfg.name_len).as_deref(),
		Some("1.opus")
	);
	assert_eq!(
		borrowed_string(audio_cfg.label, audio_cfg.label_len).as_deref(),
		Some("English")
	);

	assert_eq!(moq_consume_catalog_free(catalog_id1), 0);
	assert_eq!(moq_consume_catalog_free(catalog_id2), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media1), 0);
	assert_eq!(moq_publish_media_finish(media2), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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

/// An avc3 track has no catalog rendition until its first SPS arrives, but it owns the name from
/// the moment it's published. Writing into that gap used to succeed, then get overwritten by the
/// importer and deleted when the media handle finished, silently taking the caller's entry with it.
#[test]
fn publish_media_owns_its_rendition_before_the_first_keyframe() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"media-owns-its-rendition");

	// Annex-B with an empty init, so the parameter sets arrive in band and the importer publishes
	// nothing until a keyframe lands.
	let media = id(publish_video(
		broadcast,
		moq_video_format::MOQ_VIDEO_FORMAT_H264,
		&[],
		None,
	));

	let name = "0.avc3";
	let codec = "avc1.42c01e";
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
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		-18,
		"the media track owns 0.avc3 even before its config resolves"
	);
	assert_eq!(
		unsafe { moq_publish_video_remove(broadcast, name.as_ptr() as *const c_char, name.len()) },
		0,
		"removing a name the caller never authored is a no-op"
	);
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		-18,
		"and the no-op left the media track's rendition alone"
	);

	// The broadcast keeps a finished media track, rendition and all, until it ends.
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		-18,
		"the finished media track keeps its rendition name"
	);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A caller owns the renditions it authored, so re-declaring one refines it in place rather than
/// failing, and removing one actually retires it.
#[test]
fn publish_video_config_replaces_its_own_rendition() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"catalog-config-replace");

	let name = "authored";
	let codec = "vp8";
	let mut video = moq_video_config {
		preference: 0,
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 640,
		coded_height: 360,
		container: moq_container::default(),
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};

	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);
	video.coded_width = 1920;
	video.coded_height = 1080;
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		0,
		"a caller can refine a rendition it owns"
	);

	assert_eq!(
		unsafe { moq_publish_video_remove(broadcast, name.as_ptr() as *const c_char, name.len()) },
		0
	);
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		0,
		"the name is free once the caller removes its rendition"
	);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Manual catalog metadata cannot redefine the decoder identity of an existing raw track.
#[test]
fn manual_video_identity_change_is_refused() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"catalog-identity-refusal");
	let name = "authored";
	let codec = "vp8";
	let mut video = moq_video_config {
		name: name.as_ptr().cast(),
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr().cast(),
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 640,
		coded_height: 360,
		container: moq_container::default(),
		preference: 0,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);
	let next = "vp09.00.10.08";
	video.codec = next.as_ptr().cast();
	video.codec_len = next.len();
	assert_eq!(
		unsafe { moq_publish_video_config(broadcast, &video) },
		crate::error::MOQ_ERROR_MUX
	);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Manual catalog metadata cannot redefine the decoder identity of an existing audio track, while
/// a live field such as the label still updates in place.
#[test]
fn manual_audio_identity_change_is_refused() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"catalog-audio-identity-refusal");
	let name = "authored";
	let codec = "opus";
	let label = "English";
	let mut audio = moq_audio_config {
		name: name.as_ptr().cast(),
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr().cast(),
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 48_000,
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
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &audio) }, 0);
	audio.label = label.as_ptr().cast();
	audio.label_len = label.len();
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &audio) }, 0);
	audio.channel_count = 1;
	assert_eq!(
		unsafe { moq_publish_audio_config(broadcast, &audio) },
		crate::error::MOQ_ERROR_MUX
	);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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

/// Enablement belongs to each catalog snapshot, and a snapshot that disables a rendition refuses to
/// consume it.
#[test]
fn audio_enabled_follows_each_snapshot() {
	let origin = id(moq_origin_create());
	let path = b"audio-enabled";
	let broadcast = publish_broadcast(origin, path);
	let media = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));
	let consume = request_broadcast(origin, path);
	let catalogs = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalogs.ptr) });
	let initial = id(catalogs.recv());
	let mut enabled = std::mem::MaybeUninit::<bool>::uninit();
	assert_eq!(
		unsafe { moq_consume_audio_enabled(initial, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(unsafe { enabled.assume_init() }, "omitted enabled defaults to true");

	let set_enabled = |enabled| {
		let mut state = State::lock();
		let catalog = state.publish.target(Id::try_from(broadcast).unwrap()).unwrap().catalog;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.values_mut()
			.next()
			.unwrap()
			.enabled = enabled;
	};
	set_enabled(false);
	let disabled = id(catalogs.recv());
	assert_eq!(
		unsafe { moq_consume_audio_enabled(disabled, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(!unsafe { enabled.assume_init() });
	assert_eq!(
		unsafe { moq_consume_audio_enabled(initial, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(unsafe { enabled.assume_init() }, "an older snapshot remains unchanged");

	let mut preserved = true;
	assert_eq!(
		unsafe { moq_consume_audio_enabled(disabled, 1, &mut preserved) },
		MOQ_ERROR_NO_INDEX
	);
	assert!(preserved);
	assert_eq!(
		unsafe { moq_consume_audio_enabled(disabled, 0, std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_POINTER
	);

	let frames = Callback::new();
	assert_eq!(
		unsafe { moq_consume_audio(disabled, 0, &TEN_SECONDS, Some(channel_callback), frames.ptr) },
		MOQ_ERROR_NOT_FOUND
	);
	set_enabled(true);
	let resumed = id(catalogs.recv());
	assert_eq!(
		unsafe { moq_consume_audio_enabled(resumed, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(unsafe { enabled.assume_init() });
	assert_eq!(
		unsafe { moq_consume_audio_enabled(disabled, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(!unsafe { enabled.assume_init() });
	let track = id(unsafe { moq_consume_audio(resumed, 0, &TEN_SECONDS, Some(channel_callback), frames.ptr) });
	let payload = b"resumed-audio";
	assert_eq!(
		unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(0)) },
		0
	);
	let read = id(frames.recv());
	let mut frame: moq_frame = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { encoded_frame(read, &mut frame) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) },
		payload
	);
	assert_eq!(moq_consume_read_free(read), 0);

	assert_eq!(moq_consume_audio_cancel(track), 0);
	assert_eq!(frames.recv_terminal(), 0);
	for catalog in [initial, disabled, resumed] {
		assert_eq!(moq_consume_catalog_free(catalog), 0);
	}
	assert_eq!(
		unsafe { moq_consume_audio_enabled(i32::MAX as u32, 0, &mut preserved) },
		MOQ_ERROR_NOT_FOUND
	);
	assert!(preserved);
	assert_eq!(
		unsafe { moq_consume_audio_enabled(0, 0, &mut preserved) },
		MOQ_ERROR_INVALID_ID
	);
	assert!(preserved);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalogs.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn publish_catalog_roundtrip() {
	let origin = id(moq_origin_create());
	let path = b"catalog-producer";
	let broadcast = publish_broadcast(origin, path);

	// Author the catalog directly instead of via moq_publish_video.
	let video_name = "video";
	let video_label = "Main camera";
	let video_codec = "vp8";
	let width: u32 = 1920;
	let height: u32 = 1080;
	let description: &[u8] = &[0x01, 0x02, 0x03];
	let reference = "./source";
	let track = "video-track";
	let video = moq_video_config {
		preference: 0,
		name: video_name.as_ptr() as *const c_char,
		name_len: video_name.len(),
		label: video_label.as_ptr() as *const c_char,
		label_len: video_label.len(),
		codec: video_codec.as_ptr() as *const c_char,
		codec_len: video_codec.len(),
		description: description.as_ptr(),
		description_len: description.len(),
		coded_width: width,
		coded_height: height,
		container: moq_container::default(),
		broadcast: reference.as_ptr().cast(),
		broadcast_len: reference.len(),
		track: track.as_ptr().cast(),
		track_len: track.len(),
	};
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);
	let disabled_video_name = "video-disabled";
	let disabled_video = moq_video_config {
		preference: 0,
		name: disabled_video_name.as_ptr() as *const c_char,
		name_len: disabled_video_name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: video_codec.as_ptr() as *const c_char,
		codec_len: video_codec.len(),
		description: description.as_ptr(),
		description_len: description.len(),
		coded_width: width,
		coded_height: height,
		container: moq_container::default(),
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &disabled_video) }, 0);
	{
		let mut state = State::lock();
		let catalog = state.publish.target(Id::try_from(broadcast).unwrap()).unwrap().catalog;
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut(disabled_video_name)
			.unwrap()
			.enabled = false;
	}
	let properties = moq_video_properties {
		display_width: 1080,
		display_height: 1920,
		has_display: true,
		rotation: 315.0,
		has_rotation: true,
		flip: true,
		has_flip: true,
	};
	assert_eq!(unsafe { moq_publish_video_properties(broadcast, &properties) }, 0);

	let audio_name = "audio";
	let audio_label = "English";
	let audio_codec = "opus";
	let audio = moq_audio_config {
		name: audio_name.as_ptr() as *const c_char,
		name_len: audio_name.len(),
		label: audio_label.as_ptr() as *const c_char,
		label_len: audio_label.len(),
		codec: audio_codec.as_ptr() as *const c_char,
		codec_len: audio_codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 48000,
		channel_count: 2,
		container: moq_container::default(),
		jitter_us: 20_000,
		has_jitter: true,
		warmup_us: 40_000,
		has_warmup: true,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &audio) }, 0);

	// Consume the broadcast to verify the catalog round-trips.
	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	// The video rendition we authored comes back through the consume API.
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
	assert_eq!(unsafe { moq_consume_video_config(catalog_id, 0, &mut video_cfg) }, 0);
	let codec = unsafe {
		std::str::from_utf8(std::slice::from_raw_parts(
			video_cfg.codec.cast::<u8>(),
			video_cfg.codec_len,
		))
	}
	.unwrap();
	assert_eq!(codec, "vp8");
	assert_eq!(
		borrowed_string(video_cfg.label, video_cfg.label_len).as_deref(),
		Some("Main camera")
	);
	assert_eq!(video_cfg.coded_width, 1920);
	assert_eq!(video_cfg.coded_height, 1080);
	// Normalized: a reader sees the plain relative path.
	assert_eq!(
		borrowed_string(video_cfg.broadcast, video_cfg.broadcast_len).as_deref(),
		Some("source")
	);
	assert_eq!(
		borrowed_string(video_cfg.track, video_cfg.track_len).as_deref(),
		Some(track)
	);
	let mut enabled = std::mem::MaybeUninit::<bool>::uninit();
	assert_eq!(
		unsafe { moq_consume_video_enabled(catalog_id, 0, enabled.as_mut_ptr()) },
		0
	);
	assert!(unsafe { enabled.assume_init() });

	let mut enabled = std::mem::MaybeUninit::<bool>::uninit();
	assert_eq!(
		unsafe { moq_consume_video_enabled(catalog_id, 1, enabled.as_mut_ptr()) },
		0
	);
	assert!(!unsafe { enabled.assume_init() });
	assert_eq!(
		unsafe { moq_consume_video_enabled(catalog_id, 0, std::ptr::null_mut()) },
		-6,
		"null enabled pointer should return InvalidPointer (-6)"
	);
	assert_eq!(
		unsafe {
			moq_publish_video_remove(
				broadcast,
				disabled_video_name.as_ptr() as *const c_char,
				disabled_video_name.len(),
			)
		},
		0
	);
	let active_catalog_id = id(catalog_cb.recv());

	let mut properties = moq_video_properties::default();
	assert_eq!(unsafe { moq_consume_video_properties(catalog_id, &mut properties) }, 0);
	assert!(properties.has_display);
	assert_eq!(properties.display_width, 1080);
	assert_eq!(properties.display_height, 1920);
	assert!(properties.has_rotation);
	assert_eq!(properties.rotation, 0.0);
	assert!(properties.has_flip);
	assert!(properties.flip);

	// And so does the audio rendition.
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
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id, 0, &mut audio_cfg) }, 0);
	assert_eq!(
		borrowed_string(audio_cfg.label, audio_cfg.label_len).as_deref(),
		Some("English")
	);
	assert_eq!(audio_cfg.sample_rate, 48000);
	assert_eq!(audio_cfg.channel_count, 2);
	assert_eq!((audio_cfg.jitter_us, audio_cfg.has_jitter), (20_000, true));
	assert_eq!((audio_cfg.warmup_us, audio_cfg.has_warmup), (40_000, true));
	assert!(audio_cfg.broadcast.is_null() && audio_cfg.track.is_null());

	// Removing the video rendition republishes a catalog without it.
	assert_eq!(
		unsafe { moq_publish_video_remove(broadcast, video_name.as_ptr() as *const c_char, video_name.len()) },
		0
	);
	let catalog_id2 = id(catalog_cb.recv());
	assert!(
		unsafe { moq_consume_video_config(catalog_id2, 0, &mut video_cfg) } < 0,
		"video rendition should be gone after remove"
	);
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id2, 0, &mut audio_cfg) }, 0);

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_free(active_catalog_id), 0);
	assert_eq!(moq_consume_catalog_free(catalog_id2), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// hang carries coded_width and coded_height as independent options, so a catalog
/// that declares only one must survive a consume/publish round trip. Collapsing
/// them behind one presence flag would invent a zero for the missing half.
#[test]
fn a_half_specified_coded_size_round_trips() {
	let origin = id(moq_origin_create());
	let path = b"half-coded-size";
	let broadcast = publish_broadcast(origin, path);

	let name = "video";
	let codec = "vp8";
	let mut video = moq_video_config {
		preference: -1,
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		coded_width: 1920,
		coded_height: 0, // absent, not "zero pixels tall"
		container: moq_container::default(),
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog = id(catalog_cb.recv());

	let mut read = moq_video_config {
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
	assert_eq!(unsafe { moq_consume_video_config(catalog, 0, &mut read) }, 0);
	assert_eq!(read.preference, -1);
	assert_eq!(read.coded_width, 1920);
	assert_eq!(read.coded_height, 0, "the absent height must not come back invented");

	// Forwarding what we read into another broadcast carries the half-specified
	// size across unchanged, which is the case a shared presence flag would break
	// by inventing a zero height.
	let forward = publish_broadcast(origin, b"half-coded-size-forwarded");
	video.preference = read.preference;
	video.coded_width = read.coded_width;
	video.coded_height = read.coded_height;
	assert_eq!(unsafe { moq_publish_video_config(forward, &video) }, 0);

	let forwarded = request_broadcast(origin, b"half-coded-size-forwarded");
	let forwarded_cb = Callback::new();
	let forwarded_task = id(unsafe { moq_consume_catalog(forwarded, 0, Some(channel_callback), forwarded_cb.ptr) });
	let forwarded_catalog = id(forwarded_cb.recv());
	assert_eq!(unsafe { moq_consume_video_config(forwarded_catalog, 0, &mut read) }, 0);
	assert_eq!(read.preference, -1);
	assert_eq!(read.coded_width, 1920);
	assert_eq!(read.coded_height, 0, "forwarding must not invent the absent height");

	assert_eq!(moq_consume_catalog_free(forwarded_catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(forwarded_task), 0);
	assert_eq!(forwarded_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(forwarded), 0);
	assert_eq!(moq_publish_close(forward), 0);

	assert_eq!(moq_consume_catalog_free(catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn raw_loc_video_uses_the_declared_catalog_container() {
	let origin = id(moq_origin_create());
	let path = b"raw-loc-video";
	let broadcast = publish_broadcast(origin, path);

	let name = b"video";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	let codec = b"vp8";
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
		container: moq_container {
			kind: moq_container_kind::MOQ_CONTAINER_KIND_LOC as u32,
			init: std::ptr::null(),
			init_len: 0,
		},
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog = id(catalog_cb.recv());

	// The declaration survives the round trip, so a consumer knows to parse LOC.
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
	assert_eq!(unsafe { moq_consume_video_config(catalog, 0, &mut video_cfg) }, 0);
	assert_eq!(
		video_cfg.container.kind,
		moq_container_kind::MOQ_CONTAINER_KIND_LOC as u32
	);
	assert!(video_cfg.container.init.is_null());

	let frame_cb = Callback::new();
	let consumer = id(unsafe { moq_consume_video(catalog, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	let timestamp_us = 42_000;
	let payload = b"codec frame";
	let loc = moq_mux::container::loc::encode(&moq_mux::container::loc::Frame::new(
		timestamp_us,
		bytes::Bytes::from_static(payload),
	))
	.unwrap();
	let group = id(track_group(track, &loc, micros(timestamp_us)));
	assert_eq!(moq_publish_group_finish(group), 0);

	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { encoded_frame(frame_id, &mut frame) }, 0);
	assert_eq!(
		read_timestamp(frame.timestamp),
		micros(timestamp_us),
		"a media frame is always timed"
	);
	assert!(frame.keyframe);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) },
		payload
	);

	assert_eq!(moq_consume_read_free(frame_id), 0);
	assert_eq!(moq_consume_video_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_catalog_free(catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn cmaf_catalog_container_carries_its_init_segment() {
	let origin = id(moq_origin_create());
	let path = b"cmaf-container";
	let broadcast = publish_broadcast(origin, path);

	let name = "audio";
	let codec = "opus";
	let init: &[u8] = &[0x00, 0x01, 0x02, 0x03];
	let audio = moq_audio_config {
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 48000,
		channel_count: 2,
		container: moq_container {
			kind: moq_container_kind::MOQ_CONTAINER_KIND_CMAF as u32,
			init: init.as_ptr(),
			init_len: init.len(),
		},
		jitter_us: 0,
		has_jitter: false,
		warmup_us: 0,
		has_warmup: false,
		broadcast: std::ptr::null(),
		broadcast_len: 0,
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &audio) }, 0);

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog = id(catalog_cb.recv());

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
	assert_eq!(unsafe { moq_consume_audio_config(catalog, 0, &mut audio_cfg) }, 0);
	assert_eq!(
		audio_cfg.container.kind,
		moq_container_kind::MOQ_CONTAINER_KIND_CMAF as u32
	);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(audio_cfg.container.init, audio_cfg.container.init_len) },
		init
	);

	assert_eq!(moq_consume_catalog_free(catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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
fn catalog_section_roundtrip() {
	let origin = id(moq_origin_create());
	let path = b"catalog-sections";
	let broadcast = publish_broadcast(origin, path);

	// Set two untyped application sections on the publish-side catalog.
	let name_a = b"viewers";
	let json_a = br#"{"count":42}"#;
	assert_eq!(
		unsafe {
			moq_publish_catalog_section(
				broadcast,
				name_a.as_ptr() as *const c_char,
				name_a.len(),
				json_a.as_ptr() as *const c_char,
				json_a.len(),
			)
		},
		0
	);

	let name_b = b"title";
	let json_b = br#""hello world""#;
	assert_eq!(
		unsafe {
			moq_publish_catalog_section(
				broadcast,
				name_b.as_ptr() as *const c_char,
				name_b.len(),
				json_b.as_ptr() as *const c_char,
				json_b.len(),
			)
		},
		0
	);

	// A reserved section name (video/audio) is rejected.
	let reserved = b"video";
	let empty = b"{}";
	assert!(
		unsafe {
			moq_publish_catalog_section(
				broadcast,
				reserved.as_ptr() as *const c_char,
				reserved.len(),
				empty.as_ptr() as *const c_char,
				empty.len(),
			)
		} < 0,
		"reserved section name should fail"
	);

	// Invalid JSON is rejected with the Json error code (-37).
	let bad = b"not json";
	assert_eq!(
		unsafe {
			moq_publish_catalog_section(
				broadcast,
				name_a.as_ptr() as *const c_char,
				name_a.len(),
				bad.as_ptr() as *const c_char,
				bad.len(),
			)
		},
		-37,
		"invalid JSON should return the Json error code"
	);

	// Consume to verify the sections survive the wire.
	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	// Both sections come back; iterate by index to find each by name.
	let count = moq_consume_catalog_section_count(catalog_id);
	assert_eq!(count, 2, "expected two sections, got {count}");

	let mut found_a = false;
	let mut found_b = false;
	for index in 0..count as u32 {
		let mut section = moq_section {
			name: std::ptr::null(),
			name_len: 0,
			json: std::ptr::null(),
			json_len: 0,
		};
		assert_eq!(
			unsafe { moq_consume_catalog_section_at(catalog_id, index, &mut section) },
			0
		);
		let name = unsafe { std::slice::from_raw_parts(section.name.cast::<u8>(), section.name_len) };
		let json = unsafe { std::slice::from_raw_parts(section.json.cast::<u8>(), section.json_len) };
		match name {
			n if n == name_a => {
				found_a = true;
				assert_eq!(json, json_a);
			}
			n if n == name_b => {
				found_b = true;
				assert_eq!(json, json_b);
			}
			other => panic!("unexpected section name: {:?}", std::str::from_utf8(other)),
		}
	}
	assert!(found_a && found_b, "both sections should be present");

	// Direct lookup by name returns the JSON value.
	let mut value = moq_string {
		data: std::ptr::null(),
		len: 0,
	};
	assert_eq!(
		unsafe { moq_consume_catalog_section(catalog_id, name_a.as_ptr() as *const c_char, name_a.len(), &mut value) },
		0
	);
	let got = unsafe { std::slice::from_raw_parts(value.data.cast::<u8>(), value.len) };
	assert_eq!(got, json_a);

	// A missing section fails.
	let missing = b"nope";
	assert!(
		unsafe {
			moq_consume_catalog_section(catalog_id, missing.as_ptr() as *const c_char, missing.len(), &mut value)
		} < 0,
		"missing section should fail"
	);

	// Removing a section republishes the catalog without it.
	assert_eq!(
		unsafe { moq_publish_catalog_section_remove(broadcast, name_a.as_ptr() as *const c_char, name_a.len()) },
		0
	);
	let catalog_id2 = id(catalog_cb.recv());
	assert_eq!(
		moq_consume_catalog_section_count(catalog_id2),
		1,
		"one section should remain after remove"
	);
	assert!(
		unsafe { moq_consume_catalog_section(catalog_id2, name_a.as_ptr() as *const c_char, name_a.len(), &mut value) }
			< 0,
		"removed section should be gone"
	);

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_free(catalog_id2), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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
fn publish_track_with_info_rejects_invalid_timescale() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"publish-track-with-info-rejects-invalid-timescale");
	let name = b"data";
	let info = moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: false,
		timescale: u64::MAX,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};

	assert_eq!(
		unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) },
		MOQ_ERROR_TIMESTAMP_OVERFLOW
	);
	assert_eq!(moq_publish_close(broadcast), 0);
}

/// NULL and a zeroed struct are scale-less, like `moq_datagram_info`; a nonzero timescale times it.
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

/// A zeroed struct serves only the live edge, and the unlimited flag wins over a stated age,
/// like `moq_delay.max_unlimited`.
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

/// Raw frames, datagrams, and JSON values read back exactly the timestamp written: a 90 kHz
/// tick that microseconds cannot express, a zero tick, and a scale-less track's unscaled
/// key. The JSON producer comes from moq-net.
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
		let mut datagram = moq_datagram {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: &tick,
		};
		assert_eq!(unsafe { moq_consume_datagram(datagram_id, &mut datagram) }, 0);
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
		let mut value = moq_json_value {
			json: std::ptr::null(),
			json_len: 0,
			timestamp: &tick,
		};
		assert_eq!(unsafe { moq_consume_json_value(value_id, &mut value) }, 0);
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

/// A write refuses a timestamp outside `moq_net::Timestamp`'s range, a NULL one, and an
/// unscaled one on a timed track.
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

/// Freeing a datagram track releases it even while a demand watcher holds a producer of its own:
/// freeing ends the watcher, which lets go of that producer, so the reader's subscription ends.
#[test]
fn freeing_datagrams_releases_them_past_their_demand_watcher() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"datagram-free");
	let name = b"events";
	let info = moq_datagram_info {
		priority: 0,
		timescale: 1_000_000,
	};
	let track = id(unsafe { moq_publish_datagrams(broadcast, name.as_ptr().cast(), name.len(), &info) });
	let consume = consume_local(broadcast);
	let dg_cb = Callback::new();
	let _consumer = id(unsafe {
		moq_consume_datagrams(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			0,
			Some(channel_callback),
			dg_cb.ptr,
		)
	});
	wait_datagram_reader(track);
	let demand_cb = Callback::new();
	let _watcher = id(unsafe { moq_publish_datagrams_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);

	assert_eq!(moq_publish_datagrams_free(track), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert!(
		dg_cb.recv_terminal() < 0,
		"a released datagram track ends its reader with a drop"
	);
	assert!(moq_publish_datagrams_free(track) < 0, "the handle is gone");

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Freeing a watched datagram track ends it at once, before its demand watcher's task runs: the
/// same name reopens without the watcher ever letting go of anything.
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

/// A demand callback reads the priority it reports, even when the track was freed before the
/// watcher's task first ran and delivered the event it captured.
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

/// A datagram-only reader reaches its own handler and aggregate priority demand.
#[test]
fn a_datagram_reader_is_demand_and_requests_its_track() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"datagram-demand");
	let request_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_datagrams_requests(broadcast, Some(channel_callback), request_cb.ptr) });
	let consume = consume_local(broadcast);

	// Nothing publishes the track yet: the reader's request reaches the handler.
	let name = b"events";
	let stream = id(unsafe { moq_publish_track(broadcast, name.as_ptr().cast(), name.len(), &MICRO_TRACK) });
	let stream_demand = Callback::new();
	let stream_watcher = id(unsafe { moq_publish_track_demand(stream, Some(channel_callback), stream_demand.ptr) });
	assert_eq!(stream_demand.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	let dg_cb = Callback::new();
	let consumer = with_frozen_datagram_clock(|| {
		id(unsafe {
			moq_consume_datagrams(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				0,
				Some(channel_callback),
				dg_cb.ptr,
			)
		})
	});
	let request = id(request_cb.recv());
	let track = id(unsafe {
		moq_datagram_request_accept(
			request,
			&moq_datagram_info {
				priority: 0,
				timescale: 1_000_000,
			},
		)
	});

	let demand_cb = Callback::new();
	let watcher = id(unsafe { moq_publish_datagrams_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);

	wait_datagram_reader(track);
	assert_eq!(moq_consume_datagrams_set_priority(consumer, 12), 0);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);
	let mut present = false;
	let mut priority = 0;
	assert_eq!(
		unsafe { moq_datagram_demand_priority(watcher, &mut present, &mut priority) },
		0
	);
	assert!(present);
	assert_eq!(priority, 12);
	let payload = b"on demand";
	assert_eq!(
		unsafe { moq_publish_datagrams_write(track, payload.as_ptr(), payload.len(), &micros(7)) },
		0
	);
	let dg_id = id(dg_cb.recv());
	let mut datagram = moq_datagram {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
	};
	assert_eq!(unsafe { moq_consume_datagram(dg_id, &mut datagram) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(datagram.payload, datagram.payload_size) },
		payload
	);
	assert_eq!(read_timestamp(datagram.timestamp), micros(7));
	assert_eq!(moq_consume_datagram_free(dg_id), 0);

	// The reader leaving is the demand leaving.
	assert_eq!(moq_consume_datagrams_cancel(consumer), 0);
	assert_eq!(dg_cb.recv_terminal(), 0);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);

	assert_eq!(moq_publish_demand_cancel(stream_watcher), 0);
	assert_eq!(stream_demand.recv_terminal(), 0);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_datagrams_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A name with only a datagram track, as a moq-net publisher makes one, is read without a
/// stream track.
#[test]
fn a_datagram_only_track_is_read() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut datagrams = with_frozen_datagram_clock(|| {
		broadcast
			.create_datagrams("events", moq_net::datagram::Info::default())
			.unwrap()
	});
	let consume = i32::from(State::lock().consume.start(broadcast.consume(), None).unwrap()) as u32;

	let name = b"events";
	let dg_cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_datagrams(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			0,
			Some(channel_callback),
			dg_cb.ptr,
		)
	});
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

	datagrams
		.write(moq_net::datagram::Datagram::new(
			moq_net::Timestamp::unscaled(0),
			&b"only"[..],
		))
		.unwrap();
	let dg_id = id(dg_cb.recv());
	let mut datagram = moq_datagram {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
	};
	assert_eq!(unsafe { moq_consume_datagram(dg_id, &mut datagram) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(datagram.payload, datagram.payload_size) },
		b"only"
	);
	assert_eq!(moq_consume_datagram_free(dg_id), 0);

	assert_eq!(moq_consume_datagrams_cancel(consumer), 0);
	assert_eq!(dg_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
}

#[test]
fn raw_track_datagram_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"raw-datagram";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"events";
	let track = with_frozen_datagram_clock(|| {
		id(unsafe {
			moq_publish_datagrams(
				broadcast,
				track_name.as_ptr() as *const c_char,
				track_name.len(),
				&moq_datagram_info {
					priority: 0,
					timescale: 1_000_000,
				},
			)
		})
	});

	let consume = request_broadcast(origin, path);

	let dg_cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_datagrams(
			consume,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			0,
			Some(channel_callback),
			dg_cb.ptr,
		)
	});

	wait_datagram_reader(track);
	let payload = b"hello datagram";
	assert_eq!(
		unsafe { moq_publish_datagrams_write(track, payload.as_ptr(), payload.len(), &micros(120_000)) },
		0
	);

	let dg_id = id(dg_cb.recv());
	let mut datagram = moq_datagram {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
	};
	assert_eq!(unsafe { moq_consume_datagram(dg_id, &mut datagram) }, 0);
	let received = unsafe { std::slice::from_raw_parts(datagram.payload, datagram.payload_size) };
	assert_eq!(received, payload);
	assert_eq!(read_timestamp(datagram.timestamp), micros(120_000));
	assert_eq!(moq_consume_datagram_free(dg_id), 0);

	assert_eq!(moq_consume_datagrams_cancel(consumer), 0);
	// The task delivers one final terminal callback after close; drain it
	// before the Callback (user_data) drops.
	assert_eq!(dg_cb.recv_terminal(), 0, "clean close delivers terminal 0");
	assert!(moq_consume_datagrams_cancel(consumer) < 0, "double-close should fail");
	assert_eq!(moq_publish_datagrams_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn raw_track_sparse_groups_and_known_end() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-track-sparse-groups-and-known-end");
	let name = b"sparse";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	let group = id(append_group(track, 2));
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(moq_publish_track_finish_at(track, 5), 0);
	let group = id(append_group(track, 4));
	assert_eq!(moq_publish_group_finish(group), 0);
	assert!(append_group(track, 5) < 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}

#[test]
fn raw_group_finish_at_sets_end_and_rejects_below_start() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-group-finish-at");
	let name = b"span";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	let group = id(append_group(track, 10));
	assert_eq!(moq_publish_group_finish_at(group, 20), 0);
	assert!(moq_publish_group_finish_at(group, 20) < 0);

	let bad = id(append_group(track, 30));
	assert!(moq_publish_group_finish_at(bad, 25) < 0);

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}

#[test]
fn a_track_finish_ends_past_its_dropped_tail() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"a-track-finish-ends-past-its-dropped-tail");
	let name = b"dropped-tail";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let group_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });
	let group = id(append_group(track, 0));
	assert_eq!(moq_publish_group_finish(group), 0);

	// The end lands past the dropped group, which a later drop can no longer reach past.
	assert_eq!(moq_publish_requests_drop(dynamic, 1, 2), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert!(moq_publish_requests_drop(dynamic, 2, 3) < 0, "past the end");
	assert_eq!(moq_publish_requests_drop(dynamic, 1, 2), 0);

	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}

#[test]
fn raw_track_skips_are_final() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-track-skips-are-final");
	let name = b"skipped";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	// A request handler may create below the newest group, but never a skipped one.
	let group_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });
	let group = id(create_group(dynamic, 5));
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(moq_publish_requests_skip(dynamic, 1, 3), 0);
	assert!(create_group(dynamic, 2) < 0);
	let group = id(create_group(dynamic, 3));
	assert_eq!(moq_publish_group_finish(group), 0);

	// A skip above the newest group covers the head too.
	assert_eq!(moq_publish_requests_skip(dynamic, 6, 8), 0);
	assert!(append_group(track, 7) < 0);
	let group = id(append_group(track, 8));
	assert_eq!(moq_publish_group_finish(group), 0);

	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert!(create_group(dynamic, 9) < 0, "a cancelled handler creates nothing");
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
}

/// A drop reaches a raw reader as a not-found gap, where skipped groups never existed and leave
/// none, and unlike a skip it is not final: a request handler may create a dropped group again.
#[test]
fn raw_track_drops_are_not_found_gaps() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"raw-track-drops-are-not-found-gaps");
	let consume = consume_local(broadcast);
	// From the oldest group, so a reader waits on the groups below the head.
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
	let publish = |name: &[u8], cb: &Callback| {
		let track =
			id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
		let reader = id(unsafe {
			moq_consume_track(
				consume,
				name.as_ptr() as *const c_char,
				name.len(),
				&subscription,
				Some(channel_callback),
				cb.ptr,
			)
		});
		(track, reader)
	};
	let group_cb = Callback::new();

	let dropped_cb = Callback::new();
	let (dropped, dropped_reader) = publish(b"dropped", &dropped_cb);
	let dynamic = id(unsafe { moq_publish_track_requests(dropped, Some(channel_callback), group_cb.ptr) });
	assert_eq!(moq_publish_requests_drop(dynamic, 0, 3), 0);
	assert_eq!(moq_publish_group_finish(id(append_group(dropped, 3))), 0);
	let not_found = moq_protocol_kind::MOQ_PROTOCOL_KIND_NOT_FOUND as u32;
	let stream = moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32;
	let (range, code, protocol) = raw_gap(id(dropped_cb.recv()));
	assert_eq!((range, code), (0..3, MOQ_ERROR_MOQ));
	assert_eq!(
		protocol.map(|(scope, _, kind)| (scope, kind)),
		Some((stream, not_found))
	);
	// The drop is not final.
	assert_eq!(moq_publish_group_finish(id(create_group(dynamic, 1))), 0);
	assert_eq!(moq_publish_requests_drop(dynamic, 4, 6), 0);
	assert_eq!(moq_publish_group_finish(id(create_group(dynamic, 5))), 0);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert!(
		moq_publish_requests_drop(dynamic, 6, 7) < 0,
		"a cancelled handler drops nothing"
	);

	let skipped_cb = Callback::new();
	let (skipped, skipped_reader) = publish(b"skipped", &skipped_cb);
	// The first append skips every group below it.
	assert_eq!(moq_publish_group_finish(id(append_group(skipped, 3))), 0);
	// The skipped groups never existed, so the reader's first read is group 3.
	let read = id(skipped_cb.recv());
	let mut frame: moq_frame = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { raw_frame(read, &mut frame) }, 0);
	assert_eq!(read_timestamp(frame.timestamp), micros(3));
	assert_eq!(moq_consume_track_read_free(read), 0);

	assert_eq!(moq_publish_track_finish(dropped), 0);
	assert_eq!(moq_publish_track_finish(skipped), 0);
	// Each reader's user data outlives its terminal callback: free the reads still queued.
	for (reader, cb) in [(dropped_reader, &dropped_cb), (skipped_reader, &skipped_cb)] {
		let _ = moq_consume_track_cancel(reader);
		loop {
			let code = cb.recv();
			if code <= 0 {
				break;
			}
			assert_eq!(moq_consume_track_read_free(id(code)), 0);
		}
	}
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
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

/// A publisher's abort of a group a raw reader is mid-way through is that group's gap: the reader
/// is told which group and why, then reads on until the track itself ends.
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

/// What [meta_callback] forwards: a header's group, frame, size, and timestamp, a gap's groups and
/// code, or the terminal code.
#[derive(Debug, PartialEq, Eq)]
enum MetaEvent {
	Header(u64, u64, u64, u64),
	Gap(std::ops::Range<u64>, i32),
	End(i32),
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

/// A metadata subscription to `name` on `consume`, its events, and the sender to free once it ends.
fn consume_meta(consume: u32, name: &[u8]) -> (u32, mpsc::Receiver<MetaEvent>, *mut mpsc::Sender<MetaEvent>) {
	let (tx, rx) = mpsc::channel::<MetaEvent>();
	let tx = Box::into_raw(Box::new(tx));
	let meta = id(unsafe {
		moq_consume_meta(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			std::ptr::null(),
			Some(meta_callback),
			tx as *mut c_void,
		)
	});
	(meta, rx, tx)
}

/// A metadata subscription delivers each frame's position, declared size, and timestamp, an
/// empty frame as size 0, then ends cleanly with the track on a NULL read.
#[test]
fn meta_reads_headers() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"meta-reads-headers");
	let name = b"video";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let consume = consume_local(broadcast);
	let (meta, rx, tx) = consume_meta(consume, name);

	let group = id(track_group(track, b"key", micros(0)));
	assert_eq!(
		unsafe { moq_publish_group_frame(group, std::ptr::null(), 0, &micros(1)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);

	let headers: Vec<_> = (0..2).map(|_| rx.recv().expect("header")).collect();
	assert_eq!(headers, [MetaEvent::Header(0, 0, 3, 0), MetaEvent::Header(0, 1, 0, 1)]);

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(rx.recv().expect("terminal"), MetaEvent::End(0), "the track finished");
	assert!(moq_consume_meta_cancel(meta) < 0, "the task already ended");
	drop(unsafe { Box::from_raw(tx) });
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A group aborted partway through a metadata read is that group's gap, and the read goes on.
#[test]
fn meta_reads_past_an_aborted_group() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"meta-reads-past-an-aborted-group");
	let name = b"video";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let consume = consume_local(broadcast);
	let (meta, rx, tx) = consume_meta(consume, name);

	let group = id(track_group(track, b"key", micros(0)));
	assert_eq!(rx.recv().expect("header"), MetaEvent::Header(0, 0, 3, 0));
	assert_eq!(moq_publish_group_abort(group), 0);
	assert_eq!(rx.recv().expect("gap"), MetaEvent::Gap(0..1, MOQ_ERROR_MOQ));

	assert_eq!(
		unsafe { moq_publish_track_frame(track, b"next".as_ptr(), 4, &micros(1)) },
		0
	);
	assert_eq!(rx.recv().expect("header"), MetaEvent::Header(1, 0, 4, 1));
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(
		rx.recv().expect("terminal"),
		MetaEvent::End(0),
		"only the track's end ends it"
	);
	assert!(moq_consume_meta_cancel(meta) < 0, "the task already ended");
	drop(unsafe { Box::from_raw(tx) });
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A metadata subscription with its own preferences, as [consume_meta] opens one with the defaults.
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

/// A group stalled mid-stream holds back no later group: once newer content is `delay.max` ahead,
/// the metadata read gives it up as a gap and delivers the newer group's headers.
#[test]
fn meta_reads_past_a_stalled_group() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"meta-reads-past-a-stalled-group");
	let name = b"video";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let consume = consume_local(broadcast);
	let subscription = moq_subscription {
		delay: moq_delay {
			max_us: 1_000,
			..moq_delay::default()
		},
		ranges: std::ptr::null(),
		ranges_len: 0,
	};
	let (meta, rx, tx) = consume_meta_with(consume, name, &subscription);

	// Group 0 sends one frame, then stalls unfinished.
	let stalled = id(track_group(track, b"key", micros(0)));
	assert_eq!(rx.recv().expect("header"), MetaEvent::Header(0, 0, 3, 0));
	assert_eq!(
		unsafe { moq_publish_track_frame(track, b"next".as_ptr(), 4, &micros(5_000)) },
		0
	);
	assert_eq!(rx.recv().expect("gap"), MetaEvent::Gap(0..1, MOQ_ERROR_MOQ));
	assert_eq!(rx.recv().expect("header"), MetaEvent::Header(5_000, 0, 4, 5_000));

	assert_eq!(moq_publish_group_finish(stalled), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(rx.recv().expect("terminal"), MetaEvent::End(0));
	assert!(moq_consume_meta_cancel(meta) < 0, "the task already ended");
	drop(unsafe { Box::from_raw(tx) });
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A metadata read runs in start order as a raw read does, so groups the publisher dropped below
/// a held one arrive as their gap before it, rather than being passed over in silence.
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

/// The subscription's ranges filter the read, and an update replaces them on the live read.
///
/// No delivery budget runs on the wall clock (the track keeps its groups and the read waits
/// on them), so a slow suite cannot age group `one` out before the read reaches it.
#[test]
fn raw_track_subscription_options_and_update() {
	let origin = id(moq_origin_create());
	let path = b"raw-track-options";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"data";
	let info = moq_track_info {
		priority: 3,
		max_age_us: 0,
		max_age_unlimited: true,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track =
		id(unsafe { moq_publish_track(broadcast, track_name.as_ptr() as *const c_char, track_name.len(), &info) });

	let publish = |payload: &[u8], at: u64| {
		assert_eq!(
			unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(at)) },
			0
		);
	};
	publish(b"zero", 0);
	publish(b"one", 20_000);
	publish(b"two", 40_000);

	let consume = request_broadcast(origin, path);

	let frame_cb = Callback::new();
	// A range time names the group containing it, in the track's microseconds, and an end
	// includes its group. The open range starts at the group containing 100 s, the newest one
	// held: `two`, and every group after it.
	let ranges = [
		moq_range {
			start: time(20_000),
			start_present: true,
			end: time(20_000),
			end_present: true,
			..Default::default()
		},
		moq_range {
			start: time(100_000_000),
			start_present: true,
			..moq_range::default()
		},
	];
	let subscription = moq_subscription {
		delay: moq_delay {
			max_unlimited: true,
			..moq_delay::default()
		},
		ranges: ranges.as_ptr(),
		ranges_len: ranges.len(),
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

	let expect = |payload: &[u8], at: u64| {
		let frame_id = id(frame_cb.recv());
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: std::ptr::null(),
			keyframe: false,
		};
		assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
		let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
		assert_eq!(received, payload);
		assert_eq!(read_timestamp(frame.timestamp), micros(at));
		assert_eq!(moq_consume_track_read_free(frame_id), 0);
	};
	expect(b"one", 20_000);
	expect(b"two", 40_000);

	// Replace both ranges with one that ends at `three`, so the read ends once it reads it
	// and never sees `four`.
	let bounded = [moq_range {
		end: time(60_000),
		..ranges[0]
	}];
	let update = moq_subscription {
		ranges: bounded.as_ptr(),
		ranges_len: bounded.len(),
		..subscription
	};
	assert_eq!(unsafe { moq_consume_track_update(consumer, &update) }, 0);

	publish(b"three", 60_000);
	publish(b"four", 80_000);
	expect(b"three", 60_000);
	assert_eq!(frame_cb.recv_terminal(), 0, "the read ends with its ranges");
	assert!(moq_consume_track_cancel(consumer) < 0, "the ended read is gone");

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A range starts at the group containing that presentation time, given unscaled in the
/// track's timescale. No budget runs on the wall clock, so a slow suite can't age `one` out.
#[test]
fn raw_track_time_start() {
	let origin = id(moq_origin_create());
	let path = b"raw-track-time";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"data";
	let info = moq_track_info {
		priority: 3,
		max_age_us: 0,
		max_age_unlimited: true,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track =
		id(unsafe { moq_publish_track(broadcast, track_name.as_ptr() as *const c_char, track_name.len(), &info) });

	let payloads: [&[u8]; 3] = [b"zero", b"one", b"two"];
	for (i, payload) in payloads.into_iter().enumerate() {
		assert_eq!(
			unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(i as u64 * 20_000)) },
			0
		);
	}

	let consume = request_broadcast(origin, path);

	let frame_cb = Callback::new();
	let ranges = [moq_range {
		start: time(30_000),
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

	for expected in [&b"one"[..], b"two"] {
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
		assert_eq!(moq_consume_track_read_free(frame_id), 0);
	}

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// With no range and no stated minimum delay, a raw reader joins at the latest group even
/// when its maximum delay reaches back to the oldest one.
#[test]
fn raw_track_joins_the_latest_group_without_a_stated_min() {
	let origin = id(moq_origin_create());
	let path = b"raw-track-latest";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"data";
	let info = moq_track_info {
		priority: 3,
		max_age_us: 0,
		max_age_unlimited: true,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: false,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track =
		id(unsafe { moq_publish_track(broadcast, track_name.as_ptr() as *const c_char, track_name.len(), &info) });

	let payloads: [&[u8]; 3] = [b"zero", b"one", b"two"];
	for (i, payload) in payloads.into_iter().enumerate() {
		assert_eq!(
			unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(i as u64 * 20_000)) },
			0
		);
	}

	let consume = request_broadcast(origin, path);

	let frame_cb = Callback::new();
	let subscription = moq_subscription {
		delay: moq_delay {
			max_unlimited: true,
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

	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, b"two", "joined at the latest group, not the oldest");
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A time end includes the group starting at it, so `t - 1` is a former exclusive end at `t`. A
/// non-NULL empty list asks for nothing, unlike NULL, and a zeroed range has no start and no end.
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

/// An update with a scaled range time is refused at the call, keeping its ranges: a time
/// is an unscaled key in the track's timescale, which the call can't check a scale
/// against.
#[test]
fn raw_track_update_refuses_a_scaled_range_time() {
	let origin = id(moq_origin_create());
	let path = b"raw-track-untimed";
	let broadcast = publish_broadcast(origin, path);

	let track_name = b"data";
	let info = moq_track_info {
		timescale: 0,
		..c_track_info(&moq_net::track::Info::default())
	};
	let track =
		id(unsafe { moq_publish_track(broadcast, track_name.as_ptr() as *const c_char, track_name.len(), &info) });
	// A scale-less track has no time: each frame opens the group its unscaled key names.
	let key = std::cell::Cell::new(0);
	let write = |payload: &'static [u8]| {
		let timestamp = moq_timestamp::unscaled(key.replace(key.get() + 1));
		assert_eq!(
			unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &timestamp) },
			0
		);
	};

	let consume = request_broadcast(origin, path);
	let frame_cb = Callback::new();
	let consumer = id(unsafe {
		moq_consume_track(
			consume,
			track_name.as_ptr() as *const c_char,
			track_name.len(),
			std::ptr::null(),
			Some(channel_callback),
			frame_cb.ptr,
		)
	});

	// The first frame proves the subscription is established.
	write(b"zero");
	let frame_id = id(frame_cb.recv());
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	let ranges = [moq_range {
		start: micros(0),
		start_present: true,
		..moq_range::default()
	}];
	let update = moq_subscription {
		delay: moq_delay {
			max_us: 1_000_000,
			..moq_delay::default()
		},
		ranges: ranges.as_ptr(),
		ranges_len: ranges.len(),
	};
	assert!(unsafe { moq_consume_track_update(consumer, &update) } < 0);

	// The consumer keeps reading under its old ranges.
	write(b"one");
	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, b"one");
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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

/// A JSON window event as Rust values: the kind, its index range, the pushed record, and the
/// frame timestamp.
type WindowEvent = (
	moq_json_window_kind,
	std::ops::Range<u64>,
	Option<serde_json::Value>,
	moq_net::Timestamp,
);

/// Read and free the next event delivered to a JSON window consumer.
fn recv_window(cb: &Callback) -> WindowEvent {
	let event_id = id(cb.recv());
	let mut event = moq_json_window_event {
		kind: moq_json_window_kind::MOQ_JSON_WINDOW_KIND_PUSH,
		start: 0,
		end: 0,
		json: std::ptr::null(),
		json_len: 0,
		timestamp: std::ptr::null(),
	};
	assert_eq!(unsafe { moq_consume_json_window_event(event_id, &mut event) }, 0);
	let json = (!event.json.is_null()).then(|| {
		let json = unsafe { std::slice::from_raw_parts(event.json.cast::<u8>(), event.json_len) };
		serde_json::from_slice(json).unwrap()
	});
	let timestamp = moq_net::Timestamp::try_from(read_timestamp(event.timestamp)).unwrap();
	assert_eq!(moq_consume_json_window_event_free(event_id), 0);
	assert!(
		moq_consume_json_window_event_free(event_id) < 0,
		"double-free should fail"
	);
	(event.kind, event.start..event.end, json, timestamp)
}

/// Push record `n` at `n` milliseconds.
fn window_push(handle: u32, n: u64) {
	let value = format!(r#"{{"n":{n}}}"#);
	let at = micros(n * 1_000);
	assert_eq!(
		unsafe { moq_publish_json_window_push(handle, value.as_ptr() as *const c_char, value.len(), &at) },
		0
	);
}

fn window_consume(consume: u32, name: &[u8], cb: &Callback) -> u32 {
	id(unsafe {
		moq_consume_json_window(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			Some(channel_callback),
			cb.ptr,
		)
	})
}

/// A live reader sees each push and pop in order at its timestamp, a NULL timestamp is refused, and
/// closing the broadcast ends a window still open.
#[test]
fn json_window_publish_consume() {
	use moq_json_window_kind::*;

	let origin = id(moq_origin_create());
	let path = b"json-window";
	let broadcast = publish_broadcast(origin, path);

	let name = b"log";
	let config = moq_json_window_config { checkpoint_records: 0 };
	let producer =
		id(unsafe { moq_publish_json_window(broadcast, name.as_ptr() as *const c_char, name.len(), &config) });
	assert!(
		!published_catalog(broadcast).json.tracks.contains_key("log"),
		"the catalog has no window mode"
	);

	let consume = request_broadcast(origin, path);
	let event_cb = Callback::new();
	let consumer = window_consume(consume, name, &event_cb);

	// Nothing stamps an edit for the caller, so a NULL timestamp publishes nothing.
	let value = br#"{"n":-1}"#;
	assert_eq!(
		unsafe { moq_publish_json_window_push(producer, value.as_ptr().cast(), value.len(), std::ptr::null()) },
		MOQ_ERROR_INVALID_POINTER
	);
	assert_eq!(
		unsafe { moq_publish_json_window_pop(producer, 1, std::ptr::null()) },
		MOQ_ERROR_INVALID_POINTER
	);
	for n in 0..3 {
		window_push(producer, n);
	}
	assert_eq!(unsafe { moq_publish_json_window_pop(producer, 2, &micros(3_000)) }, 0);

	for n in 0..3 {
		let (kind, range, json, timestamp) = recv_window(&event_cb);
		assert_eq!(
			(kind, range, json, timestamp),
			(
				MOQ_JSON_WINDOW_KIND_PUSH,
				n..n + 1,
				Some(serde_json::json!({ "n": n })),
				moq_net::Timestamp::from_millis(n).unwrap()
			)
		);
	}
	let (kind, range, json, timestamp) = recv_window(&event_cb);
	assert_eq!(
		(kind, range, json, timestamp),
		(
			MOQ_JSON_WINDOW_KIND_POP,
			0..2,
			None,
			moq_net::Timestamp::from_millis(3).unwrap()
		)
	);

	// Closing the broadcast ends the open window and releases its handle.
	assert_eq!(moq_publish_close(broadcast), 0);
	assert!(event_cb.recv_terminal() < 0, "an aborted window is not a clean end");
	assert!(moq_consume_json_cancel(consumer) < 0, "the task removed itself");
	assert!(
		unsafe { moq_publish_json_window_pop(producer, 1, &micros(4_000)) } < 0,
		"the handle was released"
	);
	assert!(moq_publish_json_window_finish(producer) < 0, "the handle was released");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Caller timestamps include zero and non-millisecond scales; refusing an invalid timestamp
/// must leave both the records and the emitted events unchanged.
#[test]
fn json_window_caller_timestamps() {
	use moq_json_window_kind::*;

	let origin = id(moq_origin_create());
	let path = b"json-window-timestamps";
	let broadcast = publish_broadcast(origin, path);
	let name = b"log";
	let config = moq_json_window_config { checkpoint_records: 0 };
	let producer = id(unsafe { moq_publish_json_window(broadcast, name.as_ptr().cast(), name.len(), &config) });
	let consume = request_broadcast(origin, path);
	let event_cb = Callback::new();
	let consumer = window_consume(consume, name, &event_cb);
	let value = br#"{"n":1}"#;
	let invalid = moq_timestamp {
		value: 1,
		scale: 0,
		has_scale: true,
	};
	// Valid, but too large once converted to the track's milliseconds.
	let unconvertible = moq_timestamp {
		value: (1 << 61) - 1,
		scale: 1,
		has_scale: true,
	};

	assert_eq!(
		unsafe { moq_publish_json_window_push(producer, value.as_ptr().cast(), value.len(), &invalid) },
		MOQ_ERROR_TIMESTAMP_OVERFLOW
	);
	assert_eq!(
		unsafe { moq_publish_json_window_push(producer, value.as_ptr().cast(), value.len(), &unconvertible) },
		MOQ_ERROR_MOQ
	);
	for timestamp in [
		micros(0),
		moq_timestamp {
			value: 111_111,
			scale: 90_000,
			has_scale: true,
		},
	] {
		assert_eq!(
			unsafe { moq_publish_json_window_push(producer, value.as_ptr().cast(), value.len(), &timestamp) },
			0
		);
	}
	assert_eq!(
		unsafe { moq_publish_json_window_pop(producer, 1, &invalid) },
		MOQ_ERROR_TIMESTAMP_OVERFLOW
	);
	assert_eq!(
		unsafe { moq_publish_json_window_pop(producer, 1, &unconvertible) },
		MOQ_ERROR_MOQ
	);
	assert_eq!(
		unsafe { moq_publish_json_window_pop(producer, 1, &micros(2_500_999)) },
		0
	);
	assert_eq!(moq_publish_json_window_finish(producer), 0);

	for (n, millis) in [0, 1234].into_iter().enumerate() {
		let (kind, range, json, timestamp) = recv_window(&event_cb);
		assert_eq!(
			(kind, range, json, timestamp),
			(
				MOQ_JSON_WINDOW_KIND_PUSH,
				n as u64..n as u64 + 1,
				Some(serde_json::json!({ "n": 1 })),
				moq_net::Timestamp::from_millis(millis).unwrap(),
			)
		);
	}
	let (kind, range, json, timestamp) = recv_window(&event_cb);
	assert_eq!(
		(kind, range, json, timestamp),
		(
			MOQ_JSON_WINDOW_KIND_POP,
			0..1,
			None,
			moq_net::Timestamp::from_millis(2500).unwrap()
		)
	);
	assert_eq!(event_cb.recv_terminal(), 0);
	assert!(moq_consume_json_cancel(consumer) < 0, "the task removed itself");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A join past the refresh ratio gets the window restated in a fresh group holding only the
/// checkpoint's records, and a finished window still serves a reader joining afterwards, which
/// learns of the older records as a skip.
#[test]
fn json_window_refreshes_a_bounded_checkpoint() {
	use moq_json_window_kind::*;

	let origin = id(moq_origin_create());
	let path = b"json-window-refresh";
	let broadcast = publish_broadcast(origin, path);

	let name = b"log";
	let config = moq_json_window_config { checkpoint_records: 2 };
	let producer =
		id(unsafe { moq_publish_json_window(broadcast, name.as_ptr() as *const c_char, name.len(), &config) });
	// Enough ops that a joiner crosses the ratio of 8 headers.
	const RECORDS: u64 = 40;
	for n in 0..RECORDS {
		window_push(producer, n);
	}

	// A raw joiner reads the cached group, then the restatement its join asked for.
	let consume = request_broadcast(origin, path);
	let frame_cb = Callback::new();
	let raw = id(unsafe {
		moq_consume_track(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			std::ptr::null(),
			Some(channel_callback),
			frame_cb.ptr,
		)
	});
	let mut payload = Vec::new();
	for _ in 0..=RECORDS {
		let frame_id = id(frame_cb.recv());
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: std::ptr::null(),
			keyframe: false,
		};
		assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
		payload = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) }.to_vec();
		assert_eq!(moq_consume_track_read_free(frame_id), 0);
	}
	let header: serde_json::Value = serde_json::from_slice(&payload).unwrap();
	assert_eq!(header["records"], serde_json::json!([{ "n": 38 }, { "n": 39 }]));
	assert_eq!(moq_consume_track_cancel(raw), 0);
	frame_cb.recv_terminal();

	assert_eq!(moq_publish_json_window_finish(producer), 0);
	assert!(
		moq_publish_json_window_finish(producer) < 0,
		"double-finish should fail"
	);

	let event_cb = Callback::new();
	window_consume(consume, name, &event_cb);
	let events: Vec<_> = (0..3)
		.map(|_| {
			let (kind, range, json, _) = recv_window(&event_cb);
			(kind, range, json)
		})
		.collect();
	assert_eq!(
		events,
		[
			(MOQ_JSON_WINDOW_KIND_SKIP, 0..38, None),
			(MOQ_JSON_WINDOW_KIND_PUSH, 38..39, Some(serde_json::json!({ "n": 38 }))),
			(MOQ_JSON_WINDOW_KIND_PUSH, 39..40, Some(serde_json::json!({ "n": 39 }))),
		]
	);
	assert_eq!(event_cb.recv_terminal(), 0, "a finished window ends cleanly");

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Every consumer that subscribes by name, with its cancel.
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

/// Cancelling a consumer whose subscription the publisher has not answered still delivers the
/// terminal callback.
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

/// A lost catalog track ends the reader with the transport code other consumers report, so a
/// player can wait for the source to return instead of treating the catalog as malformed.
#[test]
fn a_lost_catalog_track_is_a_transport_error() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			hang::catalog::Catalog::DEFAULT_NAME,
			hang::catalog::Catalog::default_track_info(),
		)
		.unwrap();
	let at = moq_net::Timestamp::from_millis(1_000).unwrap();
	track.append_group(Frame::new(at, "{}")).unwrap().finish().unwrap();
	let consume = i32::from(State::lock().consume.start(broadcast.consume(), None).unwrap()) as u32;

	let cb = Callback::new();
	id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), cb.ptr) });
	assert_eq!(moq_consume_catalog_free(id(cb.recv())), 0);
	drop(track);
	assert_eq!(cb.recv_terminal(), crate::error::MOQ_ERROR_MOQ);
	assert_eq!(moq_consume_close(consume), 0);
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

/// Updates that arrive together reach a holding reader in order while it may still play them,
/// each with its timestamp; an arrival reader takes only the newest.
#[test]
fn a_holding_reader_reads_every_update_within_its_delay() {
	// A reader `delay` behind the live edge (3s) plays from `3000 - delay`, so it needs the update
	// in effect there and every later one.
	for (delay_ms, expected) in [
		(0, vec![3_000]),
		(999, vec![2_000, 3_000]),
		(1_001, vec![1_000, 2_000, 3_000]),
	] {
		// A raw broadcast, since a libmoq one stamps its own catalog from its clock.
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(
				hang::catalog::Catalog::DEFAULT_NAME,
				hang::catalog::Catalog::default_track_info(),
			)
			.unwrap();
		for ms in [1_000, 2_000, 3_000] {
			let at = moq_net::Timestamp::from_millis(ms).unwrap();
			let group = track
				.append_group(Frame::new(at, format!(r#"{{"app":{ms}}}"#)))
				.unwrap();
			group.finish().unwrap();
		}
		// Kept alive, so the reader subscribing later still finds the finished track.
		let _finished = track.finish().unwrap();
		let consume = i32::from(State::lock().consume.start(broadcast.consume(), None).unwrap()) as u32;

		let cb = Callback::new();
		id(unsafe { moq_consume_catalog(consume, delay_ms * 1_000, Some(channel_callback), cb.ptr) });
		let mut read = Vec::new();
		loop {
			let code = cb.recv();
			if code <= 0 {
				assert_eq!(code, 0, "the finished track ends cleanly");
				break;
			}
			let snapshot = code as u32;
			let mut at = moq_timestamp::default();
			assert_eq!(unsafe { moq_consume_catalog_timestamp(snapshot, &mut at) }, 0);
			assert_eq!(at.scale, 1_000);
			assert!(at.has_scale);
			let name = "app";
			let mut section: moq_string = unsafe { std::mem::zeroed() };
			assert_eq!(
				unsafe { moq_consume_catalog_section(snapshot, name.as_ptr().cast(), name.len(), &mut section) },
				0
			);
			assert_eq!(
				borrowed_string(section.data, section.len).unwrap(),
				at.value.to_string()
			);
			assert_eq!(moq_consume_catalog_free(snapshot), 0);
			read.push(at.value);
		}
		assert_eq!(read, expected, "a {delay_ms}ms delay");
		assert_eq!(moq_consume_close(consume), 0);
	}
}

#[test]
fn media_consumers_cancel_while_subscribing() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"media-cancel-subscribing");

	// Catalog renditions with no track behind them, so each media subscribe becomes a request.
	let (video_name, video_codec) = ("video", "vp8");
	let video = moq_video_config {
		preference: 0,
		name: video_name.as_ptr() as *const c_char,
		name_len: video_name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: video_codec.as_ptr() as *const c_char,
		codec_len: video_codec.len(),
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
	assert_eq!(unsafe { moq_publish_video_config(broadcast, &video) }, 0);
	let (audio_name, audio_codec) = ("audio", "opus");
	let audio = moq_audio_config {
		name: audio_name.as_ptr() as *const c_char,
		name_len: audio_name.len(),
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
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &audio) }, 0);

	let request_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });
	let consume = consume_local(broadcast);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog = id(catalog_cb.recv());

	type Media = unsafe extern "C" fn(u32, u32, *const moq_delay, ffi::moq_status_callback, *mut c_void) -> i32;
	let consumers: [(Media, extern "C" fn(u32) -> i32); 2] = [
		(moq_consume_video, moq_consume_video_cancel),
		(moq_consume_audio, moq_consume_audio_cancel),
	];
	for (consumer, cancel) in consumers {
		let cb = Callback::new();
		let task = id(unsafe { consumer(catalog, 0, std::ptr::null(), Some(channel_callback), cb.ptr) });
		let request = id(request_cb.recv());

		assert_eq!(cancel(task), 0);
		assert_eq!(cb.recv_terminal(), 0, "a cancelled subscribe ends cleanly");
		assert_eq!(moq_track_request_free(request), 0);
	}

	assert_eq!(moq_consume_catalog_free(catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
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

/// A finished broadcast serves its finished tracks to a late subscriber, even after their
/// handles were freed, until it closes.
#[test]
fn publish_finish_serves_finished_tracks_until_closed() {
	let origin = id(moq_origin_create());
	let path = b"finish/serve";
	let broadcast = publish_broadcast(origin, path);

	let name = b"data";
	let info = moq_track_info {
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
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
	let payload = b"tail";
	assert_eq!(
		unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(1_000)) },
		0
	);
	assert_eq!(moq_publish_track_finish(track), 0);

	let media = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));
	let frame = b"opus frame";
	assert_eq!(
		unsafe { moq_publish_media_frame(media, frame.as_ptr(), frame.len(), micros(1_000)) },
		0
	);
	assert_eq!(moq_publish_media_finish(media), 0);

	assert_eq!(moq_publish_catalog_finish(broadcast), 0);

	let consume = request_broadcast(origin, path);
	let frame_cb = Callback::new();
	let subscription = moq_subscription {
		delay: moq_delay {
			max_unlimited: true,
			..moq_delay::default()
		},
		ranges: std::ptr::null(),
		ranges_len: 0,
	};
	id(unsafe {
		moq_consume_track(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			&subscription,
			Some(channel_callback),
			frame_cb.ptr,
		)
	});
	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, payload);
	assert_eq!(moq_consume_track_read_free(frame_id), 0);
	// The track finished, so the subscription ends cleanly on its own, racing any cancel.
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert!(moq_publish_close(broadcast) < 0, "a closed broadcast is released");
	assert!(request_once(origin, path) < 0, "a closed broadcast is unroutable");
	assert_eq!(moq_origin_close(origin), 0);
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

/// `moq_publish_media_cut` closes an audio group early, here one per packet.
#[test]
fn media_cut_bounds_audio_groups() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"media-cut");
	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media = id(publish_audio(broadcast, format, &init, None));

	let payload = b"test";
	for i in 0..3u64 {
		assert_eq!(
			unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(i * 20_000)) },
			0
		);
		assert_eq!(moq_publish_media_cut(media), 0);
	}
	assert_eq!(moq_publish_media_discontinuity(media), 0);

	// Both report a missing importer rather than panicking on an unknown id.
	assert!(moq_publish_media_discontinuity(9999) < 0);
	assert!(moq_publish_media_discontinuity(0) < 0);
	assert!(moq_publish_media_cut(9999) < 0);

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

#[test]
fn local_announce() {
	let origin = id(moq_origin_create());

	let cb = Callback::new();
	let announced_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), cb.ptr) });

	let path = b"test/broadcast";
	let broadcast = publish_broadcast(origin, path);

	let (announced_id, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);

	let announced_prefix =
		unsafe { std::str::from_utf8(std::slice::from_raw_parts(info.prefix.cast::<u8>(), info.prefix_len)).unwrap() };
	assert_eq!(announced_prefix, "test/broadcast");
	assert_eq!(moq_origin_announced_free(announced_id), 0);

	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv_terminal(), 0, "announced close delivers terminal 0");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A prefix lists itself and what lies beneath it, and refuses a wildcard.
#[test]
fn announced_lists_a_prefix_and_refuses_a_wildcard() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let prefix = b"room/alice";
	let config = moq_announce_config {
		prefix: prefix.as_ptr().cast(),
		prefix_len: prefix.len(),
		hidden: false,
	};
	let announced_task = id(unsafe { moq_origin_announced(origin, &config, Some(channel_callback), cb.ptr) });

	let other = publish_broadcast(origin, b"room/bob/chat");
	let chat = publish_broadcast(origin, b"room/alice/chat");
	let (announced_id, info) = cb.recv_route();
	let announced_prefix =
		unsafe { std::str::from_utf8(std::slice::from_raw_parts(info.prefix.cast::<u8>(), info.prefix_len)).unwrap() };
	assert_eq!(announced_prefix, "room/alice/chat");

	assert_eq!(moq_origin_announced_free(announced_id), 0);
	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv_terminal(), 0);

	let wildcard = b"room/*";
	let config = moq_announce_config {
		prefix: wildcard.as_ptr().cast(),
		prefix_len: wildcard.len(),
		hidden: false,
	};
	let refused = Callback::new();
	assert!(unsafe { moq_origin_announced(origin, &config, Some(channel_callback), refused.ptr) } < 0);

	assert_eq!(moq_publish_close(other), 0);
	assert_eq!(moq_publish_close(chat), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A `.`-named broadcast is listed only when `hidden` opts in or the prefix names it.
#[test]
fn announced_hides_dot_paths_unless_asked() {
	let origin = id(moq_origin_create());
	let stats = publish_broadcast(origin, b".stats/node");
	let cam = publish_broadcast(origin, b"cam");

	for (prefix, hidden, expected) in [
		("", false, "cam"),
		("", true, ".stats/node"),
		(".stats", false, ".stats/node"),
	] {
		let cb = Callback::new();
		let config = moq_announce_config {
			prefix: prefix.as_ptr().cast(),
			prefix_len: prefix.len(),
			hidden,
		};
		let task = id(unsafe { moq_origin_announced(origin, &config, Some(channel_callback), cb.ptr) });

		// Updates arrive in path order, and `.` sorts before letters.
		let (announced, info) = cb.recv_route();
		let got = unsafe { std::slice::from_raw_parts(info.prefix.cast::<u8>(), info.prefix_len) };
		assert_eq!(got, expected.as_bytes(), "prefix {prefix:?}, hidden {hidden}");

		assert_eq!(moq_origin_announced_free(announced), 0);
		assert_eq!(moq_origin_announced_cancel(task), 0);
		// Later events may be queued ahead of the terminal; free them.
		assert_eq!(cb.recv_announce_terminal(), 0);
	}

	assert_eq!(moq_publish_close(stats), 0);
	assert_eq!(moq_publish_close(cam), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn announced_deactivation() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let announced_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), cb.ptr) });

	let path = b"deactivate/test";
	let (route, broadcast) = create_route(origin, path, None);
	let identity = identity_of(route);

	let (announced_id, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(route_identity(&info.route).as_ref(), Some(&identity));
	assert_eq!(moq_origin_announced_free(announced_id), 0);

	// Withdrawing hides the route without tearing down its broadcast: local consumers stop
	// reaching it, exactly as peers do, until it announces again.
	assert_eq!(moq_route_withdraw(route), 0);

	let (deactivated_id, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_ABSENT);
	assert_eq!(moq_origin_announced_free(deactivated_id), 0);
	assert!(request_once(origin, path) < 0, "a withdrawn broadcast is unroutable");

	// Announcing again continues the same stream.
	assert_eq!(moq_route_announce(route), 0);
	let (reannounced_id, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(route_identity(&info.route), Some(identity));
	assert_eq!(moq_origin_announced_free(reannounced_id), 0);
	let _ = request_broadcast(origin, path);

	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv_terminal(), 0, "announced close delivers terminal 0");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert!(moq_route_announce(route) < 0, "a closed broadcast cannot announce");
	assert!(moq_route_broadcast(route) < 0, "a closed broadcast leaves the route");
	assert_eq!(moq_route_free(route), 0);
	assert!(moq_route_free(route) < 0, "a freed route is released");
	assert_eq!(moq_origin_close(origin), 0);
}

/// A route whose broadcast closed never names the broadcast that takes over its id once the
/// counter wraps.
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

/// Freeing the route retracts it, though its broadcast handle stays the caller's to close.
#[test]
fn freeing_a_route_retracts_it() {
	let origin = id(moq_origin_create());
	let path = b"freed";
	let (route, broadcast) = create_route(origin, path, None);
	let _ = request_broadcast(origin, path);

	assert_eq!(moq_route_free(route), 0);
	assert!(request_once(origin, path) < 0, "a freed route is unroutable");
	assert!(moq_route_announce(route) < 0, "a freed route is released");
	let track = b"data";
	assert!(unsafe { moq_publish_track(broadcast, track.as_ptr().cast(), track.len(), &MICRO_TRACK) } > 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A route outliving its closed broadcast cannot announce, re-price, or withdraw the route that
/// replaced it at the same path.
#[test]
fn a_closed_route_leaves_its_replacement_alone() {
	let origin = id(moq_origin_create());
	let path = b"replaced";
	let (stale, broadcast) = create_route(origin, path, None);
	assert_eq!(moq_publish_close(broadcast), 0);

	let (route, replacement) = create_route(origin, path, None);
	assert!(moq_route_announce(stale) < 0);
	assert!(moq_route_set_cost(stale, 1) < 0);
	assert_eq!(moq_route_withdraw(stale), 0);
	let _ = request_broadcast(origin, path);

	assert_eq!(moq_route_free(stale), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_publish_close(replacement), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn a_hidden_route_is_unroutable_until_announced() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let announced_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), cb.ptr) });

	let path = b"quiet";
	let (route, broadcast) = create_route(origin, path, Some(&hidden()));
	// Nobody reaches it, locally included, until it announces.
	assert!(request_once(origin, path) < 0, "a hidden route is unroutable");

	assert_eq!(moq_route_announce(route), 0);
	let _ = request_broadcast(origin, path);
	let (announced_id, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(moq_origin_announced_free(announced_id), 0);

	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv_terminal(), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A locally announced route carries its cost and identity.
#[test]
fn route_options_carry_cost_and_identity() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let announced_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), cb.ptr) });

	let identity = fresh_identity();
	let (route, broadcast) = stable_route(origin, b"routed", 7, &identity, 3);
	assert_eq!(identity_of(route), identity);

	let (announced, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(info.route.cost, 7);
	assert_eq!(route_identity(&info.route).as_ref(), Some(&identity));
	assert_eq!(moq_origin_announced_free(announced), 0);

	// A cheaper publisher from an older epoch cannot displace the current run.
	let (older, older_broadcast) = stable_route(origin, b"routed", 0, &identity, 2);

	// Re-pricing changes the route in place: the listing never reports it, but a fresh
	// listing reads the new price under the same identity.
	assert_eq!(moq_route_set_cost(route, 3), 0);
	let repriced_cb = Callback::new();
	let repriced_task =
		id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), repriced_cb.ptr) });
	let (announced, info) = repriced_cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(info.route.cost, 3);
	assert_eq!(route_identity(&info.route).as_ref(), Some(&identity));
	assert_eq!(moq_origin_announced_free(announced), 0);
	assert_eq!(moq_origin_announced_cancel(repriced_task), 0);
	assert_eq!(repriced_cb.recv_announce_terminal(), 0);

	// Zeroed options are the default: visible at once, cost 0, under a freshly minted identity.
	let zeroed = moq_route_options::default();
	let (plain, broadcast2) = create_route(origin, b"plain", Some(&zeroed));
	let (announced, info) = cb.recv_route();
	assert_eq!(info.route.cost, 0);
	let minted = route_identity(&info.route).unwrap();
	assert_ne!(minted, identity);
	assert_eq!(minted, identity_of(plain));
	assert_eq!(moq_origin_announced_free(announced), 0);

	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv_announce_terminal(), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_route_free(plain), 0);
	assert_eq!(moq_route_free(older), 0);
	assert_eq!(moq_publish_close(older_broadcast), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_publish_close(broadcast2), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Another route at a path is another stream: the path stays listed, and a follower is
/// handed the new route's broadcast.
#[test]
fn a_new_route_at_a_path_restarts() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let announced_task = id(unsafe { moq_origin_announced(origin, std::ptr::null(), Some(channel_callback), cb.ptr) });
	let follow_cb = Callback::new();
	let path = b"restarted";
	let follow = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			follow_cb.ptr,
		)
	});

	let first = fresh_identity();
	let (first_route, first_broadcast) = stable_route(origin, b"restarted", 0, &first, 0);
	let (announced, info) = cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(route_identity(&info.route), Some(first));
	assert_eq!(moq_origin_announced_free(announced), 0);
	let old = id(follow_cb.recv());

	let second = fresh_identity();
	let (second_route, second_broadcast) = stable_route(origin, b"restarted", 0, &second, 0);
	let new = id(follow_cb.recv());
	assert_ne!(old, new);

	assert_eq!(moq_origin_follow_cancel(follow), 0);
	assert_eq!(follow_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(old), 0);
	assert_eq!(moq_consume_close(new), 0);
	// The path stayed present throughout: the cancel's terminal is the next callback.
	assert_eq!(moq_origin_announced_cancel(announced_task), 0);
	assert_eq!(cb.recv(), 0, "a restart is not listed");
	assert_eq!(moq_route_free(first_route), 0);
	assert_eq!(moq_route_free(second_route), 0);
	assert_eq!(moq_publish_close(first_broadcast), 0);
	assert_eq!(moq_publish_close(second_broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Claim `prefix`, delivering its requests through `cb`.
fn claim(origin: u32, prefix: &[u8], cb: &Callback) -> u32 {
	id(unsafe {
		moq_origin_claim(
			origin,
			prefix.as_ptr() as *const c_char,
			prefix.len(),
			std::ptr::null(),
			Some(channel_callback),
			cb.ptr,
		)
	})
}

#[test]
fn dynamic_serves_a_request_under_a_prefix() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let dynamic = claim(origin, b"live", &cb);

	let path = b"live/cam";
	let req_cb = Callback::new();
	let _task = id(unsafe {
		moq_origin_request(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(channel_callback),
			req_cb.ptr,
		)
	});

	let request = id(cb.recv());
	let mut info = moq_string {
		data: std::ptr::null(),
		len: 0,
	};
	assert_eq!(unsafe { moq_broadcast_request_path(request, &mut info) }, 0);
	let got = unsafe { std::str::from_utf8(std::slice::from_raw_parts(info.data.cast::<u8>(), info.len)).unwrap() };
	assert_eq!(got, "live/cam");

	// Options naming a freed identity leave the request to answer.
	let freed = parse_identity("freed");
	assert_eq!(moq_identity_free(freed), 0);
	let stale = moq_stable_identity { id: freed, epoch: 0 };
	let unreadable = moq_route_options {
		identity: &stale,
		..hidden()
	};
	assert_eq!(
		unsafe { moq_broadcast_request_route(request, &unreadable) },
		crate::error::MOQ_ERROR_NOT_FOUND
	);

	// A hidden job route answers nobody until it announces, under its own identity.
	let job = id(unsafe { moq_broadcast_request_route(request, &hidden()) });
	assert!(
		unsafe { moq_broadcast_request_route(request, std::ptr::null()) } < 0,
		"request is consumed"
	);
	let routing = claim_identity_of(dynamic);
	assert_ne!(identity_of(job), routing);
	let served = id(moq_route_broadcast(job));
	assert_eq!(moq_route_announce(job), 0);
	assert!(req_cb.recv() > 0);
	req_cb.recv_terminal();
	// The answer's route is the job's to withdraw, which leaves the claim as it is.
	assert_eq!(moq_route_withdraw(job), 0);
	assert_eq!(claim_identity_of(dynamic), routing);
	assert_eq!(moq_route_free(job), 0);

	assert_eq!(moq_claim_free(dynamic), 0);
	assert!(moq_claim_free(dynamic) < 0, "double-free should fail");
	assert_eq!(cb.recv_terminal(), 0);
	assert_eq!(moq_publish_close(served), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn dynamic_serves_a_held_consumer_without_taking_its_handle() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"source");
	let held = consume_local(broadcast);
	let cb = Callback::new();
	let dynamic = claim(origin, b"live", &cb);
	let result = Callback::new();
	let _task = id(unsafe {
		moq_origin_request(
			origin,
			b"live/cam".as_ptr().cast(),
			8,
			0,
			Some(channel_callback),
			result.ptr,
		)
	});
	let request = id(cb.recv());
	assert_eq!(moq_broadcast_request_serve(request, held), 0);
	let served = id(result.recv());
	assert!(moq_broadcast_request_serve(request, held) < 0, "request is consumed");
	assert_eq!(moq_consume_close(held), 0, "source handle remains caller-owned");
	result.recv_terminal();
	assert_eq!(moq_consume_close(served), 0);
	assert_eq!(moq_claim_free(dynamic), 0);
	cb.recv_terminal();
	assert_eq!(moq_publish_close(broadcast), 0);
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

/// A callback that also captures `moq_error_protocol` on a negative code, which is only
/// readable on the thread that delivered it.
struct ProtocolCallback {
	rx: mpsc::Receiver<(i32, Option<moq_protocol_error>)>,
	ptr: *mut c_void,
}

impl ProtocolCallback {
	fn new() -> Self {
		let (tx, rx) = mpsc::channel();
		let ptr = Box::into_raw(Box::new(tx)) as *mut c_void;
		Self { rx, ptr }
	}

	fn recv(&self) -> (i32, Option<moq_protocol_error>) {
		self.rx.recv_timeout(TIMEOUT).expect("callback timed out")
	}
}

impl Drop for ProtocolCallback {
	fn drop(&mut self) {
		unsafe {
			drop(Box::from_raw(
				self.ptr as *mut mpsc::Sender<(i32, Option<moq_protocol_error>)>,
			))
		};
	}
}

extern "C" fn protocol_callback(user_data: *mut c_void, code: i32) {
	let tx = unsafe { &*(user_data as *const mpsc::Sender<(i32, Option<moq_protocol_error>)>) }.clone();
	let mut out = moq_protocol_error {
		scope: 0,
		code: 0,
		kind: 0,
	};
	let protocol = (code < 0 && unsafe { moq_error_protocol(&mut out) } == 0).then_some(out);
	let _ = tx.send((code, protocol));
}

/// Consume a published broadcast directly, bypassing the origin.
///
/// An origin front keeps a warm copy of a source track for a linger after its last reader
/// leaves, which the producer sees as demand. The demand tests want the producer's own edge,
/// so they read the broadcast the way a local consumer does.
fn consume_local(broadcast: u32) -> u32 {
	let mut state = State::lock();
	let consumer = state
		.publish
		.producer(Id::try_from(broadcast).unwrap())
		.unwrap()
		.consume();
	i32::from(state.consume.start(consumer, None).unwrap()) as u32
}

/// Subscribe to a raw track by name with default delivery preferences.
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

#[test]
fn track_demand_follows_subscribers() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-demand");
	let name = b"data";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	// Nobody is subscribed yet; the watcher seeds with the current state.
	let demand_cb = Callback::new();
	let watcher = id(unsafe { moq_publish_track_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);

	let consume = consume_local(broadcast);
	let frame_cb = Callback::new();
	let consumer = consume_track(consume, name, &frame_cb);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);

	// A watcher registered after the last subscriber left is told so first, not left waiting.
	let late_cb = Callback::new();
	let late = id(unsafe { moq_publish_track_demand(track, Some(channel_callback), late_cb.ptr) });
	assert_eq!(late_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert_eq!(moq_publish_demand_cancel(late), 0);
	assert_eq!(late_cb.recv_terminal(), 0);
	assert!(moq_publish_demand_cancel(late) < 0, "double-close should fail");

	// The broadcast keeps a finished track until it ends, which ends the remaining watcher cleanly.
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert!(
		moq_publish_demand_cancel(watcher) < 0,
		"the watcher is gone after its terminal"
	);

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Read whether anyone consumes a demand watcher's track.
fn demand_wanted(watcher: u32) -> bool {
	let mut wanted = false;
	assert_eq!(unsafe { moq_publish_demand_wanted(watcher, &mut wanted) }, 0);
	wanted
}

/// Start waiting for a demand watcher's track to be asked for a new group.
fn demand_refresh(watcher: u32, cb: &Callback) {
	assert_eq!(
		unsafe { moq_publish_demand_refresh(watcher, Some(channel_callback), cb.ptr) },
		0
	);
}

/// Cancel a raw track subscription, freeing the frames delivered before its terminal.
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

#[test]
fn track_demand_reports_wanted_and_refresh() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-demand-wanted");
	let name = b"data";
	let info = moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: false,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: true,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });

	let demand_cb = Callback::new();
	let watcher = id(unsafe { moq_publish_track_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert!(!demand_wanted(watcher));

	// Nobody asks for a group until the first subscriber of a track with none does.
	let refresh_cb = Callback::new();
	demand_refresh(watcher, &refresh_cb);
	let consume = consume_local(broadcast);
	let first_cb = Callback::new();
	let first = consume_track(consume, name, &first_cb);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);
	assert!(demand_wanted(watcher));
	assert_eq!(refresh_cb.recv(), moq_demand::MOQ_DEMAND_REFRESH as i32);

	// A delta after the first frame puts the group past a `refresh` of 0.
	let group = id(track_group(track, name, micros(0)));
	assert_eq!(
		unsafe { moq_publish_group_frame(group, name.as_ptr(), name.len(), &micros(1_000)) },
		0
	);

	// The group answered the first request, so the next wait lasts until a joiner asks.
	demand_refresh(watcher, &refresh_cb);
	let second_cb = Callback::new();
	let second = consume_track(consume, name, &second_cb);
	assert_eq!(refresh_cb.recv(), moq_demand::MOQ_DEMAND_REFRESH as i32);

	// The joiner left the track wanted, so the watcher's next report is the last one leaving.
	cancel_track(first, &first_cb);
	cancel_track(second, &second_cb);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert!(!demand_wanted(watcher));

	// A wait still pending when the track ends reports the watcher's end.
	demand_refresh(watcher, &refresh_cb);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert_eq!(refresh_cb.recv_terminal(), 0);
	let mut wanted = false;
	assert!(
		unsafe { moq_publish_demand_wanted(watcher, &mut wanted) } < 0,
		"the watcher is gone after its terminal"
	);
	assert!(
		unsafe { moq_publish_demand_refresh(watcher, Some(channel_callback), refresh_cb.ptr) } < 0,
		"no wait starts on a finished watcher"
	);

	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A raw track's refresh fires once the publisher reads the request, and a cancelled one fires
/// `0` instead.
#[test]
fn track_refresh_fires_once_sent() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-refresh");
	let name = b"data";
	let info = moq_track_info {
		priority: 0,
		max_age_us: 0,
		max_age_unlimited: false,
		timescale: 1_000_000,
		refresh: 0,
		refresh_present: true,
		refresh_interval_us: 0,
		refresh_interval_present: false,
		compression: 0,
	};
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
	let demand_cb = Callback::new();
	let watcher = id(unsafe { moq_publish_track_demand(track, Some(channel_callback), demand_cb.ptr) });

	// A delta after the first frame puts the group past a `refresh` of 0. Reading both frames
	// shows the subscription is live.
	let consume = consume_local(broadcast);
	let track_cb = Callback::new();
	let consumer = consume_track(consume, name, &track_cb);
	let group = id(track_group(track, name, micros(0)));
	assert_eq!(moq_consume_track_read_free(id(track_cb.recv())), 0);
	assert_eq!(
		unsafe { moq_publish_group_frame(group, name.as_ptr(), name.len(), &micros(1_000)) },
		0
	);
	assert_eq!(moq_consume_track_read_free(id(track_cb.recv())), 0);

	// Nothing reads the demand yet, so a cancelled request is never sent.
	let refresh_cb = Callback::new();
	let refresh = id(unsafe { moq_consume_track_refresh(consumer, Some(channel_callback), refresh_cb.ptr) });
	assert_eq!(moq_consume_track_refresh_cancel(refresh), 0);
	assert_eq!(refresh_cb.recv(), 0);
	assert!(moq_consume_track_refresh_cancel(refresh) < 0, "the wait is gone");

	// The publisher reading the request sends it.
	id(unsafe { moq_consume_track_refresh(consumer, Some(channel_callback), refresh_cb.ptr) });
	let asked_cb = Callback::new();
	demand_refresh(watcher, &asked_cb);
	assert_eq!(asked_cb.recv(), moq_demand::MOQ_DEMAND_REFRESH as i32);
	assert_eq!(refresh_cb.recv(), moq_refresh::MOQ_REFRESH_SENT as i32);

	cancel_track(consumer, &track_cb);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	while demand_cb.recv() > 0 {}
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A watcher closed before its task is first polled still reports the current state before
/// its terminal. The C surface cannot order the close against the runtime thread, so this
/// drives the watcher's loop directly with the close already pending.
#[test]
fn track_demand_reports_current_state_before_close() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-demand-close");
	let name = b"data";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });
	let demand = State::lock()
		.publish
		.track_demand(Id::try_from(track).unwrap())
		.unwrap();

	let cb = Callback::new();
	let on_demand = unsafe { crate::ffi::OnStatus::new(cb.ptr, Some(channel_callback)) }.unwrap();
	let (close, closed) = tokio::sync::oneshot::channel();
	drop(close);
	crate::ffi::RUNTIME
		.block_on(crate::publish::Publish::run_demand(on_demand, demand, closed))
		.unwrap();
	assert_eq!(cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	// The loop has returned, so everything it delivered is already queued.
	assert!(cb.rx.try_recv().is_err(), "the terminal is the spawner's to deliver");

	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Freeing a track nobody wants releases its last producer, so the track closes and its demand
/// watcher ends with zero rather than a failure.
#[test]
fn track_demand_ends_cleanly_on_free() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-demand-free");
	let name = b"data";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	let demand_cb = ProtocolCallback::new();
	let _watcher = id(unsafe { moq_publish_track_demand(track, Some(protocol_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv().0, moq_demand::MOQ_DEMAND_UNWANTED as i32);

	assert_eq!(moq_publish_track_free(track), 0);
	let (code, protocol) = demand_cb.recv();
	assert_eq!(code, 0, "a released track nobody wants ends cleanly");
	assert!(protocol.is_none());

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Closing the broadcast ends its tracks' fill handlers too, and the track closes with it.
#[test]
fn closing_a_broadcast_ends_its_fill_handlers() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"fill-handler-close");
	let name = b"data";
	let track =
		id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), std::ptr::null()) });
	let demand_cb = ProtocolCallback::new();
	let _watcher = id(unsafe { moq_publish_track_demand(track, Some(protocol_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv().0, moq_demand::MOQ_DEMAND_UNWANTED as i32);
	let fill_cb = Callback::new();
	let _requests = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), fill_cb.ptr) });

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(fill_cb.recv_terminal(), 0, "the handler ends with its broadcast");
	let (code, protocol) = demand_cb.recv();
	assert_eq!(code, 0, "the released track nobody wants ends cleanly");
	assert!(protocol.is_none());
	assert_eq!(moq_origin_close(origin), 0);
}

/// A fill handler live when its track is freed unfinished goes on serving the track's history, the
/// groups below where it dropped, until its broadcast closes, which ends the handler with `0`.
#[test]
fn a_freed_track_s_fill_handler_serves_until_its_broadcast_closes() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"fill-handler-free");
	let name = b"data";
	// Kept past newer groups, so the history below the newest stays readable.
	let info = moq_track_info {
		max_age_unlimited: true,
		..MICRO_TRACK
	};
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
	let demand_cb = ProtocolCallback::new();
	let _watcher = id(unsafe { moq_publish_track_demand(track, Some(protocol_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv().0, moq_demand::MOQ_DEMAND_UNWANTED as i32);
	let fill_cb = Callback::new();
	let requests = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), fill_cb.ptr) });
	// Created through the handler, so the groups below it stay owed rather than skipped.
	let live = b"live";
	let group = id(unsafe { moq_publish_requests_create_group(requests, live.as_ptr(), live.len(), &micros(10)) });
	assert_eq!(moq_publish_group_finish(group), 0);

	assert_eq!(moq_publish_track_free(track), 0);
	let fetch = fetch_group(broadcast, "data", 5, 0);
	let request = id(fill_cb.recv());
	let group = id(moq_group_request_accept(request));
	let payload = b"history";
	assert_eq!(
		unsafe { moq_publish_group_frame(group, payload.as_ptr(), payload.len(), &micros(5)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(fetch.recv_timeout(TIMEOUT).unwrap().unwrap(), (0, payload.to_vec()));

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(fill_cb.recv_terminal(), 0, "the handler ends with its broadcast");
	let (code, protocol) = demand_cb.recv();
	assert_eq!(code, 0, "the released track nobody wants ends cleanly");
	assert!(protocol.is_none());
	assert_eq!(moq_origin_close(origin), 0);
}

/// Closing a broadcast ends a track still open on it, and read, as its publisher leaving: the
/// reader fails with `Unroutable`, whose verdict is to look for another route.
#[test]
fn closing_a_broadcast_ends_its_open_tracks_as_unroutable() {
	// The verdict is read inside the callback, where the error it delivers is recorded.
	extern "C" fn retry_callback(user_data: *mut c_void, code: i32) {
		let tx = unsafe { &*(user_data as *const mpsc::Sender<(i32, i32)>) }.clone();
		let _ = tx.send((code, moq_error_retry()));
	}

	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"close-unroutable");
	let consume = consume_local(broadcast);
	let name = b"data";
	let track =
		id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), std::ptr::null()) });
	let (tx, rx) = mpsc::channel::<(i32, i32)>();
	let tx = Box::into_raw(Box::new(tx));
	let _reader = id(unsafe {
		moq_consume_track(
			consume,
			name.as_ptr() as *const c_char,
			name.len(),
			std::ptr::null(),
			Some(retry_callback),
			tx as *mut c_void,
		)
	});

	// The reader subscribes asynchronously. Closing between lookup and subscription
	// would seal an unwanted track cleanly instead of aborting a live reader.
	let mut demand = State::lock()
		.publish
		.track_demand(Id::try_from(track).unwrap())
		.unwrap();
	crate::ffi::RUNTIME.block_on(async { while !demand.wanted_changed().await.unwrap() {} });

	assert_eq!(moq_publish_close(broadcast), 0);
	let (code, retry) = rx.recv().expect("reader callback channel closed");
	assert!(code < 0, "the reader fails, got {code}");
	assert_eq!(retry, moq_retry::MOQ_RETRY_REROUTE as i32);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
	drop(unsafe { Box::from_raw(tx) });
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

/// A raw track timed in microseconds, for tests that write [micros] timestamps.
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

/// Where [`free_ends_on_demand`] publishes a track: upfront under a name, or by serving a request.
enum Target<'a> {
	Named(u32, &'a [u8]),
	Requested(u32),
}

/// Freeing a handle ends its on-demand track, for one kind of handle `publish` makes on a
/// broadcast with a request handler. Nobody wanting the track, it closes cleanly. Published
/// upfront and still read, its reader fails and nothing asks for it again. Served from a request
/// and still read, the reader is handed to the broadcast's next track request instead of failing,
/// and reads what that request's producer writes, which accepts it with `info`, the info the track
/// was first served with.
fn free_ends_on_demand(
	path: &[u8],
	info: moq_net::track::Info,
	publish: impl Fn(Target) -> (u32, moq_net::track::Demand),
	watch: unsafe extern "C" fn(u32, ffi::moq_status_callback, *mut c_void) -> i32,
	free: extern "C" fn(u32) -> i32,
) {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, path);
	let request_cb = Callback::new();
	let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });
	let consume = consume_local(broadcast);

	let (handle, demand) = publish(Target::Named(broadcast, b"idle"));
	let demand_cb = Callback::new();
	let _watcher = id(unsafe { watch(handle, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert_eq!(free(handle), 0);
	assert!(free(handle) < 0, "freeing released the handle");
	assert_eq!(demand_cb.recv_terminal(), 0);
	let closed = crate::ffi::RUNTIME
		.block_on(async { kio::clock::timeout(TIMEOUT, demand.closed()).await })
		.expect("the freed track never closed");
	assert!(closed.is_ok(), "an unwanted track ends cleanly, got {closed:?}");

	let (handle, demand) = publish(Target::Named(broadcast, b"upfront"));
	let name = demand.name().to_string();
	let demand_cb = Callback::new();
	let _watcher = id(unsafe { watch(handle, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	let frame_cb = Callback::new();
	let _reader = consume_track(consume, name.as_bytes(), &frame_cb);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);
	assert_eq!(free(handle), 0);
	assert!(frame_cb.recv_terminal() < 0, "a reader of a freed upfront track fails");
	assert_eq!(demand_cb.recv_terminal(), 0);

	// The next request asks for this track, so the freed upfront one asked for none.
	let name = "late";
	let frame_cb = Callback::new();
	let reader = consume_track(consume, name.as_bytes(), &frame_cb);
	let request = id(request_cb.recv());
	assert_eq!(request_name(request).as_deref(), Some(name));
	let (handle, _demand) = publish(Target::Requested(request));
	let demand_cb = Callback::new();
	let watcher = id(unsafe { watch(handle, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);
	assert_eq!(free(handle), 0);

	let request = id(request_cb.recv());
	assert_eq!(request_name(request).as_deref(), Some(name));
	let track = id(unsafe { moq_track_request_accept(request, &c_track_info(&info)) });
	let payload = b"served again";
	assert_eq!(
		unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(0)) },
		0
	);
	assert_eq!(moq_consume_track_read_free(id(frame_cb.recv())), 0);

	// The watcher follows the track, not the freed handle, so it is stopped here.
	assert_eq!(moq_publish_demand_cancel(watcher), 0);
	while demand_cb.recv() > 0 {}
	cancel_track(reader, &frame_cb);
	assert_eq!(moq_publish_track_free(track), 0);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// The name a track request asks for.
fn request_name(request: u32) -> Option<String> {
	let mut got = moq_string {
		data: std::ptr::null(),
		len: 0,
	};
	assert_eq!(unsafe { moq_track_request_name(request, &mut got) }, 0);
	borrowed_string(got.data, got.len)
}

#[test]
fn track_free_ends_on_demand() {
	free_ends_on_demand(
		b"track-free",
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO),
		|target| {
			let track = id(match target {
				Target::Named(broadcast, name) => unsafe {
					moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK)
				},
				Target::Requested(request) => unsafe { moq_track_request_accept(request, &MICRO_TRACK) },
			});
			let demand = State::lock()
				.publish
				.track_demand(Id::try_from(track).unwrap())
				.unwrap();
			(track, demand)
		},
		moq_publish_track_demand,
		moq_publish_track_free,
	);
}

#[test]
fn media_free_ends_on_demand() {
	free_ends_on_demand(
		b"media-free",
		hang::container::track_info(hang::catalog::PRIORITY.audio),
		|target| {
			let head = opus_head();
			let config = moq_audio_init {
				format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
				init: init_ptr(&head),
				init_len: head.len(),
				label: std::ptr::null(),
				label_len: 0,
				hint: moq_audio_hint::default(),
			};
			let media = id(match target {
				Target::Named(broadcast, _) => unsafe { moq_publish_audio(broadcast, &config) },
				Target::Requested(request) => unsafe { moq_track_request_audio(request, &config) },
			});
			let demand = State::lock()
				.publish
				.media_demand(Id::try_from(media).unwrap())
				.unwrap();
			(media, demand)
		},
		moq_publish_media_demand,
		moq_publish_media_free,
	);
}

/// A container handle is not a media handle, so freeing one as media is refused, as demand is.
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
fn audio_free_ends_on_demand() {
	free_ends_on_demand(
		b"audio-free",
		hang::container::track_info(hang::catalog::PRIORITY.audio),
		|target| {
			let input = moq_audio_encoder_input {
				format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
				sample_rate: 48_000,
				channels: 1,
			};
			let output = moq_audio_encoder_output {
				codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
				sample_rate: 0,
				channels: 0,
				bitrate: 0,
				frame_duration_us: 0,
			};
			let producer = id(match target {
				Target::Named(broadcast, name) => unsafe {
					moq_encode_audio(
						broadcast,
						name.as_ptr() as *const c_char,
						name.len(),
						&input,
						&output,
						std::ptr::null(),
					)
				},
				Target::Requested(request) => unsafe {
					moq_track_request_encode_audio(request, &input, &output, std::ptr::null())
				},
			});
			let demand = State::lock().audio.demand(Id::try_from(producer).unwrap()).unwrap();
			(producer, demand)
		},
		moq_encode_audio_demand,
		moq_encode_audio_free,
	);
}

#[test]
fn video_free_ends_on_demand() {
	free_ends_on_demand(
		b"video-free",
		hang::container::track_info(hang::catalog::PRIORITY.video),
		|target| {
			let input = moq_video_encoder_input {
				format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
				width: 320,
				height: 240,
				framerate: moq_video_frame_rate {
					numerator: 30_000,
					denominator: 1001,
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
			let producer = id(match target {
				Target::Named(broadcast, _) => unsafe {
					moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null())
				},
				Target::Requested(request) => unsafe {
					moq_track_request_encode_video(request, &input, &output, std::ptr::null())
				},
			});
			let demand = State::lock().video.demand(Id::try_from(producer).unwrap()).unwrap();
			(producer, demand)
		},
		moq_encode_video_demand,
		moq_encode_video_free,
	);
}

#[test]
fn dynamic_serves_track_requests() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"dynamic-tracks");

	assert!(
		unsafe { moq_publish_requests(broadcast, None, std::ptr::null_mut()) } < 0,
		"a missing on_request must be refused"
	);
	let request_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });

	// The subscribe stays pending until the request is answered.
	let consume = consume_local(broadcast);
	let name = b"events";
	let frame_cb = Callback::new();
	let consumer = consume_track(consume, name, &frame_cb);

	let request = id(request_cb.recv());
	let mut got = moq_string {
		data: std::ptr::null(),
		len: 0,
	};
	assert_eq!(unsafe { moq_track_request_name(request, &mut got) }, 0);
	assert_eq!(borrowed_string(got.data, got.len).as_deref(), Some("events"));

	// Accepted as a raw track: the handle publishes like any other, and its demand is watchable.
	let track = id(unsafe { moq_track_request_accept(request, &MICRO_TRACK) });
	assert!(
		unsafe { moq_track_request_name(request, &mut got) } < 0,
		"accept consumes the request"
	);
	let demand_cb = Callback::new();
	let _watcher = id(unsafe { moq_publish_track_demand(track, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);

	let payload = b"hello dynamic track";
	assert_eq!(
		unsafe { moq_publish_track_frame(track, payload.as_ptr(), payload.len(), &micros(42)) },
		0
	);
	let frame_id = id(frame_cb.recv());
	let mut frame = moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	};
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) },
		payload
	);
	assert_eq!(read_timestamp(frame.timestamp), micros(42));
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	// A second request is aborted, and its subscriber sees the application code.
	let denied_cb = ProtocolCallback::new();
	let denied_name = b"denied";
	let denied = id(unsafe {
		moq_consume_track(
			consume,
			denied_name.as_ptr() as *const c_char,
			denied_name.len(),
			std::ptr::null(),
			Some(protocol_callback),
			denied_cb.ptr,
		)
	});
	let request = id(request_cb.recv());
	assert_eq!(moq_track_request_abort(request, 404), 0);
	assert!(moq_track_request_free(request) < 0, "abort consumes the request");
	let (code, protocol) = denied_cb.recv();
	assert!(code < 0, "a rejected subscribe is a negative terminal, got {code}");
	let protocol = protocol.expect("a rejection carries its protocol code");
	assert_eq!(protocol.kind, moq_protocol_kind::MOQ_PROTOCOL_KIND_APP as u32);
	assert_eq!(protocol.code, 64 + 404);
	assert!(
		moq_consume_track_cancel(denied) < 0,
		"the subscriber is gone after its terminal"
	);

	// A third request is freed, which rejects it too.
	let freed_cb = Callback::new();
	let _freed = consume_track(consume, b"freed", &freed_cb);
	let request = id(request_cb.recv());
	assert_eq!(moq_track_request_free(request), 0);
	assert!(freed_cb.recv_terminal() < 0, "a freed request fails its subscriber");

	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert!(moq_publish_requests_cancel(dynamic) < 0, "double-close should fail");

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn dynamic_track_request_publishes_media() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"dynamic-media");
	let request_cb = Callback::new();
	let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });

	let consume = consume_local(broadcast);
	let frame_cb = Callback::new();
	let consumer = consume_track(consume, b"audio", &frame_cb);

	let request = id(request_cb.recv());
	let init = opus_head();
	let config = moq_audio_init {
		format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
		init: init.as_ptr(),
		init_len: init.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_audio_hint::default(),
	};
	let media = id(unsafe { moq_track_request_audio(request, &config) });

	// The media handle is the one moq_publish_audio returns: frames and demand work unchanged.
	let demand_cb = Callback::new();
	let _watcher = id(unsafe { moq_publish_media_demand(media, Some(channel_callback), demand_cb.ptr) });
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_WANTED as i32);

	let payload = b"opus frame";
	assert_eq!(
		unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(1000)) },
		0
	);
	let frame_id = id(frame_cb.recv());
	assert_eq!(moq_consume_track_read_free(frame_id), 0);

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(demand_cb.recv(), moq_demand::MOQ_DEMAND_UNWANTED as i32);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(demand_cb.recv_terminal(), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A raw track request accepted after its broadcast closed is refused, and its subscriber sees the
/// publisher leave instead of a track that outlives the broadcast.
#[test]
fn track_request_accepted_after_the_broadcast_closes_is_refused() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"dynamic-closed");
	let request_cb = Callback::new();
	let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });

	let consume = consume_local(broadcast);
	let frame_cb = Callback::new();
	consume_track(consume, b"raw", &frame_cb);

	let request = id(request_cb.recv());
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(
		unsafe { moq_track_request_accept(request, &MICRO_TRACK) },
		MOQ_ERROR_NOT_FOUND
	);
	assert!(frame_cb.recv_terminal() < 0, "the subscription ended cleanly");
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// An encoder serving a track request after its broadcast closed refuses it, as a raw accept
/// does, and its subscriber sees the publisher leave rather than a track that never carries frames.
#[test]
fn track_request_encoded_after_the_broadcast_closes_is_refused() {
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
	let video_input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let video_output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	type Encode<'a> = &'a dyn Fn(u32) -> i32;
	let encoders: [(&[u8], Encode); 2] = [
		(b"encode-closed/audio", &|request| unsafe {
			moq_track_request_encode_audio(request, &audio_input, &audio_output, std::ptr::null())
		}),
		(b"encode-closed/video", &|request| unsafe {
			moq_track_request_encode_video(request, &video_input, &video_output, std::ptr::null())
		}),
	];
	for (path, encode) in encoders {
		let origin = id(moq_origin_create());
		let broadcast = publish_broadcast(origin, path);
		let request_cb = Callback::new();
		let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });

		let consume = consume_local(broadcast);
		let frame_cb = ProtocolCallback::new();
		let media = b"media";
		id(unsafe {
			moq_consume_track(
				consume,
				media.as_ptr() as *const c_char,
				media.len(),
				std::ptr::null(),
				Some(protocol_callback),
				frame_cb.ptr,
			)
		});

		let request = id(request_cb.recv());
		assert_eq!(moq_publish_close(broadcast), 0);
		assert_eq!(encode(request), MOQ_ERROR_NOT_FOUND);
		// `Unroutable`, which sends the subscriber to another route, not the encoder's `NotFound`.
		let (code, protocol) = frame_cb.recv();
		assert!(code < 0, "the subscription ended, got {code}");
		let protocol = protocol.expect("the close carries its protocol code");
		assert_eq!(protocol.kind, moq_protocol_kind::MOQ_PROTOCOL_KIND_UNROUTABLE as u32);
		assert_eq!(request_cb.recv_terminal(), 0);
		assert_eq!(moq_consume_close(consume), 0);
		assert_eq!(moq_origin_close(origin), 0);
	}
}

/// Fetch one group of a published track from Rust, since the C ABI has no fetch consumer yet,
/// delivering the consumer's index at resolve and the first frame's payload, or the fetch error.
fn fetch_group(
	broadcast: u32,
	name: &str,
	start: u64,
	priority: i8,
) -> mpsc::Receiver<Result<(u64, Vec<u8>), moq_net::Error>> {
	let consumer = State::lock()
		.publish
		.producer(Id::try_from(broadcast).unwrap())
		.unwrap()
		.consume();
	let name = name.to_string();
	let (tx, rx) = mpsc::channel();
	crate::ffi::RUNTIME.spawn(async move {
		let res = async {
			let track = consumer.track(&name)?;
			let options = moq_net::group::Fetch::default().with_priority(priority);
			let mut group = track.fetch_group(start, options).await?;
			let index = group.index();
			let frame = group.read_frame().await?.expect("expected a fetched frame");
			Ok((index, frame.payload.to_vec()))
		}
		.await;
		let _ = tx.send(res);
	});
	rx
}

#[test]
fn track_dynamic_serves_a_fetch_miss() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-dynamic");
	let name = b"data";
	let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) });

	let group_cb = Callback::new();
	let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });

	let fetch = fetch_group(broadcast, "data", 5, 11);
	let request = id(group_cb.recv());
	let mut start = 0u64;
	let mut priority = 0i8;
	let mut frame_start = 1u64;
	assert_eq!(unsafe { moq_group_request_start(request, &mut start) }, 0);
	assert_eq!(unsafe { moq_group_request_priority(request, &mut priority) }, 0);
	assert_eq!(unsafe { moq_group_request_frame_start(request, &mut frame_start) }, 0);
	assert_eq!(start, 5);
	assert_eq!(priority, 11);
	assert_eq!(frame_start, 0);

	let group = id(moq_group_request_accept(request));
	assert!(moq_group_request_free(request) < 0, "accept consumes the request");
	let payload = b"fetched";
	assert_eq!(
		unsafe { moq_publish_group_frame(group, payload.as_ptr(), payload.len(), &micros(5)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(fetch.recv_timeout(TIMEOUT).unwrap().unwrap(), (0, payload.to_vec()));

	// A rejected fetch fails as not found.
	let fetch = fetch_group(broadcast, "data", 6, 0);
	let request = id(group_cb.recv());
	assert_eq!(moq_group_request_abort(request, 9), 0);
	let err = fetch
		.recv_timeout(TIMEOUT)
		.unwrap()
		.expect_err("a rejected fetch fails");
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::NotFound)),
		"got {err:?}"
	);

	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A group request every reader narrowed past is withdrawn, and the next group its fill
/// still owes is requested without waiting for an answer.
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

/// A track's handler with an unanswered group request outstanding: the request ID, and what
/// keeps the request wanted.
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

/// A handler that ends with its broadcast withdraws a group request still unanswered, as it would
/// once its reader left: nothing watches for that reader any more, and the request would hold its
/// fill. Freeing the track first ends neither: the handler goes on serving the track's history.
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

/// An explicit cancel rejects only requests not yet delivered: one C already holds stays
/// answerable for the reader still waiting on it.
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

/// A C handler knows its groups only by key, so freeing a reader's time start says no group
/// starts at that time: the reader reads on from it, or from the group held just below it,
/// rather than failing. That includes a time just past a held group, whose fill asks only the
/// time's own key. Aborting it instead says serving it failed, which fails the reader and
/// records nothing, so a later reader asks again.
#[test]
fn a_freed_time_start_reads_on_and_an_aborted_one_fails() {
	for (time, held, first) in [
		(7, &[10][..], Some(10)),
		(5, &[4, 10][..], Some(4)),
		(7, &[10][..], None),
	] {
		let origin = id(moq_origin_create());
		let broadcast = publish_broadcast(origin, b"track-dynamic-time-start");
		let name = b"data";
		// Timed in milliseconds, with no publisher age limit, so the groups behind the live one
		// stay fresh.
		let info = moq_track_info {
			priority: 0,
			max_age_us: 0,
			max_age_unlimited: true,
			timescale: 1000,
			refresh: 0,
			refresh_present: false,
			refresh_interval_us: 0,
			refresh_interval_present: false,
			compression: 0,
		};
		let track = id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &info) });
		let group_cb = Callback::new();
		let dynamic = id(unsafe { moq_publish_track_requests(track, Some(channel_callback), group_cb.ptr) });

		// Subscribed once the groups are held, which then place the time or ask for it.
		let mut reader = {
			let mut state = State::lock();
			let writer = state.publish.writer(Id::try_from(dynamic).unwrap()).unwrap();
			let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
			// Created, so the handler still owes the history below them.
			for &key in held {
				let group = writer
					.create_group(Frame::new(moq_net::Timestamp::from_millis(key).unwrap(), &b"live"[..]))
					.unwrap();
				group.finish().unwrap();
			}
			producer.subscribe(
				moq_net::track::Subscription::default()
					.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(time))
						.with_order(moq_net::track::Order::Ascending)]),
			)
		};
		// Nothing is read before the time start is answered.
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_recv_group(&waiter).is_pending());
		let request = id(group_cb.recv_reading(&mut reader));
		let mut start = 0u64;
		assert_eq!(unsafe { moq_group_request_start(request, &mut start) }, 0);
		assert_eq!(start, time);
		let Some(first) = first else {
			assert_eq!(moq_group_request_abort(request, 9), 0);
			for _ in 0..2 {
				assert!(
					matches!(reader.poll_recv_group(&waiter), std::task::Poll::Ready(Err(_))),
					"not group 10, which the cache holds past the time"
				);
			}
			// Nothing recorded the time's key dropped, so a fresh reader asks for it again.
			let mut again = {
				let mut state = State::lock();
				let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
				producer.subscribe(
					moq_net::track::Subscription::default()
						.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(time))]),
				)
			};
			let request = id(group_cb.recv_reading(&mut again));
			assert_eq!(unsafe { moq_group_request_start(request, &mut start) }, 0);
			assert_eq!(start, time);
			assert_eq!(moq_group_request_free(request), 0);
			drop((reader, again));
			assert_eq!(moq_publish_requests_cancel(dynamic), 0);
			let terminal = loop {
				match group_cb.recv() {
					code if code > 0 => drop(moq_group_request_free(id(code))),
					code => break code,
				}
			};
			assert_eq!(terminal, 0);
			assert_eq!(moq_publish_track_finish(track), 0);
			assert_eq!(moq_publish_close(broadcast), 0);
			assert_eq!(moq_origin_close(origin), 0);
			continue;
		};
		assert_eq!(moq_group_request_free(request), 0);
		// The keys after it up to the next group held are asked as misses, rejected too.
		let group = loop {
			match reader.poll_recv_group(&waiter) {
				std::task::Poll::Ready(Ok(Some(group))) => break group,
				std::task::Poll::Ready(res) => {
					panic!(
						"the reader reads on: {:?}",
						res.map(|group| group.map(|group| group.start))
					)
				}
				std::task::Poll::Pending => {}
			}
			if let Ok(code) = group_cb.rx.recv_timeout(std::time::Duration::from_millis(10)) {
				assert_eq!(moq_group_request_free(id(code)), 0);
			}
		};
		assert_eq!(group.start, first, "time {time}");

		drop(reader);
		assert_eq!(moq_publish_requests_cancel(dynamic), 0);
		// A miss asked before the reader left may still be queued ahead of the terminal.
		let terminal = loop {
			match group_cb.recv() {
				code if code > 0 => drop(moq_group_request_free(id(code))),
				code => break code,
			}
		};
		assert_eq!(terminal, 0);
		assert_eq!(moq_publish_track_finish(track), 0);
		assert_eq!(moq_publish_close(broadcast), 0);
		assert_eq!(moq_origin_close(origin), 0);
	}
}

/// Rejecting a group request fails only the readers waiting on it: the group is not named
/// dropped, so a later subscriber asks again.
#[test]
fn a_rejected_group_request_binds_only_its_readers() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"track-dynamic-refused");
	let name = b"data";
	// No max age: the default zero one refuses history past the live group, as a fetch does.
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

	// The live feed ran from 10 and ended, so only a fill can serve group 6.
	{
		let mut state = State::lock();
		let writer = state.publish.writer(Id::try_from(dynamic).unwrap()).unwrap();
		let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
		// Created, so the handler still owes the history below it.
		let group = writer
			.create_group(Frame::new(moq_net::Timestamp::from_micros(10).unwrap(), &b"live"[..]))
			.unwrap();
		group.finish().unwrap();
		drop(producer.clone().finish().unwrap());
	}
	let subscribe = || {
		let subscription = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(6)).with_end(6)]);
		let mut state = State::lock();
		let producer = state.publish.track_producer(Id::try_from(track).unwrap()).unwrap();
		producer.subscribe(subscription)
	};
	let waiter = kio::Waiter::noop();

	let mut start = 0u64;
	for reject in [
		|request| moq_group_request_abort(request, 9),
		|request| moq_group_request_free(request),
	] {
		let mut reader = subscribe();
		let request = id(group_cb.recv_reading(&mut reader));
		assert_eq!(unsafe { moq_group_request_start(request, &mut start) }, 0);
		assert_eq!(start, 6);
		assert_eq!(reject(request), 0);
	}

	let mut reader = subscribe();
	let request = id(group_cb.recv_reading(&mut reader));
	let group = id(moq_group_request_accept(request));
	let payload = b"fetched";
	assert_eq!(
		unsafe { moq_publish_group_frame(group, payload.as_ptr(), payload.len(), &micros(6)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);
	let std::task::Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&waiter) else {
		panic!("the accepted group reaches the reader");
	};
	assert_eq!(group.start, 6);

	drop(reader);
	assert_eq!(moq_publish_requests_cancel(dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn track_request_dynamic_survives_accept() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"request-dynamic");
	let request_cb = Callback::new();
	let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });

	// A fetch of a track the broadcast has not declared requests the track first.
	let fetch = fetch_group(broadcast, "archive", 9, 0);
	let request = id(request_cb.recv());
	let group_cb = Callback::new();
	let track_dynamic = id(unsafe { moq_track_request_requests(request, Some(channel_callback), group_cb.ptr) });
	let track = id(unsafe { moq_track_request_accept(request, &MICRO_TRACK) });

	let group_request = id(group_cb.recv());
	let mut start = 0u64;
	assert_eq!(unsafe { moq_group_request_start(group_request, &mut start) }, 0);
	assert_eq!(start, 9);
	let group = id(moq_group_request_accept(group_request));
	let payload = b"archive";
	assert_eq!(
		unsafe { moq_publish_group_frame(group, payload.as_ptr(), payload.len(), &micros(9)) },
		0
	);
	assert_eq!(moq_publish_group_finish(group), 0);
	assert_eq!(fetch.recv_timeout(TIMEOUT).unwrap().unwrap(), (0, payload.to_vec()));

	assert_eq!(moq_publish_requests_cancel(track_dynamic), 0);
	assert_eq!(group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn local_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"live";
	let broadcast = publish_broadcast(origin, path);

	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media = id(publish_audio(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });

	let catalog_id = id(catalog_cb.recv());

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
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id, 0, &mut audio_cfg) }, 0);
	assert_eq!(audio_cfg.sample_rate, 48000);
	assert_eq!(audio_cfg.channel_count, 2);

	let codec = unsafe {
		std::str::from_utf8(std::slice::from_raw_parts(
			audio_cfg.codec.cast::<u8>(),
			audio_cfg.codec_len,
		))
	}
	.unwrap();
	assert_eq!(codec, "opus");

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
	assert!(
		unsafe { moq_consume_video_config(catalog_id, 0, &mut video_cfg) } < 0,
		"video config should fail (no video tracks)"
	);

	let frame_cb = Callback::new();
	let track = id(unsafe { moq_consume_audio(catalog_id, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	let payload = b"opus audio payload data";
	let timestamp_us: u64 = 1_000_000;
	assert_eq!(
		unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(timestamp_us)) },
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
	assert_eq!(frame.payload_size, payload.len());
	assert_eq!(read_timestamp(frame.timestamp), micros(timestamp_us));

	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, payload, "frame payload should match");

	assert_eq!(moq_consume_read_free(frame_id), 0);
	assert_eq!(moq_consume_audio_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "audio close delivers terminal 0");
	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn follow_local() {
	let origin = id(moq_origin_create());

	// Start waiting before the broadcast exists: the announcement arrives afterwards.
	let cb = Callback::new();
	let path = b"live";
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});

	let broadcast = publish_broadcast(origin, path);
	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media = id(publish_audio(broadcast, format, &init, None));

	// The broadcast handle; the wait carries on for the next identity until cancelled.
	let consume = id(cb.recv());
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "cancel delivers terminal 0");

	// The delivered handle behaves like one from moq_origin_request.
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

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
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id, 0, &mut audio_cfg) }, 0);
	assert_eq!(audio_cfg.sample_rate, 48000);
	assert_eq!(audio_cfg.channel_count, 2);

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Publish an Opus rendition on `a/source` (served under `source_identity`) and describe it
/// in `a/pub`'s catalog as a sibling reference, returning (source, media, broadcast).
fn publish_sibling_audio(origin: u32, source_identity: &str) -> (u32, u32, u32) {
	// Only the sibling serves the track; the catalog broadcast just describes it.
	let source = stable_route(origin, b"a/source", 0, source_identity, 0).1;
	let init = opus_head();
	let media = id(publish_audio(
		source,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&init,
		None,
	));

	// The importer picks the track name, and the catalog rendition must key on the same one.
	let name = {
		let mut state = State::lock();
		let catalog = state.publish.target(Id::try_from(source).unwrap()).unwrap().catalog;
		let catalog = catalog.modify(None).unwrap();
		catalog
			.audio
			.renditions
			.keys()
			.next()
			.expect("the importer publishes one audio rendition")
			.clone()
	};

	let broadcast = publish_broadcast(origin, b"a/pub");
	let codec = "opus";
	let sibling = "./source";
	let config = moq_audio_config {
		name: name.as_ptr() as *const c_char,
		name_len: name.len(),
		label: std::ptr::null(),
		label_len: 0,
		codec: codec.as_ptr() as *const c_char,
		codec_len: codec.len(),
		description: std::ptr::null(),
		description_len: 0,
		sample_rate: 48000,
		channel_count: 2,
		container: moq_container::default(),
		jitter_us: 0,
		has_jitter: false,
		warmup_us: 0,
		has_warmup: false,
		broadcast: sibling.as_ptr() as *const c_char,
		broadcast_len: sibling.len(),
		track: std::ptr::null(),
		track_len: 0,
	};
	assert_eq!(unsafe { moq_publish_audio_config(broadcast, &config) }, 0);
	(source, media, broadcast)
}

/// A catalog rendition may name a sibling broadcast (`./source`), and the track then lives
/// there, not on the broadcast the catalog came from. Ignoring the reference subscribes on the
/// catalog's own broadcast: `NotFound`, or a same-named local track with mismatched metadata.
#[test]
fn consume_audio_follows_a_sibling_broadcast_reference() {
	let origin = id(moq_origin_create());
	let (source, media, broadcast) = publish_sibling_audio(origin, &fresh_identity());

	let consume = request_broadcast(origin, b"a/pub");
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	let frame_cb = Callback::new();
	let track = id(unsafe { moq_consume_audio(catalog_id, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	// Published on the sibling, so it only arrives if the reference was followed.
	let payload = b"opus audio payload data";
	let timestamp_us: u64 = 1_000_000;
	assert_eq!(
		unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(timestamp_us)) },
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
	let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
	assert_eq!(received, payload, "the sibling broadcast's frame should arrive");
	assert_eq!(read_timestamp(frame.timestamp), micros(timestamp_us));

	assert_eq!(moq_consume_read_free(frame_id), 0);
	assert_eq!(moq_consume_audio_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "audio close delivers terminal 0");
	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_publish_close(source), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A decoder whose rendition names a sibling broadcast that is never announced waits on it
/// forever, so a cancel during that wait must still end the task with a terminal `0`.
#[test]
fn decoders_cancel_while_resolving_a_sibling() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"r/pub");
	{
		let mut state = State::lock();
		let catalog = state.publish.target(Id::try_from(broadcast).unwrap()).unwrap().catalog;
		let mut catalog = catalog.modify(None).unwrap();
		let missing = moq_net::path::Relative::new("./missing").unwrap();
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.broadcast = Some(missing.clone());
		catalog.audio.renditions.insert("audio".to_string(), audio);
		// H.264, which `openh264` decodes on every host, so the decoder opens and then waits on the
		// sibling: a codec this build cannot decode would end the task before the cancel lands.
		let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		video.broadcast = Some(missing);
		catalog.video.renditions.insert("video".to_string(), video);
	}

	let consume = request_broadcast(origin, b"r/pub");
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	let audio_output = moq_audio_decoder_output {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 0,
		channels: 0,
		delay: moq_delay::default(),
		start: 0,
		fixed: false,
	};
	let audio_cb = Callback::new();
	let audio = id(unsafe { moq_decode_audio(catalog_id, 0, &audio_output, Some(channel_callback), audio_cb.ptr) });
	let video_output = moq_video_decoder_output {
		delay: moq_delay::default(),
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 0,
		height: 0,
		start: 0,
		..Default::default()
	};
	let video_cb = Callback::new();
	let video = id(unsafe { moq_decode_video(catalog_id, 0, &video_output, Some(channel_callback), video_cb.ptr) });

	assert_eq!(moq_decode_audio_cancel(audio), 0);
	let code = audio_cb
		.rx
		.recv_timeout(TIMEOUT)
		.expect("audio cancel ends the resolve wait");
	assert_eq!(code, 0, "a cancelled audio decoder ends cleanly");
	assert_eq!(moq_decode_video_cancel(video), 0);
	let code = video_cb
		.rx
		.recv_timeout(TIMEOUT)
		.expect("video cancel ends the resolve wait");
	assert_eq!(code, 0, "a cancelled video decoder ends cleanly");

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A decoded consumer follows a rendition's sibling reference too, decoding the
/// sibling's track rather than looking for it on the catalog's own broadcast.
#[test]
fn decode_audio_follows_a_sibling_broadcast_reference() {
	let origin = id(moq_origin_create());
	let identity = fresh_identity();
	let source = stable_route(origin, b"d/source", 0, &identity, 0).1;
	let input = moq_audio_encoder_input {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 48_000,
		channels: 1,
	};
	let output = moq_audio_encoder_output {
		codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
		sample_rate: 0,
		channels: 0,
		bitrate: 0,
		frame_duration_us: 0,
	};
	let producer = id(unsafe { moq_encode_audio(source, c"audio".as_ptr(), 5, &input, &output, std::ptr::null()) });
	let pcm: Vec<u8> = (0..960).flat_map(|i| (i as f32 / 960.0).to_le_bytes()).collect();
	let frame = moq_audio_frame {
		timestamp: micros(0),
		data: pcm.as_ptr(),
		data_size: pcm.len(),
	};
	assert_eq!(unsafe { moq_encode_audio_frame(producer, &frame) }, 0);
	assert_eq!(moq_encode_audio_finish(producer), 0);

	// Describe the sibling's rendition in `d/pub`'s catalog, pointing back at it.
	let broadcast = publish_broadcast(origin, b"d/pub");
	{
		let mut state = State::lock();
		let (name, mut config) = {
			let catalog = state.publish.target(Id::try_from(source).unwrap()).unwrap().catalog;
			let catalog = catalog.modify(None).unwrap();
			let (name, config) = catalog.audio.renditions.iter().next().expect("one rendition");
			(name.clone(), config.clone())
		};
		config.broadcast = Some(moq_net::path::Relative::new("./source").unwrap());
		let catalog = state.publish.target(Id::try_from(broadcast).unwrap()).unwrap().catalog;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	}

	let consume = request_broadcast(origin, b"d/pub");
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());
	let decoded = moq_audio_decoder_output {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 0,
		channels: 0,
		delay: moq_delay {
			max_us: 30_000_000,
			..moq_delay::default()
		},
		start: 0,
		fixed: false,
	};
	let read_cb = Callback::new();
	id(unsafe { moq_decode_audio(catalog_id, 0, &decoded, Some(channel_callback), read_cb.ptr) });
	let mut frames = 0;
	loop {
		let code = read_cb.recv();
		if code <= 0 {
			assert_eq!(code, 0, "the sibling's finished track closes cleanly");
			break;
		}
		frames += 1;
		assert_eq!(moq_decode_audio_read_free(id(code)), 0);
	}
	assert!(frames > 0, "the sibling's audio decodes");

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_publish_close(source), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn follow_close_cancels() {
	let origin = id(moq_origin_create());

	// Wait for a broadcast that never arrives, then cancel it.
	let cb = Callback::new();
	let path = b"never";
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});

	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "close delivers terminal 0");
	assert!(moq_origin_follow_cancel(task) < 0, "double-close should fail");

	assert_eq!(moq_origin_close(origin), 0);
}

/// Route `path` on `origin` with `options` from Rust, keeping the Rust route.
fn publish(origin: u32, path: &str, options: moq_net::origin::RouteOptions) -> moq_net::origin::Route {
	let _runtime = crate::ffi::RUNTIME.enter();
	let origin = crate::Id::try_from(origin).unwrap();
	State::lock().origin.get(origin).unwrap().route(path, options).unwrap()
}

/// Route `path` on `origin` under a fresh identity, as each run of a publisher does.
fn publish_run(origin: u32, path: &str) -> moq_net::origin::Route {
	publish(origin, path, moq_net::origin::RouteOptions::default())
}

/// Another publisher identity taking the path delivers a fresh handle on the same wait.
#[test]
fn follow_delivers_a_restart() {
	let origin = id(moq_origin_create());
	let cb = Callback::new();
	let path = b"live";
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});

	let first_run = publish_run(origin, "live");
	let first = id(cb.recv());
	let second_run = publish_run(origin, "live");
	let second = id(cb.recv());
	assert_ne!(first, second, "the restart delivered the old handle");

	assert_eq!(moq_consume_close(first), 0);
	assert_eq!(moq_consume_close(second), 0);
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "cancel delivers terminal 0");
	drop((first_run, second_run));
	assert_eq!(moq_origin_close(origin), 0);
}

/// Another identity taking over while the wait resolves is the one it delivers, and the cancel's
/// terminal is the next callback. `dynamic_at` is where the route the wait first resolves
/// through covers the path: above it, the takeover's restart lands while resolving; at it, the
/// origin holds that restart. The hold runs on the runtime's clock, so moq-net's follow tests
/// prove on a simulated clock that the held restart never delivers it again.
fn follow_delivers_a_takeover_once(dynamic_at: &str) {
	let origin = id(moq_origin_create());
	let dynamic = {
		let _runtime = crate::ffi::RUNTIME.enter();
		let origin = crate::Id::try_from(origin).unwrap();
		State::lock()
			.origin
			.get(origin)
			.unwrap()
			.claim(dynamic_at, moq_net::origin::RouteOptions::default())
			.unwrap()
	};
	let cb = Callback::new();
	let path = b"live";
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});

	// The wait is on the dynamic route's answer when the exact path takes over under another identity.
	let _unanswered = crate::ffi::RUNTIME.block_on(dynamic.requested()).unwrap();
	let takeover = publish_run(origin, "live");
	let delivered = id(cb.recv());

	assert_eq!(moq_consume_close(delivered), 0);
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "cancel delivers terminal 0");
	drop((takeover, dynamic));
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn follow_delivers_a_takeover_once_while_resolving() {
	follow_delivers_a_takeover_once("");
}

#[test]
fn follow_delivers_a_held_takeover_once() {
	follow_delivers_a_takeover_once("live");
}

/// The signature of `moq_origin_request`.
type Resolve =
	unsafe extern "C" fn(u32, *const c_char, usize, u32, crate::ffi::moq_status_callback, *mut c_void) -> i32;

/// Resolve `live` on `origin` through `call`, pinned to `identity`.
fn resolve_pinned(call: Resolve, origin: u32, identity: &str, cb: &Callback) -> i32 {
	let path = b"live";
	let identity = parse_identity(identity);
	let code = unsafe {
		call(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			identity,
			Some(channel_callback),
			cb.ptr,
		)
	};
	assert_eq!(moq_identity_free(identity), 0);
	code
}

/// An identity pins both resolutions to one stream: a request for another one fails, and a
/// follower never delivers another one taking over but delivers its own once it serves again.
#[test]
fn an_identity_pins_request_and_follow() {
	let origin = id(moq_origin_create());
	let identity = moq_net::Identity::random();
	let first = publish(
		origin,
		"live",
		moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0),
	);
	let identity = identity.to_string();

	let cb = Callback::new();
	id(resolve_pinned(moq_origin_request, origin, &identity, &cb));
	assert_eq!(moq_consume_close(id(cb.recv())), 0);
	assert_eq!(cb.recv_terminal(), 0);
	let cb = Callback::new();
	id(resolve_pinned(
		moq_origin_request,
		origin,
		moq_net::Identity::random().as_ref(),
		&cb,
	));
	assert!(cb.recv() < 0, "another identity resolved");

	// Another identity winning the path leaves the pinned stream to its own routes: the
	// follower delivers it while it still serves, and nothing for the winner.
	let second = publish_run(origin, "live");
	let cb = Callback::new();
	let path = b"live";
	let pin = parse_identity(&identity);
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			pin,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});
	assert_eq!(moq_identity_free(pin), 0);
	let delivered = id(cb.recv());
	assert_eq!(moq_consume_close(delivered), 0);
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "cancel delivers terminal 0");
	drop((first, second));
	assert_eq!(moq_origin_close(origin), 0);
}

/// Serve `prefix` on `origin` dynamically.
fn serve_dynamic(origin: u32, prefix: &str) -> moq_net::origin::Claim {
	let _runtime = crate::ffi::RUNTIME.enter();
	let origin = crate::Id::try_from(origin).unwrap();
	State::lock()
		.origin
		.get(origin)
		.unwrap()
		.claim(prefix, moq_net::origin::RouteOptions::default())
		.unwrap()
}

/// Wait for the broadcast at `path` on `origin`, delivering each identity through `cb`.
fn follow(origin: u32, path: &[u8], cb: &Callback) -> u32 {
	id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			cb.ptr,
		)
	})
}

/// Forwards each code through `tx`, holding the caller inside its first delivery until `hold`
/// fires.
struct Gate {
	tx: mpsc::Sender<i32>,
	hold: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

/// [gated_callback] for [moq_origin_follow], forwarding through [follow_code].
extern "C" fn gated_follow_callback(user_data: *mut c_void, event: moq_follow_event, code: i32) {
	gated_callback(user_data, follow_code(event, code));
}

extern "C" fn gated_callback(user_data: *mut c_void, code: i32) {
	let gate = unsafe { &*(user_data as *const Gate) };
	// The receiver may free gate as soon as it receives the terminal code.
	let hold = gate.hold.lock().unwrap().take();
	let tx = gate.tx.clone();
	let _ = tx.send(code);
	if let Some(hold) = hold {
		let _ = hold.recv();
	}
}

/// An end is a gap that ended every request on the old route, even when the same stream
/// announces again before the follower looks. So the stream serving the path afterwards is
/// delivered again, though the caller still holds a handle to it.
#[test]
fn follow_delivers_the_identity_again_after_an_end() {
	let origin = id(moq_origin_create());
	let (tx, rx) = mpsc::channel();
	let (release, hold) = mpsc::channel();
	let gate = Box::new(Gate {
		tx,
		hold: std::sync::Mutex::new(Some(hold)),
	});
	let path = b"live";
	let task = id(unsafe {
		moq_origin_follow(
			origin,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(gated_follow_callback),
			&*gate as *const Gate as *mut c_void,
		)
	});
	let recv = || rx.recv_timeout(TIMEOUT).expect("callback timed out");

	let options = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let run = publish(origin, "live", options);
	let first = id(recv());

	// Hold the wait inside that delivery so both changes are on hand when it next looks: the
	// same stream announcing again after its route left is still a gap.
	{
		let _runtime = crate::ffi::RUNTIME.enter();
		run.withdraw();
		run.announce().unwrap();
	}
	release.send(()).unwrap();
	assert_eq!(recv(), FOLLOW_OFFLINE, "the gap is reported before the return");
	let again = id(recv());

	assert_eq!(moq_consume_close(first), 0);
	assert_eq!(moq_consume_close(again), 0);
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(recv(), 0, "cancel delivers terminal 0");
	drop((run, gate));
	assert_eq!(moq_origin_close(origin), 0);
}

/// Freeing a delivered handle changes nothing about the path, and another identity taking it
/// over is delivered. moq-net's follow tests prove on a simulated clock that the freed
/// takeover is never delivered again.
#[test]
fn follow_waits_for_another_identity_after_a_freed_takeover() {
	let origin = id(moq_origin_create());
	let dynamic = serve_dynamic(origin, "live");
	let cb = Callback::new();
	let task = follow(origin, b"live", &cb);

	let _unanswered = crate::ffi::RUNTIME.block_on(dynamic.requested()).unwrap();
	let takeover = publish_run(origin, "live");
	assert_eq!(moq_consume_close(id(cb.recv())), 0);

	let next = publish_run(origin, "live");
	assert_eq!(moq_consume_close(id(cb.recv())), 0);
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(cb.recv_terminal(), 0, "cancel delivers terminal 0");
	drop((takeover, next, dynamic));
	assert_eq!(moq_origin_close(origin), 0);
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

/// The raw audio publish path: PCM in, an Opus track out. The decode half has
/// its own coverage in moq-audio; this pins the producer lifecycle the C surface
/// owns, including that a finished handle is gone.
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

/// `frame_duration_us` is microseconds so the C surface can ask for Opus' 2.5 ms
/// frame, which no integer millisecond field can express. 0 keeps the 20 ms
/// default, and a duration Opus does not code is refused.
#[test]
fn audio_raw_publish_frame_durations() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"audio-frame-duration-test");

	let input = moq_audio_encoder_input {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 48_000,
		channels: 2,
	};
	let encode = |name: &[u8], frame_duration_us: u64| {
		let output = moq_audio_encoder_output {
			codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
			sample_rate: 0,
			channels: 0,
			bitrate: 0,
			frame_duration_us,
		};
		unsafe {
			moq_encode_audio(
				broadcast,
				name.as_ptr() as *const c_char,
				name.len(),
				&input,
				&output,
				std::ptr::null(),
			)
		}
	};

	let producer = id(encode(b"fine", 2_500));

	// 2.5 ms of silence: interleaved stereo f32 at 48 kHz, one encoded frame's worth.
	let samples = vec![0.0f32; 120 * 2];
	let pcm = unsafe { std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), std::mem::size_of_val(&samples[..])) };
	let frame = moq_audio_frame {
		timestamp: micros(0),
		data: pcm.as_ptr(),
		data_size: pcm.len(),
	};
	assert_eq!(unsafe { moq_encode_audio_frame(producer, &frame) }, 0);
	assert_eq!(moq_encode_audio_finish(producer), 0);

	assert_eq!(moq_encode_audio_finish(id(encode(b"default", 0))), 0, "0 = 20 ms");
	assert!(encode(b"rounded", 2_000) < 0, "2 ms is not an opus frame duration");

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A mid-gray RGBA frame, encodable without a camera.
fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
	vec![0x80u8; width as usize * height as usize * 4]
}

/// A finished encoder reaches a C decoder as an end read in microseconds rather
/// than vanishing: Opus pads a partial last frame, so the finish publishes where
/// the source really stopped. The default start decodes the finished track from
/// its first group rather than waiting at its end, even when it is shorter than
/// the warmup a mid-stream join trims.
#[test]
fn audio_raw_decode_reads_the_encoder_end() {
	const START_US: u64 = 123_000;
	// One partial frame, shorter than the 80 ms warmup a mid-stream join trims: decoded
	// from the track's first packet, only the codec's pre-skip is dropped.
	const SAMPLES: usize = 860;

	let origin = id(moq_origin_create());
	let path = b"audio-raw-end-test";
	let broadcast = publish_broadcast(origin, path);
	let input = moq_audio_encoder_input {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 48_000,
		channels: 1,
	};
	let output = moq_audio_encoder_output {
		codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
		sample_rate: 0,
		channels: 0,
		bitrate: 0,
		frame_duration_us: 0,
	};
	let producer = id(unsafe { moq_encode_audio(broadcast, c"audio".as_ptr(), 5, &input, &output, std::ptr::null()) });
	let pcm: Vec<u8> = (0..SAMPLES)
		.flat_map(|i| (i as f32 / SAMPLES as f32).to_le_bytes())
		.collect();
	let frame = moq_audio_frame {
		timestamp: micros(START_US),
		data: pcm.as_ptr(),
		data_size: pcm.len(),
	};
	assert_eq!(unsafe { moq_encode_audio_frame(producer, &frame) }, 0);
	assert_eq!(moq_encode_audio_finish(producer), 0);

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());
	let decoded = moq_audio_decoder_output {
		format: moq_audio_sample_format::MOQ_AUDIO_SAMPLE_FORMAT_F32 as u32,
		sample_rate: 0,
		channels: 0,
		delay: moq_delay {
			max_us: 30_000_000,
			..moq_delay::default()
		},
		start: 0,
		fixed: false,
	};
	let read_cb = Callback::new();
	id(unsafe { moq_decode_audio(catalog_id, 0, &decoded, Some(channel_callback), read_cb.ptr) });

	let mut frames = 0;
	let mut ends = Vec::new();
	loop {
		let code = read_cb.recv();
		if code <= 0 {
			assert_eq!(code, 0, "a finished track closes cleanly");
			break;
		}
		let mut read = moq_audio_read {
			kind: moq_decode_read_kind::MOQ_DECODE_READ_GAP,
			frame: moq_audio_frame {
				timestamp: moq_timestamp::default(),
				data: std::ptr::null(),
				data_size: 0,
			},
			gap: moq_decode_gap::default(),
			end: moq_timestamp::default(),
			delay_us: 0,
		};
		assert_eq!(unsafe { moq_decode_audio_read(id(code), &mut read) }, 0);
		match read.kind {
			moq_decode_read_kind::MOQ_DECODE_READ_FRAME => {
				assert!(!read.frame.data.is_null());
				frames += 1;
			}
			moq_decode_read_kind::MOQ_DECODE_READ_END => {
				assert!(read.frame.data.is_null(), "an end carries no samples");
				ends.push(read.end);
			}
			moq_decode_read_kind::MOQ_DECODE_READ_GAP => panic!("nothing was lost"),
		}
		assert_eq!(moq_decode_audio_read_free(id(code)), 0);
	}
	assert!(frames > 0, "a finished track decodes from its start");
	assert_eq!(ends, [micros(START_US + SAMPLES as u64 * 1_000_000 / 48_000)]);

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A finite batch must wait for the asynchronous decoder to subscribe.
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

/// The publish-side mirror of [`video_raw_decode`]: hand raw RGBA to
/// `moq_encode_video` and read decoded I420 back out of
/// `moq_decode_video`, so the encode and decode halves meet on the wire.
#[test]
fn video_raw_publish_consume() {
	let origin = id(moq_origin_create());
	let path = b"video-raw-publish-test";
	let broadcast = publish_broadcast(origin, path);

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30_000,
			denominator: 1001,
		},
	};
	// Software so the test is deterministic everywhere: `Auto` would reach for a
	// hardware backend that CI runners don't have.
	let output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let producer = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });

	let rgba = gray_rgba(320, 240);
	let publish = |index: u64| {
		let frame = moq_video_encoder_frame {
			timestamp: micros(index * 1_001_000 / 30),
			data: rgba.as_ptr(),
			data_size: rgba.len(),
		};
		assert_eq!(unsafe { moq_encode_video_frame(producer, &frame) }, 0);
	};

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	let decoder = moq_video_decoder_output {
		delay: moq_delay {
			max_us: 10_000_000,
			..moq_delay::default()
		},
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 0,
		height: 0,
		start: 0,
		..Default::default()
	};
	let frame_cb = Callback::new();
	let consumer = id(unsafe { moq_decode_video(catalog_id, 0, &decoder, Some(channel_callback), frame_cb.ptr) });
	wait_video_viewer(producer);
	assert_eq!(moq_encode_video_cut(producer), 0);
	for i in 0..20u64 {
		publish(i);
	}

	let frame_id = id(frame_cb.recv());
	// Hold the frame across cancellation: its id owns the decoded picture, so it
	// stays readable after the terminal callback and until it is freed.
	assert_eq!(moq_decode_video_cancel(consumer), 0);
	loop {
		let code = frame_cb.recv();
		if code > 0 {
			assert_eq!(moq_decode_video_read_free(id(code)), 0);
		} else {
			assert_eq!(code, 0, "raw video close delivers terminal 0");
			break;
		}
	}

	let frame = video_frame(frame_id);
	assert_eq!(frame.width, 320);
	assert_eq!(frame.height, 240);
	assert_eq!(frame.data_size, 320 * 240 * 3 / 2, "tightly-packed I420");

	// Pixels are produced once per id, so a second read hands back the same buffer.
	assert_eq!(
		video_frame(frame_id).data,
		frame.data,
		"the pixel pointer is stable until the id is freed"
	);

	assert_eq!(moq_decode_video_read_free(frame_id), 0);
	assert_eq!(
		video_read(frame_id).0,
		Error::FrameNotFound.code(),
		"a freed id is released, not left readable"
	);
	assert_eq!(moq_decode_video_read_free(frame_id), Error::FrameNotFound.code());

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_encode_video_finish(producer), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A simulcast rung written while nobody watches it stays in the catalog and publishes nothing;
/// its first viewer starts at the first frame written after it joined.
#[test]
fn an_unwatched_video_rung_publishes_nothing() {
	let (bandwidth, _estimate) = test_allocator();
	let origin = id(moq_origin_create());
	let path = b"video-rung-demand-test";
	let broadcast = publish_broadcast(origin, path);

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let encode = |name: &[u8], bitrate, lower| {
		let output = moq_video_encoder_output {
			codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
			bitrate,
			join_us: 0,
			backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
			encoder: std::ptr::null(),
			encoder_len: 0,
		};
		let options = moq_video_encode_options { bandwidth, lower };
		id(unsafe { moq_encode_video(broadcast, name.as_ptr().cast(), name.len(), &input, &output, &options) })
	};
	let low = encode(b"low", 500_000, 0);
	let high = encode(b"high", 1_000_000, low);
	let rgba = gray_rgba(320, 240);
	let write = |index: u64| {
		let frame = moq_video_encoder_frame {
			timestamp: micros(index * 33_333),
			data: rgba.as_ptr(),
			data_size: rgba.len(),
		};
		assert_eq!(unsafe { moq_encode_video_frame(high, &frame) }, 0);
	};
	for index in 0..5 {
		write(index);
	}

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());
	let decoder = moq_video_decoder_output {
		delay: moq_delay {
			max_us: 10_000_000,
			..moq_delay::default()
		},
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		..Default::default()
	};
	// Renditions are listed by name, so the first is "high".
	let frame_cb = Callback::new();
	let consumer = id(unsafe { moq_decode_video(catalog_id, 0, &decoder, Some(channel_callback), frame_cb.ptr) });
	wait_video_viewer(high);
	for index in 5..25 {
		write(index);
	}

	let first = id(frame_cb.recv());
	assert_eq!(
		video_frame(first).timestamp,
		micros(5 * 33_333),
		"an unwatched frame was published"
	);
	assert_eq!(moq_decode_video_read_free(first), 0);
	assert_eq!(moq_decode_video_cancel(consumer), 0);
	loop {
		let code = frame_cb.recv();
		if code <= 0 {
			assert_eq!(code, 0);
			break;
		}
		assert_eq!(moq_decode_video_read_free(id(code)), 0);
	}

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_encode_video_finish(high), 0);
	assert_eq!(moq_encode_video_finish(low), 0);
	assert_eq!(moq_allocator_close(bandwidth), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A request the decoder cannot honor fails before anything is subscribed, so
/// no session is needed: an unknown pixel format or start, a half-set or odd size,
/// and a size whose packed bytes don't fit are all refused, as is a null output.
/// A valid request against a bogus catalog gets past validation and fails on
/// the lookup instead.
#[test]
fn video_raw_decode_output_rejected() {
	use crate::ffi::ReturnCode;

	let bad_format = moq_video_decoder_output {
		delay: moq_delay::default(),
		format: 999,
		width: 0,
		height: 0,
		start: 0,
		..Default::default()
	};
	assert_eq!(
		unsafe { moq_decode_video(1, 0, &bad_format, Some(ignore_callback), std::ptr::null_mut()) },
		Error::InvalidCode.code()
	);

	let bad_start = moq_video_decoder_output {
		delay: moq_delay::default(),
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 0,
		height: 0,
		start: moq_decode_start::MOQ_DECODE_START_LATEST as u32 + 1,
		..Default::default()
	};
	assert_eq!(
		unsafe { moq_decode_video(1, 0, &bad_start, Some(ignore_callback), std::ptr::null_mut()) },
		Error::InvalidCode.code()
	);

	for (width, height) in [(320, 0), (0, 240), (321, 240), (320, 241), (u32::MAX - 1, u32::MAX - 1)] {
		let bad_size = moq_video_decoder_output {
			delay: moq_delay::default(),
			format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
			width,
			height,
			start: 0,
			..Default::default()
		};
		assert_eq!(
			unsafe { moq_decode_video(1, 0, &bad_size, Some(ignore_callback), std::ptr::null_mut()) },
			Error::InvalidConfig(String::new()).code(),
			"size {width}x{height} must be refused"
		);
	}

	assert_eq!(
		unsafe { moq_decode_video(1, 0, std::ptr::null(), Some(ignore_callback), std::ptr::null_mut()) },
		Error::InvalidPointer.code()
	);

	let valid = moq_video_decoder_output {
		delay: moq_delay::default(),
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 160,
		height: 120,
		start: 0,
		..Default::default()
	};
	assert_eq!(
		unsafe { moq_decode_video(u32::MAX / 2, 0, &valid, Some(ignore_callback), std::ptr::null_mut(),) },
		Error::CatalogNotFound.code(),
		"a valid request fails on the catalog lookup, not on validation"
	);
}

/// Publish a gray 320x240 software-H.264 stream, decode it with `output`, and
/// return the first frame's dimensions and byte size.
///
/// Mirrors [`video_raw_publish_consume`]: the rendition only exists once a
/// keyframe has been encoded, so publish before subscribing, then keep feeding
/// the encoder so the subscriber has frames whatever boundary it landed on.
fn decode_first_frame(output: &moq_video_decoder_output) -> (u32, u32, usize) {
	let origin = id(moq_origin_create());
	let path = b"video-raw-output-test";
	let broadcast = publish_broadcast(origin, path);

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let encode_output = moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate: 0,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let producer =
		id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &encode_output, std::ptr::null()) });

	let rgba = gray_rgba(320, 240);
	let publish = |index: u64| {
		let frame = moq_video_encoder_frame {
			timestamp: micros(index * 33_333),
			data: rgba.as_ptr(),
			data_size: rgba.len(),
		};
		assert_eq!(unsafe { moq_encode_video_frame(producer, &frame) }, 0);
	};

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	let frame_cb = Callback::new();
	let consumer = id(unsafe { moq_decode_video(catalog_id, 0, output, Some(channel_callback), frame_cb.ptr) });
	wait_video_viewer(producer);
	assert_eq!(moq_encode_video_cut(producer), 0);
	for i in 0..20u64 {
		publish(i);
	}

	let frame_id = id(frame_cb.recv());
	let frame = video_frame(frame_id);
	let result = (frame.width, frame.height, frame.data_size);

	assert_eq!(moq_decode_video_read_free(frame_id), 0);
	assert_eq!(moq_decode_video_cancel(consumer), 0);
	loop {
		let code = frame_cb.recv();
		if code > 0 {
			assert_eq!(moq_decode_video_read_free(id(code)), 0);
		} else {
			assert_eq!(code, 0, "raw video close delivers terminal 0");
			break;
		}
	}

	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_catalog_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_encode_video_finish(producer), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
	result
}

/// A requested RGBA frame decodes to tightly-packed RGBA at the native size.
#[test]
fn video_raw_decode_rgba() {
	let output = moq_video_decoder_output {
		delay: moq_delay {
			max_us: 10_000_000,
			..moq_delay::default()
		},
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 0,
		height: 0,
		start: 0,
		..Default::default()
	};
	assert_eq!(decode_first_frame(&output), (320, 240, 320 * 240 * 4));
}

/// A requested size decodes to exactly that size, even though the software
/// backend has no scaler and ignores the hint.
#[test]
fn video_raw_decode_resize() {
	let output = moq_video_decoder_output {
		delay: moq_delay {
			max_us: 10_000_000,
			..moq_delay::default()
		},
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 160,
		height: 120,
		start: 0,
		..Default::default()
	};
	assert_eq!(decode_first_frame(&output), (160, 120, 160 * 120 * 3 / 2));
}

/// Regression: a producer handle is just an integer, so a C caller may drive it
/// from any thread, and each call runs on the thread that made it. Holding a bare
/// `Encoder` was therefore unsound on Windows, where the codec's COM apartment is
/// per-thread: it was opened on the publishing thread and closed on whichever
/// thread called finish. The confinement itself is asserted in moq-video
/// (`encode::sink`); this pins that the C surface supports the usage, including
/// the drain on finish.
#[test]
fn video_raw_publish_from_many_threads() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"video-raw-threads-test");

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
		// An explicit ceiling so the retunes below stay under the rate the encoder
		// opened at, which openh264 requires.
		bitrate: 1_000_000,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let producer = id(unsafe { moq_encode_video(broadcast, std::ptr::null(), 0, &input, &output, std::ptr::null()) });

	let consume = request_broadcast(origin, b"video-raw-threads-test");
	let (_reader, frames) = subscribe_named_track(consume, b"0.avc3");
	wait_video_viewer(producer);

	// A fresh caller thread per frame, never the one that published.
	let rgba = std::sync::Arc::new(gray_rgba(320, 240));
	for i in 0..8u64 {
		let rgba = rgba.clone();
		std::thread::spawn(move || {
			if i == 0 {
				assert_eq!(moq_encode_video_cut(producer), 0);
			}
			let frame = moq_video_encoder_frame {
				timestamp: micros(i * 33_333),
				data: rgba.as_ptr(),
				data_size: rgba.len(),
			};
			assert_eq!(unsafe { moq_encode_video_frame(producer, &frame) }, 0);
			assert_eq!(moq_encode_video_bitrate(producer, 900_000 - i), 0);
		})
		.join()
		.unwrap();
	}

	// ...and finished, so the encoder is drained and dropped, from yet another.
	std::thread::spawn(move || assert_eq!(moq_encode_video_finish(producer), 0))
		.join()
		.unwrap();

	// The group end times the last picture without adding a ninth frame.
	for _ in 0..8 {
		assert_eq!(moq_consume_track_read_free(id(frames.recv())), 0);
	}
	assert_eq!(frames.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Publish one mid-gray frame to a raw video producer, returning the status code.
fn publish_gray(producer: u32, rgba: &[u8]) -> i32 {
	let frame = moq_video_encoder_frame {
		timestamp: micros(0),
		data: rgba.as_ptr(),
		data_size: rgba.len(),
	};
	unsafe { moq_encode_video_frame(producer, &frame) }
}

/// Regression: an encode is a round trip to the codec thread, and a wedged codec
/// never comes back from it. It used to run under both of libmoq's process-wide
/// locks, the `State` mutex and one wrapping the runtime handle, so a single
/// stalled producer parked every unrelated call in the process behind it: another
/// broadcast's publish, a consumer's frame free, a session close.
///
/// Stalling the codec itself would take a test-only backend, so this holds the
/// per-producer lock an in-flight encode holds instead. From every other caller's
/// point of view that is the same wait.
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

/// Closing a broadcast whose encoder is mid-encode waits for that encode without holding the
/// global lock, so unrelated calls go on meanwhile.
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

/// A raw video producer rejects a buffer that isn't one picture at the
/// configured resolution, rather than reinterpreting it.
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

/// Bad discriminants and pointers are rejected at the boundary rather than
/// reaching moq-video.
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

/// End-to-end native decode: publish real H.264 (encoded by moq-video) and
/// consume it through `moq_decode_video`, asserting decoded I420 frames.
#[test]
fn video_raw_decode() {
	// Encode a few gray frames to Annex-B (avc3, SPS/PPS inline on the keyframe).
	let mut config = moq_video::encode::Config::new(320, 240, moq_video::FrameRate::new(30, 1).unwrap());
	config.backend = moq_video::encode::Backend::Software;
	let mut encoder = moq_video::encode::Encoder::new(&config).expect("openh264 encoder");
	let gray = vec![0x80u8; 320 * 240 * 4];
	let mut frames: Vec<moq_video::encode::Encoded> = Vec::new();
	for i in 0..5u64 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		let surface = moq_video::Surface::rgba(&gray, moq_video::Size::new(320, 240)).unwrap();
		let frame = moq_video::Frame::new(moq_net::Timestamp::from_micros(i * 33_333).unwrap(), surface);
		encoder.encode(&frame).unwrap();
		while let Some(encoded) = encoder.receive().unwrap() {
			frames.push(encoded);
		}
	}
	encoder.flush().unwrap();
	while let Some(encoded) = encoder.receive().unwrap() {
		frames.push(encoded);
	}
	assert!(!frames.is_empty(), "encoder produced no frames");

	let origin = id(moq_origin_create());
	let path = b"video-raw-test";
	let broadcast = publish_broadcast(origin, path);

	// The init's SPS/PPS only seed catalog metadata; avc3 frames carry their own
	// inline parameter sets, so the decoder reads the true 320x240 from the wire.
	let init = h264_init();
	let format = moq_video_format::MOQ_VIDEO_FORMAT_H264;
	let media = id(publish_video(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	// Subscribe + decode before publishing frames so the keyframe group is delivered.
	let output = moq_video_decoder_output {
		delay: moq_delay {
			max_us: 10_000_000,
			..moq_delay::default()
		},
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_I420 as u32,
		width: 0,
		height: 0,
		start: 0,
		..Default::default()
	};
	let frame_cb = Callback::new();
	let consumer = id(unsafe { moq_decode_video(catalog_id, 0, &output, Some(channel_callback), frame_cb.ptr) });

	for (i, frame) in frames.iter().enumerate() {
		assert_eq!(
			unsafe {
				moq_publish_media_frame(
					media,
					frame.payload.as_ptr(),
					frame.payload.len(),
					micros((i as u64) * 33_000),
				)
			},
			0
		);
	}

	// First decoded frame: packed I420 at the encoder resolution.
	let frame_id = id(frame_cb.recv());
	let frame = video_frame(frame_id);
	assert_eq!(frame.width, 320);
	assert_eq!(frame.height, 240);
	assert_eq!(frame.data_size, 320 * 240 * 3 / 2, "tightly-packed I420");
	assert!(!frame.data.is_null());

	assert_eq!(moq_decode_video_read_free(frame_id), 0);
	assert_eq!(moq_decode_video_cancel(consumer), 0);

	// Drain any other decoded reads already queued, then expect the terminal 0.
	loop {
		let code = frame_cb.recv();
		if code > 0 {
			assert_eq!(moq_decode_video_read_free(id(code)), 0);
		} else {
			assert_eq!(code, 0, "raw video close delivers terminal 0");
			break;
		}
	}
	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	// The publisher may emit more than one catalog snapshot (e.g. as the track's
	// stats settle), so drain any extra snapshots before the terminal.
	loop {
		let code = catalog_cb.recv();
		if code > 0 {
			assert_eq!(moq_consume_catalog_free(id(code)), 0);
		} else {
			assert_eq!(code, 0, "catalog close delivers terminal 0");
			break;
		}
	}
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn multiple_frames_ordering() {
	let origin = id(moq_origin_create());
	let path = b"ordering-test";
	let broadcast = publish_broadcast(origin, path);

	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media = id(publish_audio(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog_id = id(catalog_cb.recv());

	let frame_cb = Callback::new();
	let track = id(unsafe { moq_consume_audio(catalog_id, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });

	let timestamps: [u64; 5] = [0, 20_000, 40_000, 60_000, 80_000];
	for (i, &ts) in timestamps.iter().enumerate() {
		let payload = format!("frame-{i}");
		assert_eq!(
			unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(ts)) },
			0
		);
	}

	for (i, &expected_ts) in timestamps.iter().enumerate() {
		let frame_id = id(frame_cb.recv());
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: std::ptr::null(),
			keyframe: false,
		};
		assert_eq!(unsafe { encoded_frame(frame_id, &mut frame) }, 0);
		assert_eq!(
			read_timestamp(frame.timestamp),
			micros(expected_ts),
			"frame {i} has wrong timestamp"
		);

		let received = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) };
		let expected = format!("frame-{i}");
		assert_eq!(received, expected.as_bytes(), "frame {i} has wrong payload");

		assert_eq!(moq_consume_read_free(frame_id), 0);
	}

	assert_eq!(moq_consume_audio_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0, "audio close delivers terminal 0");
	assert_eq!(moq_consume_catalog_free(catalog_id), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(
		catalog_cb.recv_catalog_terminal(),
		0,
		"catalog close delivers terminal 0"
	);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn catalog_update_on_new_track() {
	let origin = id(moq_origin_create());
	let path = b"catalog-update";
	let broadcast = publish_broadcast(origin, path);

	let init = opus_head();
	let format = moq_audio_format::MOQ_AUDIO_FORMAT_OPUS;
	let media1 = id(publish_audio(broadcast, format, &init, None));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	let catalog_task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });

	let catalog_id1 = id(catalog_cb.recv());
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
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id1, 0, &mut audio_cfg) }, 0);
	assert!(unsafe { moq_consume_audio_config(catalog_id1, 1, &mut audio_cfg) } < 0);

	let media2 = id(publish_audio(broadcast, format, &init, None));

	let catalog_id2 = id(catalog_cb.recv());

	assert_eq!(unsafe { moq_consume_audio_config(catalog_id2, 0, &mut audio_cfg) }, 0);
	assert_eq!(unsafe { moq_consume_audio_config(catalog_id2, 1, &mut audio_cfg) }, 0);

	assert_eq!(moq_consume_catalog_free(catalog_id1), 0);
	assert_eq!(moq_consume_catalog_free(catalog_id2), 0);
	assert_eq!(moq_consume_catalog_cancel(catalog_task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0, "catalog close delivers terminal 0");
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(media1), 0);
	assert_eq!(moq_publish_media_finish(media2), 0);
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

/// A failing first dial reaches `on_state` as the terminal snapshot, naming its failure.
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
	// The terminal snapshot already released the handle.
	assert!(moq_session_close(session) < 0);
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

/// The caller's product tokens go ahead of the library's, and a malformed list fails the dial.
#[test]
fn implementation_prefixes_the_library() {
	let core = format!("libmoq/{} {}", env!("CARGO_PKG_VERSION"), moq_net::IMPLEMENTATION);
	assert_eq!(parsed(&client_config()).connect.implementation, Some(core.clone()));

	let mut config = client_config();
	let prefix = "moq-obs/0.7.0";
	config.implementation = prefix.as_ptr() as *const c_char;
	config.implementation_len = prefix.len();
	assert_eq!(parsed(&config).connect.implementation, Some(format!("{prefix} {core}")));

	let bad = "moq-obs/0.7.0 ";
	config.implementation = bad.as_ptr() as *const c_char;
	config.implementation_len = bad.len();
	assert!(unsafe { crate::parse_client(Some(&config)) }.is_err());
}

/// Configured tokens reach the dial in order, and an empty one fails it.
#[test]
fn tokens_reach_the_dial() {
	assert!(parsed(&client_config()).tokens.is_empty());

	let mut config = client_config();
	let tokens = [moq_str("a"), moq_str("b")];
	config.tokens = tokens.as_ptr();
	config.tokens_len = tokens.len();
	let parsed = parsed(&config).tokens;
	assert_eq!(
		parsed.iter().map(|token| token.as_str()).collect::<Vec<_>>(),
		["a", "b"]
	);

	let empty = [moq_str("a"), moq_str("")];
	config.tokens = empty.as_ptr();
	config.tokens_len = empty.len();
	assert!(unsafe { crate::parse_client(Some(&config)) }.is_err());
}

/// The whole point of the `has_*` flags: a caller who zeroes the struct and sets
/// nothing must land on the defaults, not on zero. The backoff and the WebSocket
/// fallback are the ones with non-zero defaults, so they are what would break.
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

/// `moq_subscription_defaults` and a zeroed struct both read back as one range with no start
/// under the default delay, which places it as moq-net's default, and the flags reach the stated
/// minimum and the unlimited max.
#[test]
#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
fn subscription_defaults_are_moq_net_defaults() {
	let expected = (
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]),
		moq_mux::container::Delay::default(),
	);
	let defaults = unsafe { crate::api::parse_subscription(&moq_subscription_defaults()) }.unwrap();
	assert_eq!(defaults, expected);
	assert_eq!(
		defaults.1.subscription(defaults.0),
		moq_net::track::Subscription::default()
	);

	let mut zeroed: moq_subscription = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { crate::api::parse_subscription(&zeroed) }.unwrap(), expected);

	zeroed.delay = moq_delay {
		min_us: 5,
		max_us: 5,
		max_unlimited: true,
		min_stated: false,
	};
	let (_, flagged) = unsafe { crate::api::parse_subscription(&zeroed) }.unwrap();
	assert_eq!(flagged, moq_mux::container::Delay { min: None, max: None });

	zeroed.delay.min_stated = true;
	let (_, stated) = unsafe { crate::api::parse_subscription(&zeroed) }.unwrap();
	assert_eq!(stated.min, Some(Duration::from_micros(5)));
}

/// `moq_client_defaults` has to agree with what a zeroed struct actually dials,
/// or a settings UI shows numbers the library won't use. Pinned against the
/// config each value comes from, so retuning a default without following through
/// to C fails right here.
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

/// A zero PING interval with its flag set derives it, as moq-tokio's unset one does, and a
/// zero idle timeout turns it off, as moq-tokio's `none` does: moq-tokio refuses either zero.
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

/// The backoff's `max` and `timeout` each read absent as the default, off as no bound, and
/// zero as zero, resolving to what moq-tokio's flags `none` and `0s` do.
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

/// Every QUIC and backoff knob lands where it should. A new one is a new field on
/// the end of the struct, which a zeroed caller never notices.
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

/// A dial with a qlog directory starts, since every build captures qlog.
#[test]
fn dial_accepts_a_qlog_directory() {
	// A real directory: the dial creates a trace file inside it, so a path that doesn't
	// exist would fail for that reason instead. The pid keeps concurrent test binaries
	// out of each other's way.
	let dir = std::env::temp_dir().join(format!("moq-qlog-test-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("create the qlog directory");
	let path = dir.to_str().expect("temp dir is UTF-8").to_string();

	let mut config = client_config();
	config.quic_qlog = path.as_ptr() as *const c_char;
	config.quic_qlog_len = path.len();

	assert!(unsafe { crate::parse_client(Some(&config)) }.is_ok());

	let ret = dial(Some(&config));
	assert!(ret > 0, "the dial must start: {ret}");
	moq_session_close(id(ret));

	std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn versions_lists_the_offered_set() {
	let count = unsafe { moq_versions(std::ptr::null_mut(), 0) };
	assert!(count > 0, "expected at least one offered version, got {count}");

	let mut names = vec![
		moq_string {
			data: std::ptr::null(),
			len: 0
		};
		count as usize
	];
	assert_eq!(unsafe { moq_versions(names.as_mut_ptr(), names.len()) }, count);

	for name in &names {
		let name = unsafe { ffi::parse_str(name.data, name.len) }.expect("version name is UTF-8");
		// Every listed name must be one a dial accepts, or the menu it builds is a lie.
		let one = [moq_str(name)];
		let mut config = client_config();
		config.versions = one.as_ptr();
		config.versions_len = one.len();
		assert!(
			unsafe { crate::parse_client(Some(&config)) }.is_ok(),
			"listed version {name} must be settable"
		);
	}
}

#[test]
fn dial_applies_the_config() {
	let versions = [moq_str("moq-lite-05")];
	let mut config = client_config();
	config.versions = versions.as_ptr();
	config.versions_len = versions.len();
	config.connect_timeout_us = 100_000;
	config.has_connect_timeout = true;

	let cb = States::new();
	let url = b"moqt://localhost:1";
	let session = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			&config,
			0,
			0,
			Some(state_callback),
			cb.ptr,
		)
	});

	assert_eq!(moq_session_close(session), 0);
	cb.recv_terminal();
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

/// Wait for `reservation`'s grant to reach `bps`, since a subscription reaches the
/// allocator asynchronously and an unwatched track already reads a would-be share.
fn wait_rate(reservation: u32, bps: u64) {
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	loop {
		let last = rate(reservation);
		if last == Some(bps) {
			return;
		}
		assert!(
			kio::clock::now() < deadline,
			"timed out waiting for a {bps} bps rate, last {last:?}"
		);
		#[expect(
			clippy::disallowed_methods,
			reason = "the test thread has no runtime; it polls the C API's runtime between real retries"
		)]
		std::thread::sleep(Duration::from_millis(10));
	}
}

fn publish_named_track(broadcast: u32, name: &[u8]) -> u32 {
	id(unsafe { moq_publish_track(broadcast, name.as_ptr() as *const c_char, name.len(), &MICRO_TRACK) })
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

/// Two reservations on one allocator split a 3 Mbps estimate to at most 3 Mbps.
#[test]
fn bandwidth_reservations_split_the_estimate() {
	let (bandwidth, estimate) = test_allocator();
	let origin = id(moq_origin_create());
	let path = b"bandwidth-split";
	let broadcast = publish_broadcast(origin, path);
	let consume = request_broadcast(origin, path);

	let first_track = publish_named_track(broadcast, b"a");
	let second_track = publish_named_track(broadcast, b"b");
	let (first_sub, first_cb) = subscribe_named_track(consume, b"a");
	let (second_sub, second_cb) = subscribe_named_track(consume, b"b");

	let first = id(moq_allocator_reserve(bandwidth, first_track, 4_000_000));
	let second = id(moq_allocator_reserve(bandwidth, second_track, 2_000_000));
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();

	wait_rate(first, 1_500_000);
	wait_rate(second, 1_500_000);
	let a = rate(first).expect("first rate");
	let b = rate(second).expect("second rate");
	assert!(a + b <= 3_000_000, "{a} + {b} oversubscribed");
	assert_eq!(a, 1_500_000);
	assert_eq!(b, 1_500_000);

	assert_eq!(moq_reservation_close(first), 0);
	assert_eq!(rate(second), Some(2_000_000));

	assert_eq!(moq_reservation_close(second), 0);
	assert_eq!(moq_allocator_close(bandwidth), 0);
	assert_eq!(moq_consume_track_cancel(first_sub), 0);
	assert_eq!(moq_consume_track_cancel(second_sub), 0);
	let _ = first_cb.recv_terminal();
	let _ = second_cb.recv_terminal();
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Two viewers split a 3 Mbps receive estimate max-min fair by ceiling, and closing
/// one hands its share back.
#[test]
fn viewers_split_the_receive_estimate() {
	let estimate = moq_net::bandwidth::Producer::new();
	let viewers = {
		let mut state = State::lock();
		let viewers = moq_net::bandwidth::Viewers::new(estimate.weak());
		id(i32::from(state.bandwidth.insert_viewers(viewers).unwrap()))
	};
	let viewer_rate = |viewer: u32| {
		let mut bps = 0;
		let mut present = false;
		assert_eq!(unsafe { moq_viewer_rate(viewer, &mut bps, &mut present) }, 0);
		present.then_some(bps)
	};

	let first = id(moq_viewers_watch(viewers, 4_000_000));
	let second = id(moq_viewers_watch(viewers, 1_000_000));
	assert_eq!(viewer_rate(first), None);

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(viewer_rate(first), Some(2_000_000));
	assert_eq!(viewer_rate(second), Some(1_000_000));

	assert_eq!(moq_viewer_update(second, 4_000_000), 0);
	assert_eq!(viewer_rate(first), Some(1_500_000));
	assert_eq!(moq_viewers_set_target(viewers, 0, true), 0);
	assert_eq!(moq_viewers_set_target(viewers, 0, false), 0);

	// Past what a PROBE target carries: refused, and nothing changes.
	let max = moq_net::bandwidth::Viewers::MAX_TARGET.as_bps();
	assert_eq!(moq_viewers_watch(viewers, max), crate::MOQ_ERROR_OUT_OF_RANGE);
	assert_eq!(moq_viewer_update(second, max), crate::MOQ_ERROR_OUT_OF_RANGE);
	assert_eq!(
		moq_viewers_set_target(viewers, max + 1, true),
		crate::MOQ_ERROR_OUT_OF_RANGE
	);
	assert_eq!(viewer_rate(first), Some(1_500_000));

	assert_eq!(moq_viewer_close(second), 0);
	assert_eq!(viewer_rate(first), Some(3_000_000));
	assert_eq!(moq_viewer_close(first), 0);
	assert!(moq_viewer_close(first) < 0);
	assert_eq!(moq_viewers_close(viewers), 0);
}

/// Two allocator handles share one registry.
#[test]
fn bandwidth_handles_share_the_registry() {
	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	let allocator = moq_net::bandwidth::Allocator::new(estimate.consume());
	let (first, second) = {
		let mut state = State::lock();
		let first = id(i32::from(state.bandwidth.insert(allocator.clone()).unwrap()));
		let second = id(i32::from(state.bandwidth.insert(allocator).unwrap()));
		(first, second)
	};

	let origin = id(moq_origin_create());
	let path = b"bandwidth-shared";
	let broadcast = publish_broadcast(origin, path);
	let consume = request_broadcast(origin, path);
	let first_track = publish_named_track(broadcast, b"a");
	let second_track = publish_named_track(broadcast, b"b");
	let (first_sub, first_cb) = subscribe_named_track(consume, b"a");
	let (second_sub, second_cb) = subscribe_named_track(consume, b"b");

	let reserved = id(moq_allocator_reserve(first, first_track, 4_000_000));
	wait_rate(reserved, 3_000_000);
	let other = id(moq_allocator_reserve(second, second_track, 4_000_000));
	wait_rate(other, 1_500_000);
	wait_rate(reserved, 1_500_000);

	assert_eq!(moq_reservation_close(reserved), 0);
	assert_eq!(moq_reservation_close(other), 0);
	assert_eq!(moq_allocator_close(first), 0);
	assert_eq!(moq_allocator_close(second), 0);
	assert_eq!(moq_consume_track_cancel(first_sub), 0);
	assert_eq!(moq_consume_track_cancel(second_sub), 0);
	let _ = first_cb.recv_terminal();
	let _ = second_cb.recv_terminal();
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// `moq_encode_video_bitrate` is the manual ceiling: a later grant cannot exceed it.
#[test]
fn encode_video_bitrate_caps_the_reservation() {
	let (bandwidth, estimate) = test_allocator();
	let origin = id(moq_origin_create());
	let path = b"bitrate-cap";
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
	let producer = id(unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&input,
			&output,
			&moq_video_encode_options { bandwidth, lower: 0 },
		)
	});
	let reservation = id(moq_encode_video_reservation(producer));
	let (sub, cb) = subscribe_named_track(consume, b"0.avc3");

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	wait_rate(reservation, 4_000_000);

	assert_eq!(moq_encode_video_bitrate(producer, 1_000_000), 0);
	assert_eq!(rate(reservation), Some(1_000_000));

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(rate(reservation), Some(1_000_000));

	assert_eq!(moq_reservation_close(reservation), 0);
	assert_eq!(moq_consume_track_cancel(sub), 0);
	let _ = cb.recv_terminal();
	assert_eq!(moq_encode_video_finish(producer), 0);
	assert_eq!(moq_allocator_close(bandwidth), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Finishing an encoder releases its claim, whatever reservation handle the caller keeps.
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
	wait_rate(sibling, 0);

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

/// A simulcast rung needs a bandwidth allocator and a bitrate above its lower rendition's.
#[test]
fn encode_video_rung_needs_a_grant_and_a_band() {
	let (bandwidth, _estimate) = test_allocator();
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"rung");

	let input = moq_video_encoder_input {
		format: moq_video_pixel_format::MOQ_VIDEO_PIXEL_FORMAT_RGBA as u32,
		width: 320,
		height: 240,
		framerate: moq_video_frame_rate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = |bitrate| moq_video_encoder_output {
		codec: moq_video_codec::MOQ_VIDEO_CODEC_H264 as u32,
		bitrate,
		join_us: 0,
		backend: moq_video_encoder_backend::MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE as u32,
		encoder: std::ptr::null(),
		encoder_len: 0,
	};
	let options = |bandwidth, lower| moq_video_encode_options { bandwidth, lower };
	let low = id(unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&input,
			&output(500_000),
			&options(bandwidth, 0),
		)
	});
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&input,
				&output(2_000_000),
				&options(0, low),
			)
		} < 0
	);
	assert!(
		unsafe {
			moq_encode_video(
				broadcast,
				std::ptr::null(),
				0,
				&input,
				&output(400_000),
				&options(bandwidth, low),
			)
		} < 0
	);
	let high = id(unsafe {
		moq_encode_video(
			broadcast,
			std::ptr::null(),
			0,
			&input,
			&output(2_000_000),
			&options(bandwidth, low),
		)
	});

	assert_eq!(moq_encode_video_finish(high), 0);
	assert_eq!(moq_encode_video_finish(low), 0);
	assert_eq!(moq_allocator_close(bandwidth), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Listen on an ephemeral loopback port with a generated certificate.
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

/// A received route accumulates each session's cost across a relay and carries an identity.
///
/// The relay accepts both sessions, as a relay server does: a server asks its peer about
/// everything, while a client session asks only about what a local reader watches, which
/// a session forwarding the relay's origin downstream is not, and moq-lite-07 forwards
/// another session's broadcast only from a `proxy` origin.
#[test]
fn announce_route_crosses_a_relay_session() {
	crate::ffi::start_host_clock();
	let source = id(moq_origin_create());
	let relay = id(unsafe { moq_origin_create_with(&moq_origin_config { proxy: true }) });
	let sink = id(moq_origin_create());
	let server_cb = Callback::new();
	let (server, addr, fingerprint) = listen(&server_cb);
	let url = format!("https://{addr}/");

	let upstream_client_cb = States::new();
	let upstream_client = dial_pinned(&url, &fingerprint, source, 0, upstream_client_cb.ptr);
	let upstream_cb = States::new();
	let upstream = id(unsafe {
		moq_session_request_accept(id(server_cb.recv()), 0, relay, Some(state_callback), upstream_cb.ptr)
	});
	let downstream_client_cb = States::new();
	let downstream_client = dial_pinned(&url, &fingerprint, 0, sink, downstream_client_cb.ptr);
	let downstream_cb = States::new();
	let downstream = id(unsafe {
		moq_session_request_accept(id(server_cb.recv()), relay, 0, Some(state_callback), downstream_cb.ptr)
	});
	for cb in [&upstream_client_cb, &upstream_cb, &downstream_client_cb, &downstream_cb] {
		assert_eq!(cb.recv().phase, moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED);
	}

	let announced_cb = Callback::new();
	let task = id(unsafe { moq_origin_announced(sink, std::ptr::null(), Some(channel_callback), announced_cb.ptr) });
	let (route, broadcast) = create_route(
		source,
		b"relayed",
		Some(&moq_route_options {
			cost: 7,
			..Default::default()
		}),
	);
	let (announced, info) = announced_cb.recv_route();
	assert_eq!(info.kind, moq_announce_kind::MOQ_ANNOUNCE_KIND_PRESENT);
	assert_eq!(
		borrowed_string(info.prefix, info.prefix_len).as_deref(),
		Some("relayed")
	);
	assert_eq!(info.route.cost, 9, "each session adds its default cost of one");
	assert!(route_identity(&info.route).is_some(), "every route carries an identity");
	assert_eq!(moq_origin_announced_free(announced), 0);

	assert_eq!(moq_origin_announced_cancel(task), 0);
	assert_eq!(announced_cb.recv_announce_terminal(), 0);
	// Each client's close ends its accepted session too.
	for (client, client_cb, accepted, accepted_cb) in [
		(downstream_client, &downstream_client_cb, downstream, &downstream_cb),
		(upstream_client, &upstream_client_cb, upstream, &upstream_cb),
	] {
		assert_eq!(moq_session_close(client), 0);
		client_cb.recv_terminal();
		accepted_cb.recv_terminal();
		// The terminal snapshot already released the handle.
		assert!(moq_session_close(accepted) < 0);
	}
	assert_eq!(moq_server_close(server), 0);
	assert_eq!(server_cb.recv_terminal(), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	for origin in [source, relay, sink] {
		assert_eq!(moq_origin_close(origin), 0);
	}
}

/// A route received over moq-lite 06 carries a session-minted identity, and only its handle,
/// not its text, pins a request or a follower to that stream.
#[test]
fn a_minted_identity_pins_request_and_follow() {
	crate::ffi::start_host_clock();
	let source = id(moq_origin_create());
	let sink = id(moq_origin_create());
	let server_cb = Callback::new();
	let (server, addr, fingerprint) = listen(&server_cb);
	let url = format!("https://{addr}/");

	let fingerprints = [moq_str(&fingerprint)];
	let versions = [moq_str("moq-lite-06")];
	let mut config = client_config();
	config.tls_fingerprints = fingerprints.as_ptr();
	config.tls_fingerprints_len = fingerprints.len();
	config.tls_host_name = "localhost".as_ptr() as *const c_char;
	config.tls_host_name_len = "localhost".len();
	config.versions = versions.as_ptr();
	config.versions_len = versions.len();
	let client_cb = States::new();
	let client = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			&config,
			source,
			0,
			Some(state_callback),
			client_cb.ptr,
		)
	});
	let session_cb = States::new();
	let session =
		id(unsafe { moq_session_request_accept(id(server_cb.recv()), 0, sink, Some(state_callback), session_cb.ptr) });
	for cb in [&client_cb, &session_cb] {
		assert_eq!(cb.recv().phase, moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED);
	}

	let announced_cb = Callback::new();
	let task = id(unsafe { moq_origin_announced(sink, std::ptr::null(), Some(channel_callback), announced_cb.ptr) });
	let (route, broadcast) = create_route(source, b"live", Some(&moq_route_options::default()));
	let (announced, info) = announced_cb.recv_route();
	let minted = info.route.identity;
	assert_eq!(moq_identity_minted(minted), 1, "lite-06 carries no identity");
	let named = parse_identity(&identity_text(minted));
	assert_eq!(moq_identity_minted(named), 0, "text always names an identity");
	assert_eq!(moq_identity_equal(minted, named), 0);
	assert_eq!(moq_identity_equal(minted, minted), 1);

	let path = b"live";
	let cb = Callback::new();
	let _task = id(unsafe {
		moq_origin_request(
			sink,
			path.as_ptr().cast(),
			path.len(),
			minted,
			Some(channel_callback),
			cb.ptr,
		)
	});
	assert_eq!(moq_consume_close(id(cb.recv())), 0);
	assert_eq!(cb.recv_terminal(), 0);

	let cb = Callback::new();
	let follow = id(unsafe {
		moq_origin_follow(
			sink,
			path.as_ptr().cast(),
			path.len(),
			minted,
			Some(follow_channel_callback),
			cb.ptr,
		)
	});
	assert_eq!(moq_consume_close(id(cb.recv())), 0);
	assert_eq!(moq_origin_follow_cancel(follow), 0);
	assert_eq!(cb.recv_terminal(), 0);

	let cb = Callback::new();
	let _task = id(unsafe {
		moq_origin_request(
			sink,
			path.as_ptr().cast(),
			path.len(),
			named,
			Some(channel_callback),
			cb.ptr,
		)
	});
	assert!(cb.recv() < 0, "the minted identity's text names another stream");

	assert_eq!(moq_identity_free(named), 0);
	assert_eq!(moq_origin_announced_free(announced), 0);
	assert_eq!(moq_origin_announced_cancel(task), 0);
	assert_eq!(announced_cb.recv_announce_terminal(), 0);
	assert_eq!(moq_session_close(client), 0);
	client_cb.recv_terminal();
	// Its peer gone, the accepted session ends too, which releases its handle.
	session_cb.recv_terminal();
	assert!(moq_session_close(session) < 0);
	assert_eq!(moq_server_close(server), 0);
	assert_eq!(server_cb.recv_terminal(), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	for origin in [source, sink] {
		assert_eq!(moq_origin_close(origin), 0);
	}
}

/// A group an on-demand track's dropped producer left open while a raw reader across a session
/// held it is that group's gap on moq-lite and moq-transport alike, so the reader reads on to
/// the next producer's group instead of ending the track.
#[test]
fn raw_track_reads_past_a_group_a_drop_left_open() {
	crate::ffi::start_host_clock();
	let info = || moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let at = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
	let payload = |frame_id: u32| {
		let mut frame = moq_frame {
			payload: std::ptr::null(),
			payload_size: 0,
			timestamp: std::ptr::null(),
			keyframe: false,
		};
		assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
		let payload = unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) }.to_vec();
		assert_eq!(moq_consume_track_read_free(frame_id), 0);
		payload
	};

	for version in ["moq-lite-06", "moq-transport-22"] {
		let source = id(moq_origin_create());
		let sink = id(moq_origin_create());
		// Announced before the session syncs discovery, so the request below finds it.
		let route = publish(source, "live", moq_net::origin::RouteOptions::default());
		let mut requests = route.broadcast().requests();
		let server_cb = Callback::new();
		let (server, addr, fingerprint) = listen(&server_cb);
		let url = format!("https://{addr}/");
		let fingerprints = [moq_str(&fingerprint)];
		let versions = [moq_str(version)];
		let mut config = client_config();
		config.tls_fingerprints = fingerprints.as_ptr();
		config.tls_fingerprints_len = fingerprints.len();
		config.tls_host_name = "localhost".as_ptr() as *const c_char;
		config.tls_host_name_len = "localhost".len();
		config.versions = versions.as_ptr();
		config.versions_len = versions.len();
		let client_cb = States::new();
		let client = id(unsafe {
			moq_session_connect(
				url.as_ptr() as *const c_char,
				url.len(),
				&config,
				source,
				0,
				Some(state_callback),
				client_cb.ptr,
			)
		});
		let session_cb = States::new();
		let session = id(unsafe {
			moq_session_request_accept(id(server_cb.recv()), 0, sink, Some(state_callback), session_cb.ptr)
		});
		for cb in [&client_cb, &session_cb] {
			assert_eq!(cb.recv().phase, moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED);
		}

		let consume = request_broadcast(sink, b"live");
		let frame_cb = Callback::new();
		// No budget of its own, so only the group's end tells the reader to move on.
		let mut subscription = moq_subscription_defaults();
		subscription.delay.max_unlimited = true;
		let reader = id(unsafe {
			moq_consume_track(
				consume,
				b"video".as_ptr() as *const c_char,
				b"video".len(),
				&subscription,
				Some(channel_callback),
				frame_cb.ptr,
			)
		});

		let first = crate::ffi::RUNTIME
			.block_on(requests.requested_track())
			.unwrap()
			.accept(info());
		let open = first.append_group(Frame::new(at(0), b"held".as_slice())).unwrap();
		assert_eq!(payload(id(frame_cb.recv())), b"held", "{version}");
		{
			let _runtime = crate::ffi::RUNTIME.enter();
			drop((first, open));
		}

		let next = crate::ffi::RUNTIME
			.block_on(requests.requested_track())
			.unwrap()
			.accept(info());
		let group = next.append_group(Frame::new(at(100), b"next".as_slice())).unwrap();
		group.finish().unwrap();
		let code = frame_cb.recv();
		assert!(code > 0, "{version}: the held group ended the track with {code}");
		assert_eq!(raw_gap(code as u32).0, 0..1, "{version}");
		// Lite-06 has no SUBSCRIBE_SKIP, so its publisher names the keys between the two groups
		// with a drop, which reads as superseded: a gap before the group above it.
		if version == "moq-lite-06" {
			let code = frame_cb.recv();
			assert!(code > 0, "{version}: the track ended after the gap with {code}");
			assert_eq!(raw_gap(code as u32).0, 1..100, "{version}");
		}
		let code = frame_cb.recv();
		assert!(code > 0, "{version}: the track ended after the gap with {code}");
		assert_eq!(payload(code as u32), b"next", "{version}");

		assert_eq!(moq_consume_track_cancel(reader), 0);
		assert_eq!(frame_cb.recv_terminal(), 0);
		assert_eq!(moq_consume_close(consume), 0);
		assert_eq!(moq_session_close(client), 0);
		client_cb.recv_terminal();
		session_cb.recv_terminal();
		assert!(moq_session_close(session) < 0);
		assert_eq!(moq_server_close(server), 0);
		assert_eq!(server_cb.recv_terminal(), 0);
		{
			let _runtime = crate::ffi::RUNTIME.enter();
			drop((next, requests, route));
		}
		for origin in [source, sink] {
			assert_eq!(moq_origin_close(origin), 0);
		}
	}
}

#[test]
fn server_accepts_a_session() {
	crate::ffi::start_host_clock();
	let served = id(moq_origin_create());
	let broadcast = publish_broadcast(served, b"demo");

	let server_cb = Callback::new();
	let (server, addr, fingerprint) = listen(&server_cb);

	let received = id(moq_origin_create());
	let client_cb = States::new();
	let client = dial_pinned(
		&format!("https://{addr}/room?jwt=abc"),
		&fingerprint,
		0,
		received,
		client_cb.ptr,
	);

	// The request carries the path and query the client dialed.
	let request = id(server_cb.recv());
	let mut path = moq_str("");
	assert_eq!(unsafe { moq_session_request_path(request, &mut path) }, 0);
	assert_eq!(borrowed_string(path.data, path.len).as_deref(), Some("/room"));
	let mut query = moq_str("");
	assert_eq!(unsafe { moq_session_request_query(request, &mut query) }, 0);
	assert_eq!(borrowed_string(query.data, query.len).as_deref(), Some("jwt=abc"));
	let mut implementation = moq_str("");
	assert_eq!(
		unsafe { moq_session_request_peer_implementation(request, &mut implementation) },
		0
	);
	// The default lite-07 session carries the client's Implementation parameter.
	let implementation = borrowed_string(implementation.data, implementation.len).expect("implementation");
	assert!(implementation.starts_with("libmoq/"), "{implementation}");

	let session_cb = States::new();
	let session = id(unsafe { moq_session_request_accept(request, served, 0, Some(state_callback), session_cb.ptr) });
	assert!(
		unsafe { moq_session_request_path(request, &mut path) } < 0,
		"accept consumes the request"
	);

	// Both sides report the first (and, for the server, only) connect, with its protocol.
	for cb in [&session_cb, &client_cb] {
		let connected = cb.recv();
		assert_eq!(connected.phase, moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED);
		assert_eq!(connected.connects, 1);
		assert_eq!(connected.failure, 0);
		assert!(!connected.version.is_empty(), "a live session names its version");
	}

	let mut stats: moq_connection_stats = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { moq_session_stats(session, &mut stats) }, 0);
	let bandwidth = id(moq_session_allocator(session));
	assert_eq!(moq_allocator_close(bandwidth), 0);

	// The broadcast the server publishes reaches the client. A client only asks the
	// server about what it watches, so wait on the path rather than request it once.
	let path = b"demo";
	let announced_cb = Callback::new();
	let task = id(unsafe {
		moq_origin_follow(
			received,
			path.as_ptr() as *const c_char,
			path.len(),
			0,
			Some(follow_channel_callback),
			announced_cb.ptr,
		)
	});
	let consumed = id(announced_cb.recv());
	assert_eq!(moq_origin_follow_cancel(task), 0);
	assert_eq!(announced_cb.recv_terminal(), 0);
	// Prime the subscription, then queue a finished tail before closing the accepted
	// session. Its terminal callback must not report success after aborting the tail.
	let track = publish_named_track(broadcast, b"tail");
	let (consumer, frames) = subscribe_named_track(consumed, b"tail");
	let first = b"ready";
	assert_eq!(
		unsafe { moq_publish_track_frame(track, first.as_ptr(), first.len(), &micros(0)) },
		0
	);
	assert_eq!(moq_consume_track_read_free(id(frames.recv())), 0);
	let tail = vec![42; 64 * 1024];
	assert_eq!(
		unsafe { moq_publish_track_frame(track, tail.as_ptr(), tail.len(), &micros(1)) },
		0
	);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_session_close(session), 0);
	let frame_id = id(frames.recv());
	let mut frame: moq_frame = unsafe { std::mem::zeroed() };
	assert_eq!(unsafe { raw_frame(frame_id, &mut frame) }, 0);
	assert_eq!(
		unsafe { std::slice::from_raw_parts(frame.payload, frame.payload_size) },
		tail
	);
	assert_eq!(moq_consume_track_read_free(frame_id), 0);
	assert_eq!(frames.recv_terminal(), 0, "the tail ends cleanly");
	let terminal = session_cb.recv_terminal();
	assert_eq!((terminal.failure, terminal.connects), (0, 1));
	assert!(moq_consume_track_cancel(consumer) < 0, "the consumer ended");
	assert_eq!(moq_consume_close(consumed), 0);
	// The server answered the client's credential, so its close leaves the client redialing
	// rather than ended, and the handle is still there to close.
	assert_eq!(moq_session_close(client), 0);
	client_cb.recv_terminal();

	// Closing the server is terminal too, and releases the address.
	assert_eq!(moq_server_close(server), 0);
	assert_eq!(server_cb.recv_terminal(), 0);
	assert!(
		moq_server_close(server) < 0,
		"the server handle is gone after its terminal callback"
	);

	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(served), 0);
	assert_eq!(moq_origin_close(received), 0);
}

#[test]
fn server_rejects_a_session() {
	crate::ffi::start_host_clock();
	let server_cb = Callback::new();
	let (server, addr, fingerprint) = listen(&server_cb);

	let client_cb = States::new();
	let client = dial_pinned(&format!("https://{addr}/"), &fingerprint, 0, 0, client_cb.ptr);

	let request = id(server_cb.recv());
	let mut path = moq_str("x");
	assert_eq!(unsafe { moq_session_request_path(request, &mut path) }, 0);
	assert_eq!(path.len, 0, "the root is an empty path");
	let mut query = moq_str("x");
	assert_eq!(unsafe { moq_session_request_query(request, &mut query) }, 0);
	assert!(query.data.is_null(), "no query is NULL");

	assert_eq!(moq_session_request_reject(request, 403), 0);
	assert!(moq_session_request_free(request) < 0, "reject consumes the request");

	// The rejection closes a session the transport already established. Closed before the
	// server answered its credential, the session ends with the rejection rather than
	// redialing, as a refused first dial does.
	let terminal = client_cb.recv_terminal();
	let protocol = terminal.protocol.expect("the terminal snapshot names the rejection");
	assert_eq!(protocol.scope, moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32);
	assert_eq!(protocol.kind, moq_protocol_kind::MOQ_PROTOCOL_KIND_UNAUTHORIZED as u32);
	// The terminal snapshot already released the handle.
	assert!(moq_session_close(client) < 0);

	assert_eq!(moq_server_close(server), 0);
	assert_eq!(server_cb.recv_terminal(), 0);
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

/// `quic_keylog` reaches the listener, which refuses it without `SSLKEYLOGFILE` rather
/// than binding and logging nothing.
#[test]
fn server_keylog_requires_sslkeylogfile() {
	if !test_env::Env::without(&["SSLKEYLOGFILE"]).isolate() {
		return;
	}
	let bind = "127.0.0.1:0";
	let generate = [moq_str("localhost")];
	let mut config: moq_server_config = unsafe { std::mem::zeroed() };
	config.bind = bind.as_ptr() as *const c_char;
	config.bind_len = bind.len();
	config.tls_generate = generate.as_ptr();
	config.tls_generate_len = generate.len();
	config.quic_keylog = true;
	assert_eq!(
		unsafe { moq_server_listen(&config, Some(ignore_callback), std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_CONFIG
	);
	let msg = unsafe { std::ffi::CStr::from_ptr(moq_error()) }.to_str().unwrap();
	assert!(msg.contains("SSLKEYLOGFILE"), "{msg}");
}

/// The broadcast's current catalog, read on the publish side.
fn published_catalog(broadcast: u32) -> moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra> {
	let id = crate::Id::try_from(broadcast).expect("valid broadcast id");
	crate::State::lock()
		.publish
		.catalog_snapshot(id)
		.expect("broadcast exists")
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

/// Media and data stamped from the broadcast clock share one epoch, so a JSON track gives the
/// media no `delay`: a media frame trails no data write.
#[test]
fn a_shared_epoch_gives_media_no_delay() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"shared-epoch");
	let before: Vec<String> = published_catalog(broadcast).audio.renditions.keys().cloned().collect();
	let media = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));
	let name = (published_catalog(broadcast).audio.renditions.keys())
		.find(|name| !before.contains(name))
		.expect("rendition listed")
		.clone();
	let status = b"status";
	let json = id(unsafe {
		moq_publish_json_snapshot(
			broadcast,
			status.as_ptr() as *const c_char,
			status.len(),
			&moq_json_snapshot_config { deltas: true },
		)
	});

	let now = catalog_now(broadcast);
	let value = br#"{"live":true}"#;
	assert_eq!(
		unsafe { moq_publish_json_snapshot_update(json, value.as_ptr() as *const c_char, value.len(), &now) },
		0
	);
	let start = moq_net::Timestamp::try_from(now).unwrap().as_micros().unwrap() as u64;
	write_opus(media, start, 50, 100);

	let delay = audio_rendition(broadcast, &name).delay;
	assert!(delay.unwrap_or_default().is_zero(), "{delay:?}");

	assert_eq!(
		unsafe { moq_publish_catalog_now(broadcast, std::ptr::null_mut()) },
		MOQ_ERROR_INVALID_POINTER
	);
	assert_eq!(moq_publish_json_snapshot_finish(json), 0);
	assert_eq!(moq_publish_media_finish(media), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert!(
		unsafe { moq_publish_catalog_now(broadcast, &mut moq_timestamp::default()) } < 0,
		"a closed broadcast has no clock"
	);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn data_track_names_cannot_collide() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"data-collide");

	let name = b"state";
	let first = id(unsafe {
		moq_publish_json_snapshot(
			broadcast,
			name.as_ptr() as *const c_char,
			name.len(),
			&moq_json_snapshot_config { deltas: false },
		)
	});
	// A second data track under the same name is refused rather than silently replacing the
	// first entry.
	assert!(
		unsafe { moq_publish_json_stream(broadcast, name.as_ptr() as *const c_char, name.len()) } < 0,
		"a duplicate data track name should fail"
	);
	assert_eq!(
		published_catalog(broadcast)
			.json
			.tracks
			.get("state")
			.map(|e| e.mode.clone()),
		Some(hang::catalog::Mode::Snapshot),
		"the refused duplicate must leave the first entry in place"
	);

	// A NULL config is refused.
	let other = b"other";
	assert!(
		unsafe {
			moq_publish_json_snapshot(
				broadcast,
				other.as_ptr() as *const c_char,
				other.len(),
				std::ptr::null(),
			)
		} < 0
	);

	assert_eq!(moq_publish_json_snapshot_finish(first), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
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

/// An audio rendition as the publisher currently lists it.
fn audio_rendition(broadcast: u32, name: &str) -> hang::catalog::AudioConfig {
	published_catalog(broadcast).audio.renditions[name].clone()
}

/// Publish `count` 20 ms Opus packets of `size` bytes from `start_us`, one group each.
fn write_opus(media: u32, start_us: u64, count: u64, size: usize) {
	let mut payload = vec![0u8; size];
	// TOC config 1: one 20 ms SILK frame, matching the spacing.
	payload[0] = 1 << 3;
	for i in 0..count {
		let ts = start_us + i * 20_000;
		assert_eq!(
			unsafe { moq_publish_media_frame(media, payload.as_ptr(), payload.len(), micros(ts)) },
			0
		);
		assert_eq!(moq_publish_media_cut(media), 0);
	}
}

/// A supplied audio bitrate is published as given and never estimated: writes at a different rate
/// leave the rendition unchanged, and an unhinted track advertises none.
#[test]
fn audio_hint_is_authoritative() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"audio-hint");
	let init = opus_head();

	let free = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&init,
		None,
	));
	let before: Vec<String> = published_catalog(broadcast).audio.renditions.keys().cloned().collect();

	let config = moq_audio_init {
		format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
		init: init.as_ptr(),
		init_len: init.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_audio_hint {
			bitrate: 64_000,
			has_bitrate: true,
			..moq_audio_hint::default()
		},
	};
	let hinted = id(unsafe { moq_publish_audio(broadcast, &config) });
	let name = (published_catalog(broadcast).audio.renditions.keys())
		.find(|name| !before.contains(name))
		.expect("hinted rendition listed")
		.clone();

	assert_eq!(audio_rendition(broadcast, &name).bitrate, Some(64_000));

	// 1000-byte packets every 20 ms measure 400 kb/s.
	write_opus(free, 0, 75, 1000);
	write_opus(hinted, 0, 75, 1000);

	assert_eq!(
		audio_rendition(broadcast, &name).bitrate,
		Some(64_000),
		"a supplied bitrate is never re-estimated"
	);
	assert_eq!(
		audio_rendition(broadcast, &before[0]).bitrate,
		None,
		"writes never republish a measured bitrate"
	);

	assert_eq!(moq_publish_media_finish(hinted), 0);
	assert_eq!(moq_publish_media_finish(free), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// Hints reach a track published for a request, as for moq_publish_audio and moq_publish_video.
#[test]
fn track_request_media_carries_hints() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"dynamic-hints");
	let request_cb = Callback::new();
	let _dynamic = id(unsafe { moq_publish_requests(broadcast, Some(channel_callback), request_cb.ptr) });
	let consume = consume_local(broadcast);

	let audio_cb = Callback::new();
	let audio_consumer = consume_track(consume, b"audio", &audio_cb);
	let request = id(request_cb.recv());
	let opus = opus_head();
	let audio_config = moq_audio_init {
		format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
		init: opus.as_ptr(),
		init_len: opus.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_audio_hint {
			bitrate: 96_000,
			has_bitrate: true,
			join_us: 100_000,
			has_join: true,
		},
	};
	let audio = id(unsafe { moq_track_request_audio(request, &audio_config) });

	let video_cb = Callback::new();
	let video_consumer = consume_track(consume, b"video", &video_cb);
	let request = id(request_cb.recv());
	let h264 = h264_init();
	let video_config = moq_video_init {
		lower: 0,
		format: moq_video_format::MOQ_VIDEO_FORMAT_H264 as u32,
		init: h264.as_ptr(),
		init_len: h264.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_video_hint {
			bitrate: 2_000_000,
			has_bitrate: true,
			join_us: 3_000_000,
			has_join: true,
			..moq_video_hint::default()
		},
	};
	let video = id(unsafe { moq_track_request_video(request, &video_config) });

	let catalog = published_catalog(broadcast);
	let audio_rendition = catalog.audio.renditions.values().next().expect("audio listed");
	assert_eq!(audio_rendition.bitrate, Some(96_000));
	let video_rendition = catalog.video.renditions.values().next().expect("video listed");
	assert_eq!(video_rendition.bitrate, Some(2_000_000));

	assert_eq!(moq_consume_track_cancel(audio_consumer), 0);
	assert_eq!(audio_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_track_cancel(video_consumer), 0);
	assert_eq!(video_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_media_finish(audio), 0);
	assert_eq!(moq_publish_media_finish(video), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(request_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A hint flag set with a 0 value, or a join past what milliseconds hold for a
/// JavaScript reader, is an invalid config rather than a second encoding of "absent".
#[test]
fn invalid_hints_are_refused() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"invalid-hints");
	let opus = opus_head();
	let h264 = h264_init();
	let audio = |hint: moq_audio_hint| {
		let config = moq_audio_init {
			format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
			init: opus.as_ptr(),
			init_len: opus.len(),
			label: std::ptr::null(),
			label_len: 0,
			hint,
		};
		unsafe { moq_publish_audio(broadcast, &config) }
	};
	let video = |hint: moq_video_hint| {
		let config = moq_video_init {
			lower: 0,
			format: moq_video_format::MOQ_VIDEO_FORMAT_H264 as u32,
			init: h264.as_ptr(),
			init_len: h264.len(),
			label: std::ptr::null(),
			label_len: 0,
			hint,
		};
		unsafe { moq_publish_video(broadcast, &config) }
	};

	let invalid = MOQ_ERROR_INVALID_CONFIG;
	assert_eq!(
		audio(moq_audio_hint {
			has_bitrate: true,
			..moq_audio_hint::default()
		}),
		invalid,
		"bitrate 0"
	);
	assert_eq!(
		audio(moq_audio_hint {
			has_join: true,
			..moq_audio_hint::default()
		}),
		invalid,
		"audio join 0"
	);
	assert_eq!(
		audio(moq_audio_hint {
			join_us: u64::MAX,
			has_join: true,
			..moq_audio_hint::default()
		}),
		invalid,
		"audio join past milliseconds"
	);
	assert_eq!(
		video(moq_video_hint {
			has_join: true,
			..moq_video_hint::default()
		}),
		invalid,
		"video join 0"
	);
	assert_eq!(
		video(moq_video_hint {
			has_bitrate: true,
			..moq_video_hint::default()
		}),
		invalid,
		"video bitrate 0"
	);

	let catalog = published_catalog(broadcast);
	assert!(catalog.audio.renditions.is_empty(), "no audio published");
	assert!(catalog.video.renditions.is_empty(), "no video published");
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// A join hint is the track's join interval, declared once its first window closes,
/// rather than the shorter groups it measured.
#[test]
fn join_hint_declares_the_join_interval() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"group-duration");
	let init = opus_head();
	let config = moq_audio_init {
		format: moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32,
		init: init.as_ptr(),
		init_len: init.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_audio_hint {
			join_us: 500_000,
			has_join: true,
			..moq_audio_hint::default()
		},
	};
	let hinted = id(unsafe { moq_publish_audio(broadcast, &config) });

	// 100 ms groups of five 20 ms packets, for longer than the second a window lasts.
	let payload = [0u8; 100];
	for i in 0..60u64 {
		if i == 50 {
			assert_eq!(
				published_catalog(broadcast).sync.interval,
				None,
				"no window has closed yet"
			);
		}
		assert_eq!(
			unsafe { moq_publish_media_frame(hinted, payload.as_ptr(), payload.len(), micros(i * 20_000)) },
			0
		);
		if i % 5 == 4 {
			assert_eq!(moq_publish_media_cut(hinted), 0);
		}
	}
	assert_eq!(
		published_catalog(broadcast).sync.interval,
		Some(std::time::Duration::from_millis(500)),
		"the hint, not the 100 ms groups measured"
	);

	assert_eq!(moq_publish_media_finish(hinted), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn preencoded_rungs_and_rate_control() {
	let origin = id(moq_origin_create());
	let broadcast = publish_broadcast(origin, b"preencoded-rungs");
	let init = h264_init();
	let config = |lower| moq_video_init {
		format: moq_video_format::MOQ_VIDEO_FORMAT_H264 as u32,
		init: init.as_ptr(),
		init_len: init.len(),
		label: std::ptr::null(),
		label_len: 0,
		hint: moq_video_hint::default(),
		lower,
	};
	let low = id(unsafe { moq_publish_video(broadcast, &config(0)) });
	let high = id(unsafe { moq_publish_video(broadcast, &config(low)) });
	{
		let state = State::lock();
		assert_eq!(
			state
				.publish
				.media_video_priority(crate::ffi::parse_id(high).unwrap())
				.unwrap(),
			state
				.publish
				.media_video_priority(crate::ffi::parse_id(low).unwrap())
				.unwrap() - 1
		);
	}
	assert_eq!(moq_publish_media_set_enabled(high, false), 0);
	assert_eq!(
		published_catalog(broadcast)
			.video
			.renditions
			.values()
			.filter(|r| !r.enabled)
			.count(),
		1
	);
	assert_eq!(moq_publish_media_set_enabled(high, true), 0);
	assert!(
		published_catalog(broadcast)
			.video
			.renditions
			.values()
			.all(|r| r.enabled)
	);
	let (allocator, estimate) = test_allocator();
	let reservation = id(moq_allocator_reserve_media(allocator, high, 4_000_000));
	let control = id(moq_rate_control_create(
		reservation,
		moq_rate_policy {
			max_bps: 4_000_000,
			lower_bps: 2_000_000,
			has_lower: true,
		},
	));
	let mut target = moq_rate_target {
		enabled: false,
		bitrate_bps: 0,
		changed: true,
	};
	assert!(
		moq_rate_control_create(
			reservation,
			moq_rate_policy {
				max_bps: 0,
				lower_bps: 0,
				has_lower: false,
			},
		) < 0
	);
	assert_eq!(unsafe { moq_rate_control_target(control, &mut target) }, 0);
	assert!(target.enabled);
	assert_eq!(target.bitrate_bps, 4_000_000);
	assert!(!target.changed);
	assert_eq!(unsafe { moq_rate_control_update(control, &mut target) }, 0);
	assert!(!target.changed);
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(1_000_000)))
		.unwrap();
	assert_eq!(unsafe { moq_rate_control_update(control, &mut target) }, 0);
	assert!(target.changed);
	// Without a probing session a rung must stay on so its grant can recover.
	assert!(target.enabled);
	assert_eq!(target.bitrate_bps, 1_000_000);
	assert_eq!(unsafe { moq_rate_control_update(control, &mut target) }, 0);
	assert!(!target.changed);
	assert_eq!(moq_reservation_close(reservation), 0);
	assert_eq!(moq_rate_control_close(control), 0);
	assert_eq!(moq_allocator_close(allocator), 0);
	assert_eq!(moq_publish_media_finish(high), 0);
	assert!(unsafe { moq_publish_video(broadcast, &config(high)) } < 0);
	assert_eq!(moq_publish_media_finish(low), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

/// What a [`base_moqt_server`] saw happen to one request token.
#[derive(Debug, PartialEq)]
enum TokenSeen {
	/// The peer presented it, and it was granted in full.
	Presented(Vec<u8>),
	/// The peer withdrew it, or the last request naming it ended.
	Withdrawn(Vec<u8>),
}

/// Listen over TCP for one moq-transport `version` session as a base moq-transport peer,
/// declining the Solicit extension so only requests carry tokens, and consuming
/// the peer's broadcasts into the libmoq origin `sink`. Returns the address and what happens
/// to each non-empty token the session presents.
fn base_moqt_server(version: &str, sink: u32) -> (String, mpsc::Receiver<TokenSeen>) {
	let version: moq_net::Version = version.parse().unwrap();
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.version = vec![version];
	config.decline_solicit = true;
	let mut listener = crate::ffi::RUNTIME
		.block_on(async { config.init(Default::default()).unwrap().listen().await })
		.unwrap();
	let addr = listener.tcp_local_addr().unwrap().to_string();
	let sink = State::lock()
		.origin
		.get(crate::ffi::parse_id(sink).unwrap())
		.unwrap()
		.producer
		.clone();

	let (tx, rx) = mpsc::channel();
	crate::ffi::RUNTIME.spawn(async move {
		let mut request = listener.accept().await.unwrap();
		let mut requests = request.requests();
		let _session = request.with_subscriber(sink).ok().await.unwrap();
		// The connection credential's grant, held for the session.
		let mut held = Vec::new();
		while let Some(request) = requests.next().await {
			let token = request.token().to_vec();
			let issued = request.accept(moq_net::auth::Grant::all());
			if token.is_empty() {
				held.push(issued);
				continue;
			}
			if tx.send(TokenSeen::Presented(token.clone())).is_err() {
				break;
			}
			let tx = tx.clone();
			tokio::spawn(async move {
				issued.closed().await;
				let _ = tx.send(TokenSeen::Withdrawn(token));
			});
		}
	});
	(addr, rx)
}

/// Dial `addr` over `version`, publishing `source`, without waiting for SETUP. A session
/// not dialed `once` redials at once whenever it drops.
fn dial_tcp(addr: &str, version: &str, source: u32, once: bool) -> (u32, States) {
	let versions = [moq_str(version)];
	let mut config = client_config();
	config.versions = versions.as_ptr();
	config.versions_len = versions.len();
	config.once = once;
	config.backoff_initial_us = 1_000;
	config.has_backoff_initial = true;
	config.backoff_max_us = 1_000;
	config.has_backoff_max = true;
	let url = format!("tcp://{addr}/");
	let states = States::new();
	let client = id(unsafe {
		moq_session_connect(
			url.as_ptr() as *const c_char,
			url.len(),
			&config,
			source,
			0,
			Some(state_callback),
			states.ptr,
		)
	});
	(client, states)
}

/// Dial `addr` once over `version`, publishing `source`, and wait until connected.
fn dial_once(addr: &str, version: &str, source: u32) -> (u32, States) {
	let (client, states) = dial_tcp(addr, version, source, true);
	assert_eq!(
		states.recv().phase,
		moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED,
		"{version}"
	);
	(client, states)
}

/// Wait for `states` to report the session connected again.
fn recv_connected(states: &States) -> Seen {
	loop {
		let seen = states.recv();
		if seen.phase == moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED {
			return seen;
		}
	}
}

/// Mint a credential on `session` for `token`.
fn mint(session: u32, token: &[u8]) -> u32 {
	id(unsafe { moq_session_credential(session, token.as_ptr(), token.len()) })
}

/// Start waiting for the verdict on `credential`, delivered to the returned callback.
fn answering(credential: u32) -> ProtocolCallback {
	let cb = ProtocolCallback::new();
	assert_eq!(
		unsafe { moq_credential_answered(credential, Some(protocol_callback), cb.ptr) },
		0
	);
	cb
}

/// Mint a credential on `session` for `token`, waiting for the peer to accept it.
fn credential(session: u32, token: &[u8]) -> u32 {
	let credential = mint(session, token);
	assert_eq!(answering(credential).recv().0, 0);
	credential
}

/// A moq-lite server whose test answers every token: each `admit` accepts the next session,
/// ending the one before, and each non-empty token a session presents arrives on `tokens`.
struct AuthServer {
	addr: String,
	admit: tokio::sync::mpsc::UnboundedSender<()>,
	tokens: mpsc::Receiver<moq_net::auth::Request>,
}

impl AuthServer {
	/// Bind over TCP for `version`, starting the handshake on the first `admit`.
	fn new(version: &str) -> Self {
		let version: moq_net::Version = version.parse().unwrap();
		let mut config = moq_tokio::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.version = vec![version];
		let mut listener = crate::ffi::RUNTIME
			.block_on(async { config.init(Default::default()).unwrap().bind().await })
			.unwrap();
		let addr = listener.tcp_local_addr().unwrap().to_string();
		let (admit, mut admits) = tokio::sync::mpsc::unbounded_channel::<()>();
		let (tx, tokens) = mpsc::channel();
		crate::ffi::RUNTIME.spawn(async move {
			let mut live: Option<(moq_net::Session, tokio::task::JoinHandle<()>)> = None;
			while admits.recv().await.is_some() {
				if let Some((session, forward)) = live.take() {
					session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
					forward.abort();
				}
				let mut request = listener.accept().await.unwrap();
				let mut requests = request.requests();
				let session = request.ok().await.unwrap();
				let tx = tx.clone();
				let forward = tokio::spawn(async move {
					// The connection credential's grant, held for the session.
					let mut setup = Vec::new();
					while let Some(request) = requests.next().await {
						if request.token().is_empty() {
							setup.push(request.accept(moq_net::auth::Grant::all()));
						} else if tx.send(request).is_err() {
							break;
						}
					}
				});
				live = Some((session, forward));
			}
		});
		Self { addr, admit, tokens }
	}

	/// Accept the next session, ending the current one.
	fn admit(&self) {
		self.admit.send(()).unwrap();
	}

	/// The next token a session presented.
	fn token(&self) -> moq_net::auth::Request {
		self.tokens.recv_timeout(TIMEOUT).expect("no token presented")
	}

	/// Wait for `closed`: a token's `closed()`, once its presenter withdraws it.
	fn withdrawn(closed: impl std::future::Future<Output = moq_net::Error>) {
		crate::ffi::RUNTIME
			.block_on(async { kio::clock::timeout(TIMEOUT, closed).await })
			.expect("the token stayed presented");
	}
}

/// A route's credential rides its moq-transport PUBLISH_NAMESPACE to the peer's acceptor,
/// and swapping it renews the announcement on the same session, withdrawing the old token.
#[test]
fn a_route_credential_rides_and_renews_the_moq_transport_announce() {
	crate::ffi::start_host_clock();
	for version in ["moq-transport-18", "moq-transport-22"] {
		let sink = id(moq_origin_create());
		let (addr, seen) = base_moqt_server(version, sink);
		let source = id(moq_origin_create());
		let (client, states) = dial_once(&addr, version, source);

		let (route, broadcast) = create_route(source, b"room/x", Some(&hidden()));
		let first = credential(client, b"first");
		assert_eq!(moq_route_set_auth(route, first), 0);
		assert_eq!(moq_credential_free(first), 0, "the route keeps its own reference");
		assert_eq!(moq_route_announce(route), 0);
		assert_eq!(
			seen.recv_timeout(TIMEOUT).unwrap(),
			TokenSeen::Presented(b"first".to_vec()),
			"{version}"
		);

		let second = credential(client, b"second");
		assert_eq!(moq_route_set_auth(route, second), 0);
		assert_eq!(moq_credential_free(second), 0);
		assert_eq!(
			seen.recv_timeout(TIMEOUT).unwrap(),
			TokenSeen::Presented(b"second".to_vec()),
			"{version}"
		);
		assert_eq!(
			seen.recv_timeout(TIMEOUT).unwrap(),
			TokenSeen::Withdrawn(b"first".to_vec()),
			"{version}"
		);
		// The renewed announcement still routes the broadcast to the peer.
		assert_eq!(moq_consume_close(request_broadcast(sink, b"room/x")), 0);

		// The one connection the server accepts carried both tokens, so the session held.
		assert_eq!(moq_session_close(client), 0);
		states.recv_terminal();
		assert_eq!(moq_route_free(route), 0);
		assert_eq!(moq_publish_close(broadcast), 0);
		assert_eq!(moq_origin_close(source), 0);
		assert_eq!(moq_origin_close(sink), 0);
	}
}

/// A claim's credential rides its announcement too, and zero takes it off again.
#[test]
fn a_claim_credential_rides_the_moq_transport_announce() {
	crate::ffi::start_host_clock();
	let sink = id(moq_origin_create());
	let (addr, seen) = base_moqt_server("moq-transport-18", sink);
	let source = id(moq_origin_create());
	let (client, states) = dial_once(&addr, "moq-transport-18", source);

	let claim_cb = Callback::new();
	let options = hidden();
	let prefix = "room";
	let claim = id(unsafe {
		moq_origin_claim(
			source,
			prefix.as_ptr() as *const c_char,
			prefix.len(),
			&options,
			Some(channel_callback),
			claim_cb.ptr,
		)
	});
	let token = credential(client, b"claimed");
	assert_eq!(moq_claim_set_auth(claim, token), 0);
	assert_eq!(moq_claim_announce(claim), 0);
	assert_eq!(
		seen.recv_timeout(TIMEOUT).unwrap(),
		TokenSeen::Presented(b"claimed".to_vec())
	);

	assert_eq!(moq_claim_set_auth(claim, 0), 0);
	assert_eq!(moq_credential_free(token), 0);
	assert_eq!(
		moq_credential_free(token),
		MOQ_ERROR_NOT_FOUND,
		"a freed handle is gone"
	);
	assert_eq!(
		seen.recv_timeout(TIMEOUT).unwrap(),
		TokenSeen::Withdrawn(b"claimed".to_vec()),
		"zero announces under the session's scope"
	);

	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
	assert_eq!(moq_claim_free(claim), 0);
	assert_eq!(claim_cb.recv_terminal(), 0);
	assert_eq!(moq_origin_close(source), 0);
	assert_eq!(moq_origin_close(sink), 0);
}

/// An empty token mints no credential, and an unknown session none either.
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

/// On moq-lite 07 the peer's AUTH verdict answers a credential: a grant, or its refusal code.
#[test]
fn a_moq_lite_peer_answers_a_credential_over_auth() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-07");
	server.admit();
	let (client, states) = dial_once(&server.addr, "moq-lite-07", 0);

	let granted = mint(client, b"granted");
	let answer = answering(granted);
	let request = server.token();
	assert_eq!(request.token().as_ref(), b"granted");
	let _issued = request.accept(moq_net::auth::Grant::all());
	assert_eq!(answer.recv().0, 0);

	let refused = mint(client, b"refused");
	let answer = answering(refused);
	let request = server.token();
	assert_eq!(request.token().as_ref(), b"refused");
	request.reject(moq_net::SessionError::Unauthorized, "no");
	let (code, protocol) = answer.recv();
	assert!(code < 0, "a refusal is an error, got {code}");
	assert_eq!(
		protocol.map(|protocol| protocol.kind),
		Some(moq_protocol_kind::MOQ_PROTOCOL_KIND_UNAUTHORIZED as u32),
		"the refusal carries the peer's code"
	);
	// A credential already answered reports its verdict again at once.
	assert_eq!(answering(granted).recv().0, 0);

	assert_eq!(moq_credential_free(granted), 0);
	assert_eq!(moq_credential_free(refused), 0);
	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
}

/// moq-lite before 07 has no AUTH, and its requests carry no token, so nothing can.
#[test]
fn a_moq_lite_peer_without_auth_cannot_carry_a_credential() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-06");
	server.admit();
	let (client, states) = dial_once(&server.addr, "moq-lite-06", 0);

	let credential = mint(client, b"token");
	let (code, _) = answering(credential).recv();
	assert_eq!(code, MOQ_ERROR_UNSUPPORTED);

	assert_eq!(moq_credential_free(credential), 0);
	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
}

/// A dialed session presents its credentials again on every reconnect, with no new mint.
#[test]
fn a_credential_rides_every_reconnect() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-07");
	server.admit();
	let (client, states) = dial_tcp(&server.addr, "moq-lite-07", 0, false);
	recv_connected(&states);

	let credential = mint(client, b"kept");
	let answer = answering(credential);
	let first = server.token();
	assert_eq!(first.token().as_ref(), b"kept");
	let _first = first.accept(moq_net::auth::Grant::all());
	assert_eq!(answer.recv().0, 0);

	// The server ends the session the client saw connected, so accepted; the client redials
	// and presents the token again.
	server.admit();
	let again = server.token();
	assert_eq!(again.token().as_ref(), b"kept", "the reconnect presents it again");
	let again = again.accept(moq_net::auth::Grant::all());
	assert_eq!(recv_connected(&states).connects, 2);

	assert_eq!(moq_credential_free(credential), 0);
	AuthServer::withdrawn(again.closed());
	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
}

/// Freeing a credential still waiting for a session withdraws it before any peer sees it,
/// and ends its wait.
#[test]
fn freeing_a_credential_offline_cancels_it() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-07");
	// The server cannot finish the transport handshake before its first admit.
	let (client, states) = dial_tcp(&server.addr, "moq-lite-07", 0, true);

	let cancelled = mint(client, b"cancelled");
	// Keep the verdict task unpolled until the peer has seen the next token.
	let answer = ProtocolCallback::new();
	let callback = unsafe { ffi::OnStatus::new(answer.ptr, Some(protocol_callback)).unwrap() };
	let task = auth::answer_task(ffi::parse_id(cancelled).unwrap(), callback).unwrap();
	assert_eq!(moq_credential_free(cancelled), 0);

	server.admit();
	recv_connected(&states);
	let later = mint(client, b"later");
	assert_eq!(
		server.token().token().as_ref(),
		b"later",
		"the freed token never reached the peer"
	);
	ffi::RUNTIME.spawn(task);
	assert_eq!(answer.recv().0, MOQ_ERROR_MOQ, "freeing ends the wait");
	assert_eq!(moq_credential_free(later), 0);
	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
}

/// Freeing a credential the peer has not answered yet withdraws it from the peer and ends
/// its wait.
#[test]
fn freeing_a_credential_awaiting_auth_cancels_it() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-07");
	server.admit();
	let (client, states) = dial_once(&server.addr, "moq-lite-07", 0);

	let held = mint(client, b"held");
	let answer = answering(held);
	let request = server.token();
	assert_eq!(request.token().as_ref(), b"held");
	assert_eq!(moq_credential_free(held), 0);
	assert_eq!(answer.recv().0, MOQ_ERROR_MOQ, "freeing ends the wait");
	AuthServer::withdrawn(request.closed());

	assert_eq!(moq_session_close(client), 0);
	states.recv_terminal();
}

/// Closing a session ends the wait of a credential still waiting for it.
#[test]
fn a_pending_credential_ends_with_its_session() {
	crate::ffi::start_host_clock();
	let server = AuthServer::new("moq-lite-07");
	let (client, states) = dial_tcp(&server.addr, "moq-lite-07", 0, true);
	let credential = mint(client, b"pending");
	let answer = answering(credential);
	assert_eq!(moq_session_close(client), 0);
	let (code, _) = answer.recv();
	assert!(code < 0, "expected a negative code, got {code}");
	states.recv_terminal();
	assert_eq!(moq_credential_free(credential), 0);
}

/// The header declares every C enum, including those that cross the ABI as plain `uint32_t` and
/// so appear in no signature.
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
