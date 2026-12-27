use super::*;
use crate::capture::Config;

/// `SPA_VIDEO_TRANSFER_SMPTE2084`, spelled out: PipeWire 1.0.x headers predate it.
const SPA_VIDEO_TRANSFER_SMPTE2084: spa::sys::spa_video_transfer_function = 14;

#[test]
fn header_pts_is_monotonic_nanoseconds() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let host = Some(Duration::from_nanos(42_040_000_123));
	let captured = header_time(Some(42_000_000_123), host, now);
	assert_eq!(now - captured, Duration::from_millis(40));
	for pts in [None, Some(i64::MIN), Some(-1), Some(i64::MAX)] {
		assert_eq!(header_time(pts, host, now), now);
	}
	assert_eq!(header_time(Some(0), Some(Duration::from_secs(1)), now), Instant::ZERO);
}

#[test]
fn zeroed_and_stream_relative_headers_fall_back_to_arrival() {
	// kio's runtime clock can represent instants well before the machine booted.
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1 << 32));
	let host = Some(Duration::from_secs(5 * 60 * 60));
	for pts in [0, 1_000_000_000] {
		assert_eq!(header_time(Some(pts), host, now), now);
	}
}

/// The serialized format offer must parse back as a valid pod.
#[test]
fn format_offer_is_valid_pod() {
	let offers = format_offers(crate::FrameRate::new(30_000, 1_001).unwrap());
	assert_eq!(offers.len(), SCREEN_FORMATS.len() * 2);
	for (index, bytes) in offers.iter().enumerate() {
		let (remaining, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(bytes)
			.expect("format offer did not round-trip");
		assert!(remaining.is_empty());
		let spa::pod::Value::Object(object) = value else {
			panic!("format offer is not an object");
		};
		let property = |key| object.properties.iter().find(|property| property.key == key);
		let format = SCREEN_FORMATS[index % SCREEN_FORMATS.len()];
		assert_eq!(
			property(spa::param::format::FormatProperties::VideoFormat.as_raw()).map(|p| &p.value),
			Some(&spa::pod::Value::Id(spa::utils::Id(format.as_raw())))
		);
		// The compositor paces changed frames to the configured rate.
		assert!(matches!(
			property(spa::param::format::FormatProperties::VideoMaxFramerate.as_raw()).map(|p| &p.value),
			Some(spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
				_,
				spa::utils::ChoiceEnum::Range { max, .. },
			)))) if max.num == 30_000 && max.denom == 1_001
		));
		let modifier = property(spa::param::format::FormatProperties::VideoModifier.as_raw());
		if index < SCREEN_FORMATS.len() {
			let modifier = modifier.expect("DMA-BUF offer has no modifier");
			assert_eq!(
				modifier.flags.bits(),
				spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE
			);
			assert_eq!(
				modifier.value,
				spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Enum {
						default: 0,
						alternatives: vec![0],
					},
				)))
			);
		} else {
			assert!(modifier.is_none(), "shared-memory offer contains a modifier");
		}
	}
}

#[test]
fn negotiated_modifier_must_be_present_and_fixed() {
	let shared = format_offer(crate::FrameRate::integer(30), VideoFormat::BGRx, false);
	let shared = spa::pod::Pod::from_bytes(&shared).unwrap();
	let mut format = VideoInfoRaw::default();
	format.parse(shared).unwrap();
	assert_eq!(negotiated_memory(shared, format), Some(NegotiatedMemory::SharedMemory));

	let offered = format_offer(crate::FrameRate::integer(30), VideoFormat::BGRx, true);
	let offered = spa::pod::Pod::from_bytes(&offered).unwrap();
	format.parse(offered).unwrap();
	assert_eq!(negotiated_memory(offered, format), Some(NegotiatedMemory::Fixating));

	let fixed = fixate_modifier(offered, format.modifier()).unwrap();
	let fixed = spa::pod::Pod::from_bytes(&fixed).unwrap();
	replace_video_format(&mut format, |format| format.parse(fixed)).unwrap();
	assert_eq!(negotiated_memory(fixed, format), Some(NegotiatedMemory::DmaBuf(0)));
}

#[test]
fn yuy2_converts_with_the_negotiated_color() {
	let layout = FrameLayout {
		stride: 10,
		width: 4,
		height: 2,
		source_height: 2,
	};
	assert_eq!(frame_data_size(VideoFormat::YUY2, layout), Some(20));
	// Y0 U Y1 V per pixel pair, then two bytes of row padding.
	let data = [
		1, 100, 2, 200, 3, 101, 4, 201, 99, 99, // row 0
		5, 100, 6, 200, 7, 101, 8, 201, 99, 99, // row 1
	];
	let frame = convert(VideoFormat::YUY2, &data, layout, Some(Color::BT601)).unwrap();
	assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
	assert_eq!(frame.color(), Some(Color::BT601));
}

/// An integrated USB webcam's description through spa-v4l2: a camera
/// accepts it, and a screen still rejects the same mismatch.
#[test]
fn camera_accepts_bt601_matrix_with_bt709_primaries() {
	let mut format = VideoInfoRaw::default();
	format.set_format(VideoFormat::YUY2);
	format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_16_235);
	format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT601);
	format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT709);
	format.set_transfer_function(spa::sys::SPA_VIDEO_TRANSFER_BT709);
	assert_eq!(
		pipewire_color(Kind::Camera, format, 640, 480).unwrap(),
		Some(Color::BT601)
	);
	assert!(pipewire_color(Kind::Screen, format, 640, 480).is_err());

	format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT2020);
	assert!(pipewire_color(Kind::Camera, format, 640, 480).is_err());
}

#[test]
fn buffer_offer_is_valid_pod() {
	let dma_buf = 1 << DataType::DmaBuf.as_raw();
	let mem_fd = 1 << DataType::MemFd.as_raw();
	let mem_ptr = 1 << DataType::MemPtr.as_raw();
	for (dmabuf, data_types) in [(true, dma_buf), (false, mem_fd | mem_ptr)] {
		let bytes = buffer_offer(dmabuf);
		let (remaining, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
			.expect("buffer offer did not round-trip");
		assert!(remaining.is_empty());
		let spa::pod::Value::Object(object) = value else {
			panic!("buffer offer is not an object");
		};
		let property = |key| {
			&object
				.properties
				.iter()
				.find(|property| property.key == key)
				.unwrap_or_else(|| panic!("missing buffer property {key}"))
				.value
		};
		assert_eq!(
			property(spa::sys::SPA_PARAM_BUFFERS_buffers),
			&spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
				spa::utils::ChoiceFlags::empty(),
				spa::utils::ChoiceEnum::Range {
					default: 8,
					min: 2,
					max: 64,
				},
			)))
		);
		assert_eq!(property(spa::sys::SPA_PARAM_BUFFERS_blocks), &spa::pod::Value::Int(1));
		assert_eq!(
			property(spa::sys::SPA_PARAM_BUFFERS_dataType),
			&spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
				spa::utils::ChoiceFlags::empty(),
				spa::utils::ChoiceEnum::Flags {
					default: data_types,
					flags: Vec::new(),
				},
			)))
		);
	}
}

#[test]
fn chunk_offset_wraps_to_the_allocation() {
	assert_eq!(normalize_chunk_offset(18, 16), Some(2));
	assert_eq!(normalize_chunk_offset(0, 0), None);
	assert_eq!(normalize_dma_buf_offset(18, 16), 2);
	assert_eq!(normalize_dma_buf_offset(18, 0), 18);
}

#[test]
fn chunk_size_is_clamped_to_the_allocation() {
	assert_eq!(clamp_chunk_size(18, 16), 16);
	assert_eq!(clamp_chunk_size(8, 16), 8);
	assert_eq!(clamp_chunk_size(8, 0), 0);
}

// xdg-desktop-portal-hyprland's shape for a 4K BGRx frame: maxsize 0 and a
// placeholder chunk size of 9, with the frame's allocation held by the fd.
#[test]
fn dma_buf_placeholder_chunk_size_is_accepted() {
	let layout = FrameLayout {
		stride: 3840 * 4,
		width: 3840,
		height: 2160,
		source_height: 2160,
	};
	let required = frame_data_size(VideoFormat::BGRx, layout).unwrap();
	assert_eq!(required, 33_177_600);
	// The clamped chunk size is 0 here, which a DMA-BUF chunk still accepts.
	assert_eq!(
		chunk_kind(clamp_chunk_size(9, 0), spa::buffer::ChunkFlags::empty(), true),
		ChunkKind::Data
	);
	assert!(dma_buf_frame_fits(0, required, required));
	// A bad frame is flagged, which still rejects it.
	assert_eq!(
		chunk_kind(9, spa::buffer::ChunkFlags::CORRUPTED, true),
		ChunkKind::Invalid
	);
}

#[test]
fn dma_buf_frame_must_fit_its_allocation_at_its_offset() {
	assert!(dma_buf_frame_fits(0, 33_177_600, 33_177_600));
	assert!(!dma_buf_frame_fits(0, 33_177_600, 33_177_599));
	// The offset counts against the allocation, not only the frame.
	assert!(!dma_buf_frame_fits(4096, 33_177_600, 33_177_600));
	assert!(dma_buf_frame_fits(4096, 33_177_600 - 4096, 33_177_600));
	assert!(!dma_buf_frame_fits(usize::MAX, 1, usize::MAX));
}

/// A CPU-mapped DMA-BUF frame at a nonzero offset must not wrap to the mapping's
/// start. A shared-memory ring buffer's frame still may.
#[test]
fn cpu_dma_buf_frame_does_not_wrap() {
	let maxsize = 33_177_600u32;
	let frame = maxsize as usize;
	let offset = normalize_chunk_offset(4096, maxsize).unwrap();
	assert_eq!(offset, 4096);
	// The placeholder chunk size 9 does not bound a DMA-BUF; the mapping does.
	assert!(!cpu_frame_fits(true, offset, frame, 9, frame));
	assert!(cpu_frame_fits(true, 0, frame, 9, frame));
	assert!(cpu_frame_fits(false, offset, frame, frame, frame));
	assert!(!cpu_frame_fits(false, offset, frame, frame - 1, frame));
	assert!(!cpu_frame_fits(false, 0, frame + 1, frame + 1, frame));

	// Every DMA-BUF frame the rule accepts is read whole, never wrapped.
	let mapping = [0u8; 16];
	for offset in 0..mapping.len() {
		for required in 0..=mapping.len() {
			if cpu_frame_fits(true, offset, required, 9, mapping.len()) {
				assert!(
					matches!(chunk_bytes(&mapping, offset, required), Some(Cow::Borrowed(_))),
					"offset {offset}, required {required} wrapped"
				);
			}
		}
	}
}

#[test]
fn frame_data_size_covers_every_sampled_row() {
	let packed = FrameLayout {
		stride: 20,
		width: 4,
		height: 2,
		source_height: 2,
	};
	assert_eq!(frame_data_size(VideoFormat::BGRx, packed), Some(36));

	let nv12 = FrameLayout {
		stride: 6,
		width: 4,
		height: 2,
		source_height: 3,
	};
	assert_eq!(frame_data_size(VideoFormat::NV12, nv12), Some(22));
	assert_eq!(
		frame_data_size(VideoFormat::BGRx, FrameLayout { stride: 15, ..packed }),
		None
	);
}

/// A crop may omit the last row's padding even when all pixels are present.
#[test]
fn padded_packed_rgb_frame_converts() {
	let layout = FrameLayout {
		stride: 4 * 4 + 8,
		width: 4,
		height: 2,
		source_height: 2,
	};
	let allocation = vec![0x80; 256];
	for format in [VideoFormat::BGRx, VideoFormat::RGBx] {
		let required = frame_data_size(format, layout).unwrap();
		let bytes = chunk_bytes(&allocation, 0, required).unwrap();
		let frame = convert(format, &bytes, layout, None).unwrap();
		assert_eq!((frame.width, frame.height), (4, 2), "{format:?}");
	}
}

#[test]
fn wrapped_chunk_is_reassembled() {
	let data = [0, 1, 2, 3, 4, 5];
	assert_eq!(chunk_bytes(&data, 1, 3).as_deref(), Some([1, 2, 3].as_slice()));
	assert_eq!(chunk_bytes(&data, 4, 4).as_deref(), Some([4, 5, 0, 1].as_slice()));
}

#[test]
fn chunk_flags_distinguish_empty_and_invalid_frames() {
	let empty = spa::buffer::ChunkFlags::from_bits_retain(CHUNK_FLAG_EMPTY);
	assert_eq!(
		chunk_kind(0, spa::buffer::ChunkFlags::empty(), false),
		ChunkKind::Invalid
	);
	assert_eq!(chunk_kind(0, spa::buffer::ChunkFlags::empty(), true), ChunkKind::Data);
	assert_eq!(
		chunk_kind(1, spa::buffer::ChunkFlags::CORRUPTED, false),
		ChunkKind::Invalid
	);
	assert_eq!(chunk_kind(1, empty, false), ChunkKind::Empty);
	assert_eq!(chunk_kind(0, empty, true), ChunkKind::Empty);
	assert_eq!(chunk_kind(1, spa::buffer::ChunkFlags::empty(), false), ChunkKind::Data);
}

#[test]
fn dmabuf_size_comes_from_seek_end_not_stat() {
	let mut calls = Vec::new();
	let size = dma_buf_allocation_size_with_seek(1024, |offset, whence| {
		calls.push((offset, whence));
		match whence {
			libc::SEEK_END => Ok(4096),
			libc::SEEK_SET => Ok(0),
			_ => panic!("unexpected seek mode {whence}"),
		}
	})
	.unwrap();

	// This models a DMA-BUF anon inode: no stat size is available, and the
	// allocation length comes exclusively from its SEEK_END operation.
	assert_eq!(size, Some(3072));
	assert_eq!(calls, [(0, libc::SEEK_END), (0, libc::SEEK_SET)]);
	assert_eq!(
		dma_buf_allocation_size_with_seek(4096, |_, whence| match whence {
			libc::SEEK_END => Ok(4096),
			libc::SEEK_SET => Ok(0),
			_ => unreachable!(),
		})
		.unwrap(),
		None
	);
}

#[test]
fn negotiated_nv12_color_overrides_size_inference() {
	let size = Size::new(1920, 1080);
	assert_eq!(
		color_from_pipewire(
			spa::sys::SPA_VIDEO_COLOR_RANGE_0_255,
			spa::sys::SPA_VIDEO_COLOR_MATRIX_BT601,
			size,
		)
		.unwrap(),
		Some(Color::BT601.with_range(Range::Full))
	);
	assert_eq!(
		color_from_pipewire(
			spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN,
			spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN,
			size,
		)
		.unwrap(),
		None
	);
	assert!(
		color_from_pipewire(
			spa::sys::SPA_VIDEO_COLOR_RANGE_16_235,
			spa::sys::SPA_VIDEO_COLOR_MATRIX_BT2020,
			size,
		)
		.is_err()
	);
	let mut format = VideoInfoRaw::default();
	format.set_format(VideoFormat::NV12);
	format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_16_235);
	format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT709);
	format.set_color_primaries(spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT2020);
	format.set_transfer_function(spa::sys::SPA_VIDEO_TRANSFER_BT709);
	assert!(pipewire_color(Kind::Screen, format, 1920, 1080).is_err());
	format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN);
	format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN);
	format.set_transfer_function(SPA_VIDEO_TRANSFER_SMPTE2084);
	assert!(pipewire_color(Kind::Screen, format, 1920, 1080).is_err());

	let layout = FrameLayout {
		stride: 4,
		width: 4,
		height: 2,
		source_height: 2,
	};
	let frame = convert(
		VideoFormat::NV12,
		&[16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128],
		layout,
		Some(Color::BT601.with_range(Range::Full)),
	)
	.unwrap();
	assert_eq!(frame.color(), Some(Color::BT601.with_range(Range::Full)));
}

#[test]
fn color_renegotiation_restarts_the_capture() {
	let geometry = Some((1920, 1080));
	assert!(!format_requires_restart(
		geometry,
		Some(Color::BT709),
		1920,
		1080,
		Some(Color::BT709),
	));
	assert!(format_requires_restart(
		geometry,
		Some(Color::BT709),
		1920,
		1080,
		Some(Color::BT709.with_range(Range::Full)),
	));
}

#[test]
fn omitted_color_fields_reset_on_renegotiation() {
	let mut format = VideoInfoRaw::default();
	format.set_color_range(spa::sys::SPA_VIDEO_COLOR_RANGE_0_255);
	format.set_color_matrix(spa::sys::SPA_VIDEO_COLOR_MATRIX_BT709);
	replace_video_format(&mut format, |next| {
		next.set_format(VideoFormat::NV12);
		Ok::<_, std::convert::Infallible>(())
	})
	.unwrap();
	assert_eq!(format.color_range(), spa::sys::SPA_VIDEO_COLOR_RANGE_UNKNOWN);
	assert_eq!(format.color_matrix(), spa::sys::SPA_VIDEO_COLOR_MATRIX_UNKNOWN);
}

#[test]
fn stale_pool_lease_is_not_current() {
	let buffer = std::ptr::dangling_mut::<pw::sys::pw_buffer>();
	let lease = Lease {
		buffer: buffer as usize,
		generation: 2,
	};
	assert_eq!(lease.current(1), None);
	assert_eq!(lease.current(2), Some(buffer));
}

/// A buffer PipeWire removes is freed, so a lease taken from it before must
/// not be queued back.
#[test]
fn removed_buffer_retires_its_leases() {
	let mut state = State {
		format: VideoInfoRaw::default(),
		geometry: None,
		color: None,
		geo_tx: None,
		generation: 1,
		dmabuf_modifier: None,
		cursor: None,
		output: Output::Starting,
	};
	let buffer = std::ptr::dangling_mut::<pw::sys::pw_buffer>();
	let lease = Lease {
		buffer: buffer as usize,
		generation: state.generation,
	};
	state.buffer_removed();
	assert_eq!(lease.current(state.generation), None);
}

#[test]
fn nv12_stride_is_removed_and_chroma_is_deinterleaved() {
	let data = [
		1, 2, 3, 4, 99, 99, // Y row 0 plus padding
		5, 6, 7, 8, 99, 99, // Y row 1 plus padding
		9, 10, 11, 12, 99, 99, // UV row plus padding
	];
	let frame = nv12_to_i420(
		&data,
		FrameLayout {
			stride: 6,
			width: 4,
			height: 2,
			source_height: 2,
		},
	)
	.unwrap();
	assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
	assert_eq!(frame.u(), &[9, 11]);
	assert_eq!(frame.v(), &[10, 12]);
}

#[test]
fn nv12_accepts_a_width_precise_final_row() {
	let layout = FrameLayout {
		stride: 6,
		width: 4,
		height: 2,
		source_height: 2,
	};
	let mut data = vec![99; frame_data_size(VideoFormat::NV12, layout).unwrap()];
	data[..4].copy_from_slice(&[1, 2, 3, 4]);
	data[6..10].copy_from_slice(&[5, 6, 7, 8]);
	data[12..16].copy_from_slice(&[9, 10, 11, 12]);

	let frame = nv12_to_i420(&data, layout).unwrap();
	assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
	assert_eq!(frame.u(), &[9, 11]);
	assert_eq!(frame.v(), &[10, 12]);
}

#[test]
fn nv12_crop_uses_the_source_height_for_chroma() {
	let data = [
		1, 2, 3, 4, // Y row 0
		5, 6, 7, 8, // Y row 1
		99, 99, 99, 99, // cropped Y row 2
		9, 10, 11, 12, // UV row 0
	];
	let frame = nv12_to_i420(
		&data,
		FrameLayout {
			stride: 4,
			width: 4,
			height: 2,
			source_height: 3,
		},
	)
	.unwrap();
	assert_eq!(frame.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
	assert_eq!(frame.u(), &[9, 11]);
	assert_eq!(frame.v(), &[10, 12]);
}

/// A duplicated fd does not protect the pixels from producer reuse. The
/// dequeued PipeWire buffer must be returned only after the last surface
/// clone drops, and its return crosses back onto the PipeWire loop.
#[test]
fn dmabuf_returns_on_last_drop() {
	use std::cell::Cell;
	use std::io::Write;
	use std::os::fd::OwnedFd;
	use std::os::unix::net::UnixStream;
	use std::rc::Rc;

	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).expect("main loop");
	let (return_tx, return_rx) = pw::channel::channel::<Lease>();
	let returned = Rc::new(Cell::new(None));
	let _returns = return_rx.attach(mainloop.loop_(), {
		let mainloop = mainloop.downgrade();
		let returned = returned.clone();
		move |raw| {
			returned.set(Some(raw));
			mainloop.upgrade().expect("live loop").quit();
		}
	});
	let timer = mainloop.loop_().add_timer({
		let mainloop = mainloop.downgrade();
		move |_| mainloop.upgrade().expect("live loop").quit()
	});

	let (socket, mut peer) = UnixStream::pair().expect("fd pair");
	peer.write_all(&[0]).expect("signal readable");
	let inner = Arc::new(PipeWireDmaBuf {
		fd: OwnedFd::from(socket),
		return_tx,
		lease: Lease {
			buffer: 7,
			generation: 1,
		},
		map_offset: 0,
		allocation_size: Some(6),
		data_offset: 0,
		layout: FrameLayout {
			stride: 2,
			width: 2,
			height: 2,
			source_height: 2,
		},
		format: DrmFormat::NV12,
		modifier: 0,
		color: Some(Color::BT709.with_range(Range::Full)),
	});
	let frame = DmaBuf::adopt(
		DmaBufLayout {
			format: DrmFormat::NV12,
			modifier: 0,
			size: Size::new(2, 2),
			planes: vec![DmaBufPlane::new(0, 2), DmaBufPlane::new(4, 2)],
			color: Some(Color::BT709.with_range(Range::Full)),
		},
		inner,
	)
	.expect("DMA-BUF");
	assert_eq!(frame.format(), DrmFormat::NV12);
	assert_eq!(frame.modifier(), 0);
	assert_eq!((frame.width(), frame.height()), (2, 2));
	assert_eq!(frame.planes()[1], DmaBufPlane::new(4, 2));
	assert_eq!(
		Surface::DmaBuf(frame.clone()).color(),
		Some(Color::BT709.with_range(Range::Full))
	);
	let export = frame.export().expect("exported fd");
	let clone = frame.clone();

	drop(frame);
	timer
		.update_timer(Some(Duration::from_millis(10)), None)
		.into_result()
		.expect("timer");
	mainloop.run();
	assert_eq!(returned.get(), None, "one live clone still owns the lease");

	drop(clone);
	timer
		.update_timer(Some(Duration::from_millis(10)), None)
		.into_result()
		.expect("timer");
	mainloop.run();
	assert_eq!(returned.get(), None, "one live export still owns the lease");

	drop(export);
	timer
		.update_timer(Some(Duration::from_secs(1)), None)
		.into_result()
		.expect("timeout timer");
	mainloop.run();
	assert_eq!(
		returned.get(),
		Some(Lease {
			buffer: 7,
			generation: 1
		})
	);
}

/// Open the portal, grab a few frames, and check geometry. Ignored because it
/// needs a desktop session, PipeWire, and a human clicking the picker dialog:
/// `cargo test -p moq-video --features pipewire portal_capture -- --ignored`.
#[tokio::test]
#[ignore = "needs a desktop portal and a human at the picker; see quest/parked/video-hardware.md"]
async fn portal_captures_frames() {
	let mut stream = match open(&Config::default(), &portal::Selection::new(portal::Kind::Screen)).await {
		Ok(stream) => stream,
		Err(e) => {
			eprintln!("skipping: no portal screen capture available: {e}");
			return;
		}
	};

	assert!(stream.width() >= 2 && stream.width().is_multiple_of(2), "bad width");
	assert!(stream.height() >= 2 && stream.height().is_multiple_of(2), "bad height");

	for i in 0..5 {
		let frame = stream
			.read()
			.await
			.unwrap_or_else(|error| panic!("read frame {i}: {error}"))
			.unwrap_or_else(|| panic!("no frame {i}"));
		assert_eq!(frame.surface.width(), stream.width());
		assert_eq!(frame.surface.height(), stream.height());
	}
	eprintln!("captured 5 frames at {}x{}", stream.width(), stream.height());
}
