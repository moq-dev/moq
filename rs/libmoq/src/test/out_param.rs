//! C out-parameters may point at uninitialized storage and must be checked before any write.

use std::mem::{MaybeUninit, align_of, size_of};

use super::*;

/// No valid `bool` or enum discriminant, so poisoned storage is only ever read as bytes.
const POISON: u8 = 0xff;

/// A handle nothing in these tests creates.
const UNKNOWN: u32 = 9999;

fn poisoned<T>() -> MaybeUninit<T> {
	let mut storage = MaybeUninit::<T>::uninit();
	// SAFETY: `storage` is writable for one value.
	unsafe { storage.as_mut_ptr().write_bytes(POISON, 1) };
	storage
}

/// Call an entrypoint on poisoned storage and return the value it filled in.
///
/// # Safety
/// `call` must initialize the whole value whenever it returns `expected`.
pub(super) unsafe fn filled<T>(expected: i32, call: impl FnOnce(*mut T) -> i32) -> T {
	let mut storage = poisoned::<T>();
	assert_eq!(call(storage.as_mut_ptr()), expected);
	// SAFETY: guaranteed by the caller.
	unsafe { storage.assume_init() }
}

/// The text a filled [moq_string] borrows.
pub(super) fn text(value: moq_string) -> String {
	borrowed_string(value.data, value.len).unwrap()
}

/// Assert an entrypoint refuses every unusable pointer, and writes nothing when the call itself
/// fails with `missing`.
fn refuses<T>(name: &str, missing: i32, call: impl Fn(*mut T) -> i32) {
	let invalid = Error::InvalidPointer.code();
	assert_ne!(missing, invalid);
	assert_eq!(call(std::ptr::null_mut()), invalid, "{name}: null");

	// Aligned, but one value ends past the address space.
	let wrapping = std::ptr::without_provenance_mut(usize::MAX - align_of::<T>() + 1);
	assert_eq!(call(wrapping), invalid, "{name}: wrapping");

	// Writable, so only the alignment is wrong. A byte-aligned value has no such pointer.
	// Poisoned in place, since moving a value need not carry its padding along.
	let mut storage = [const { MaybeUninit::<T>::uninit() }; 2];
	// SAFETY: `storage` is writable for two values.
	unsafe { storage.as_mut_ptr().write_bytes(POISON, 2) };
	if align_of::<T>() > 1 {
		let unaligned = storage.as_mut_ptr().cast::<u8>().wrapping_add(1).cast::<T>();
		assert_eq!(call(unaligned), invalid, "{name}: unaligned");
	}

	assert_eq!(call(storage.as_mut_ptr().cast()), missing, "{name}: missing");
	// SAFETY: every byte was initialized by the poison, and a failed call writes none.
	let bytes = unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), 2 * size_of::<T>()) };
	assert!(
		bytes.iter().all(|byte| *byte == POISON),
		"{name}: a failed call wrote the destination"
	);
}

/// The pointer is checked before the handle, so an unknown one reaches every entrypoint's check.
#[test]
fn unusable_pointers_are_refused() {
	let not_found = Error::NotFound.code();
	let catalog = Error::CatalogNotFound.code();
	let frame = Error::FrameNotFound.code();
	macro_rules! refuses {
		($($name:ident($($arg:expr),*) => $missing:expr;)*) => {
			// SAFETY: `refuses` passes either a pointer the call must refuse or writable storage.
			$(refuses(stringify!($name), $missing, |dst| unsafe { $name($($arg,)* dst) });)*
		};
	}
	refuses! {
		moq_server_addr(UNKNOWN) => not_found;
		moq_session_request_path(UNKNOWN) => not_found;
		moq_session_request_query(UNKNOWN) => not_found;
		moq_session_request_peer_implementation(UNKNOWN) => not_found;
		moq_broadcast_request_path(UNKNOWN) => not_found;
		moq_identity_text(UNKNOWN) => not_found;
		moq_track_request_name(UNKNOWN) => not_found;
		moq_group_request_start(UNKNOWN) => not_found;
		moq_group_request_priority(UNKNOWN) => not_found;
		moq_group_request_frame_start(UNKNOWN) => not_found;
		moq_publish_group_start(UNKNOWN) => Error::GroupNotFound.code();
		moq_consume_catalog_timestamp(UNKNOWN) => catalog;
		moq_consume_video_config(UNKNOWN, 0) => catalog;
		moq_consume_video_enabled(UNKNOWN, 0) => catalog;
		moq_consume_audio_enabled(UNKNOWN, 0) => catalog;
		moq_consume_catalog_section_at(UNKNOWN, 0) => catalog;
		moq_consume_catalog_section(UNKNOWN, std::ptr::null(), 0) => catalog;
		moq_consume_read(UNKNOWN) => frame;
		moq_consume_track_read(UNKNOWN) => frame;
		moq_consume_datagram(UNKNOWN) => frame;
		moq_consume_json_value(UNKNOWN) => frame;
		moq_audio_encoder_finish(UNKNOWN, std::ptr::null(), 0) => not_found;
		moq_datagram_request_name(UNKNOWN) => not_found;
		moq_consume_datagrams_info(UNKNOWN) => Error::TrackNotFound.code();
	}

	// The last error is a local one, which this refuses without recording anything over it.
	assert!(moq_origin_close(UNKNOWN) < 0);
	refuses! { moq_error_protocol() => not_found; }
	assert_eq!(
		last_error(),
		Error::OriginNotFound.to_string(),
		"a refused pointer replaced the error being inspected"
	);
}

fn last_error() -> String {
	// SAFETY: a call failed on this thread, so the message is a live C string.
	unsafe { std::ffi::CStr::from_ptr(moq_error()) }
		.to_str()
		.unwrap()
		.to_string()
}

#[test]
fn catalog_and_media_reads_fill_poisoned_storage() {
	let origin = id(moq_origin_create());
	let path = b"poisoned-catalog";
	let broadcast = publish_broadcast(origin, path);
	let (name, json) = ("app", r#"{"a":1}"#);
	assert_eq!(
		// SAFETY: both strings outlive the call.
		unsafe {
			moq_publish_catalog_section(
				broadcast,
				name.as_ptr().cast(),
				name.len(),
				json.as_ptr().cast(),
				json.len(),
			)
		},
		0
	);
	let audio = id(publish_audio(
		broadcast,
		moq_audio_format::MOQ_AUDIO_FORMAT_OPUS,
		&opus_head(),
		None,
	));
	let video = id(publish_video(
		broadcast,
		moq_video_format::MOQ_VIDEO_FORMAT_H264,
		&h264_init(),
		None,
	));

	let consume = request_broadcast(origin, path);
	let catalog_cb = Callback::new();
	// SAFETY: `catalog_cb` outlives its terminal callback.
	let task = id(unsafe { moq_consume_catalog(consume, 0, Some(channel_callback), catalog_cb.ptr) });
	let catalog = id(catalog_cb.recv());

	// SAFETY: each call fills its whole destination on success, and the snapshot is still held.
	unsafe {
		let timestamp: moq_timestamp = filled(0, |dst| moq_consume_catalog_timestamp(catalog, dst));
		assert!(timestamp.has_scale);
		let config: moq_video_config = filled(0, |dst| moq_consume_video_config(catalog, 0, dst));
		assert_eq!((config.coded_width, config.coded_height), (1280, 720));
		assert!(filled::<bool>(0, |dst| moq_consume_video_enabled(catalog, 0, dst)));
		assert!(filled::<bool>(0, |dst| moq_consume_audio_enabled(catalog, 0, dst)));
		let section: moq_section = filled(0, |dst| moq_consume_catalog_section_at(catalog, 0, dst));
		assert_eq!(borrowed_string(section.name, section.name_len).unwrap(), name);
		assert_eq!(borrowed_string(section.json, section.json_len).unwrap(), json);
		let section = filled(0, |dst| {
			moq_consume_catalog_section(catalog, name.as_ptr().cast(), name.len(), dst)
		});
		assert_eq!(text(section), json);
	}

	let frame_cb = Callback::new();
	// SAFETY: `frame_cb` outlives its terminal callback.
	let track = id(unsafe { moq_consume_video(catalog, 0, &TEN_SECONDS, Some(channel_callback), frame_cb.ptr) });
	let keyframe = [0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC];
	assert_eq!(
		// SAFETY: `keyframe` outlives the call.
		unsafe { moq_publish_media_frame(video, keyframe.as_ptr(), keyframe.len(), micros(0)) },
		0
	);
	let read_id = id(frame_cb.recv());
	// SAFETY: a successful read fills the whole destination.
	let read: moq_media_read = unsafe { filled(0, |dst| moq_consume_read(read_id, dst)) };
	assert_eq!(read.kind, moq_decode_read_kind::MOQ_DECODE_READ_FRAME);
	assert!(read.frame.keyframe && read.frame.payload_size > 0);
	assert_eq!(read_timestamp(read.frame.timestamp), micros(0));
	assert_eq!(moq_consume_read_free(read_id), 0);

	assert_eq!(moq_consume_video_cancel(track), 0);
	assert_eq!(frame_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_catalog_free(catalog), 0);
	assert_eq!(moq_consume_catalog_cancel(task), 0);
	assert_eq!(catalog_cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_media_finish(audio), 0);
	assert_eq!(moq_publish_media_finish(video), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn raw_reads_fill_poisoned_storage() {
	let origin = id(moq_origin_create());
	let path = b"poisoned-track";
	let broadcast = publish_broadcast(origin, path);
	let track = publish_named_track(broadcast, b"data");
	let consume = request_broadcast(origin, path);
	let cb = Callback::new();
	let consumer = consume_track(consume, b"data", &cb);

	let group = id(track_group(track, b"payload", micros(7)));
	// SAFETY: a successful call fills the whole destination.
	assert_eq!(
		unsafe { filled::<u64>(0, |dst| moq_publish_group_start(group, dst)) },
		7
	);
	assert_eq!(moq_publish_group_finish(group), 0);

	let read_id = id(cb.recv());
	// SAFETY: as above; the payload borrows the read, which is still held.
	unsafe {
		let read: moq_raw_read = filled(0, |dst| moq_consume_track_read(read_id, dst));
		assert_eq!(read.kind, moq_raw_read_kind::MOQ_RAW_READ_FRAME);
		assert!(!read.frame.keyframe);
		assert_eq!(
			std::slice::from_raw_parts(read.frame.payload, read.frame.payload_size),
			b"payload"
		);
	}
	assert_eq!(moq_consume_track_read_free(read_id), 0);

	assert_eq!(moq_consume_track_cancel(consumer), 0);
	assert_eq!(cb.recv_terminal(), 0);
	assert_eq!(moq_consume_close(consume), 0);
	assert_eq!(moq_publish_track_finish(track), 0);
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_origin_close(origin), 0);
}

#[test]
fn requests_fill_poisoned_storage() {
	let outstanding = outstanding_group_request(b"poisoned-request");
	let request = outstanding.request;
	// SAFETY: a successful call fills the whole destination.
	unsafe {
		assert_eq!(filled::<u64>(0, |dst| moq_group_request_start(request, dst)), 7);
		assert_eq!(filled::<i8>(0, |dst| moq_group_request_priority(request, dst)), 0);
		assert_eq!(filled::<u64>(0, |dst| moq_group_request_frame_start(request, dst)), 0);
	}
	assert_eq!(moq_group_request_free(request), 0);
	drop(outstanding.reader);
	assert_eq!(moq_publish_requests_cancel(outstanding.dynamic), 0);
	assert_eq!(outstanding.group_cb.recv_terminal(), 0);
	assert_eq!(moq_publish_close(outstanding.broadcast), 0);
	assert_eq!(moq_origin_close(outstanding.origin), 0);
}

#[test]
fn identity_and_encoder_fill_poisoned_storage() {
	let name = "poisoned-identity";
	// SAFETY: `name` outlives the call.
	let identity = id(unsafe { moq_identity_parse(name.as_ptr().cast(), name.len()) });
	// SAFETY: a successful call fills the whole destination.
	assert_eq!(text(unsafe { filled(0, |dst| moq_identity_text(identity, dst)) }), name);
	assert_eq!(moq_identity_free(identity), 0);

	let encoder = opus_encoder();
	// A refused destination leaves the encoder open.
	assert_eq!(
		// SAFETY: a null destination is refused.
		unsafe { moq_audio_encoder_finish(encoder, std::ptr::null(), 0, std::ptr::null_mut()) },
		Error::InvalidPointer.code()
	);
	let pcm = vec![0.0f32; moq_audio_encoder_frame_size(encoder) as usize / 2];
	let mut padding = poisoned::<u64>();
	// SAFETY: a successful call fills the destination.
	let padding = unsafe {
		assert!(moq_audio_encoder_finish(encoder, pcm.as_ptr(), pcm.len(), padding.as_mut_ptr()) > 0);
		padding.assume_init()
	};
	assert!(padding < 48_000, "the poison survived: {padding}");
	assert_eq!(moq_audio_encoder_free(encoder), 0);
}

#[test]
fn session_requests_fill_poisoned_storage() {
	crate::ffi::start_host_clock();
	let server_cb = Callback::new();
	let (server, addr, fingerprint) = listen(&server_cb);
	// SAFETY: a successful call fills the whole destination.
	assert_eq!(text(unsafe { filled(0, |dst| moq_server_addr(server, dst)) }), addr);

	let client_cb = States::new();
	let url = format!("https://{addr}/room?token=a");
	let client = dial_pinned(&url, &fingerprint, 0, 0, client_cb.ptr);
	let request = id(server_cb.recv());
	// SAFETY: as above, and the request is still held.
	unsafe {
		let path = text(filled(0, |dst| moq_session_request_path(request, dst)));
		assert_eq!(path.trim_start_matches('/'), "room");
		assert_eq!(
			text(filled(0, |dst| moq_session_request_query(request, dst))),
			"token=a"
		);
		// Advertised or not, both fields are written.
		let peer: moq_string = filled(0, |dst| moq_session_request_peer_implementation(request, dst));
		assert_eq!(peer.data.is_null(), peer.len == 0);
	}
	// Closed first: freeing the request refuses the dial, which would end the session by itself.
	assert_eq!(moq_session_close(client), 0);
	client_cb.recv_terminal();
	assert_eq!(moq_session_request_free(request), 0);
	assert_eq!(moq_server_close(server), 0);
	assert_eq!(server_cb.recv_terminal(), 0);
}

fn opus_encoder() -> u32 {
	let output = moq_audio_encoder_output {
		codec: moq_audio_codec::MOQ_AUDIO_CODEC_OPUS as u32,
		sample_rate: 0,
		channels: 1,
		bitrate: 0,
		frame_duration_us: 20_000,
	};
	// SAFETY: `output` outlives the call.
	id(unsafe { moq_audio_encoder_create(&output) })
}

#[test]
fn failed_finish_leaves_padding_untouched() {
	let encoder = opus_encoder();
	crate::encoder::overflow_finish_count(encoder);
	let mut padding = u64::MAX;
	// SAFETY: no input samples, and padding is writable.
	let status = unsafe { moq_audio_encoder_finish(encoder, std::ptr::null(), 0, &mut padding) };
	assert_eq!(moq_audio_encoder_free(encoder), 0);
	assert_eq!(status, Error::OutOfRange("too many packets".into()).code());
	assert_eq!(padding, u64::MAX);
}

#[test]
fn broadcast_request_fills_poisoned_storage() {
	let origin = id(moq_origin_create());
	let requests = Callback::new();
	let consumer = Callback::new();
	let path = "poisoned/broadcast";
	// SAFETY: the strings are static and both callbacks live through their terminal calls.
	let claim = id(unsafe {
		moq_origin_claim(
			origin,
			path.as_ptr().cast(),
			path.len(),
			std::ptr::null(),
			Some(channel_callback),
			requests.ptr,
		)
	});
	let _task = id(unsafe {
		moq_origin_request(
			origin,
			path.as_ptr().cast(),
			path.len(),
			0,
			Some(channel_callback),
			consumer.ptr,
		)
	});
	let request = id(requests.recv());
	// SAFETY: a successful call fills the destination, which borrows the live request.
	assert_eq!(
		text(unsafe { filled(0, |dst| moq_broadcast_request_path(request, dst)) }),
		path
	);
	let route = id(unsafe { moq_broadcast_request_route(request, std::ptr::null()) });
	assert_eq!(moq_consume_close(id(consumer.recv())), 0);
	assert_eq!(consumer.recv_terminal(), 0);
	assert_eq!(moq_publish_close(id(moq_route_broadcast(route))), 0);
	assert_eq!(moq_claim_free(claim), 0);
	assert_eq!(requests.recv_terminal(), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
