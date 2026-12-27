//! Captures on a caller's portal session, against a private PipeWire daemon
//! where a stream of this process stands in for the compositor.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use super::cursor::test::{RGBA, bitmap, hidden, moved, shaped};
use super::*;
use crate::capture::cursor::{Consumer, Hotspot, Pointer, Position};
use crate::capture::{self, Cursor, Source};

/// The `media.class` compositors give a screencast.
const SCREENCAST: &str = "Stream/Output/Video";
const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const STRIDE: u32 = WIDTH * 4;

/// The daemon's socket. Read from the harness's variable alone, so running this
/// outside it fails instead of adding a node to the desktop's PipeWire.
fn socket() -> std::path::PathBuf {
	let dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR").expect("run by just rs audio-devices");
	std::path::Path::new(&dir).join("pipewire-0")
}

/// Connects a new client per open, as `OpenPipeWireRemote` does, and counts them.
struct Remote(Arc<AtomicUsize>);

impl portal::Remote for Remote {
	async fn open(&self) -> Result<OwnedFd, Error> {
		self.0.fetch_add(1, Ordering::Relaxed);
		Ok(UnixStream::connect(socket()).map_err(|e| err("connect", e))?.into())
	}
}

/// A video node, removed when dropped as a closed portal session's is.
struct Compositor {
	node_id: u32,
	quit: pw::channel::Sender<()>,
	thread: Option<JoinHandle<()>>,
}

impl Compositor {
	/// Start a node of this `media.class`: `SCREENCAST` or a camera's `Video/Source`.
	fn start(class: &'static str) -> Self {
		Self::spawn(class, None, None)
	}

	/// Start a camera node with the properties PipeWire camera pickers require.
	fn camera() -> Self {
		Self::spawn("Video/Source", None, Some("moq-test-camera"))
	}

	/// Start a screencast whose buffers carry cursor metadata: each that `cursor`
	/// sends goes out once, and the last repeats.
	fn with_cursor(cursor: mpsc::Receiver<Vec<u8>>) -> Self {
		Self::spawn(SCREENCAST, Some(cursor), None)
	}

	fn spawn(class: &'static str, cursor: Option<mpsc::Receiver<Vec<u8>>>, camera_name: Option<&'static str>) -> Self {
		let (node_tx, node_rx) = mpsc::channel();
		let (quit, quit_rx) = pw::channel::channel();
		let thread = std::thread::spawn(move || Self::run(class, cursor, camera_name, node_tx, quit_rx));
		let node_id = node_rx.recv_timeout(Duration::from_secs(10)).expect("screencast node");
		Self {
			node_id,
			quit,
			thread: Some(thread),
		}
	}

	fn run(
		class: &str,
		cursor: Option<mpsc::Receiver<Vec<u8>>>,
		camera_name: Option<&str>,
		node_tx: mpsc::Sender<u32>,
		quit_rx: pw::channel::Receiver<()>,
	) {
		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
		let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
		let core = context
			.connect_fd_rc(UnixStream::connect(socket()).unwrap().into(), None)
			.unwrap();
		let _quit = quit_rx.attach(mainloop.loop_(), {
			let mainloop = mainloop.downgrade();
			move |()| mainloop.upgrade().unwrap().quit()
		});
		let mut props = pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CLASS => class,
		};
		if let Some(name) = camera_name {
			props.insert(*pw::keys::MEDIA_ROLE, "Camera");
			props.insert(*pw::keys::NODE_NAME, name);
			props.insert(*pw::keys::NODE_DESCRIPTION, "MoQ test camera");
		}
		let stream = pw::stream::StreamRc::new(core, "moq-test-compositor", props).unwrap();
		let mut pointer = hidden();
		// A still image already captured before any consumer opens the stream.
		let pts = i64::try_from(monotonic().unwrap().as_nanos()).unwrap();
		let _listener = stream
			.add_local_listener::<()>()
			.state_changed(move |stream, (), _, new| {
				if new == pw::stream::StreamState::Paused {
					let _ = node_tx.send(stream.node_id());
				}
			})
			.param_changed({
				let offers: Vec<_> = std::iter::once(buffers())
					.chain([meta_offer::<MetaHeader>()])
					.chain(cursor.is_some().then(cursor::offer))
					.collect();
				move |stream, (), id, param| {
					if id == spa::param::ParamType::Format.as_raw() && param.is_some() {
						let mut params: Vec<_> = offers
							.iter()
							.map(|bytes| spa::pod::Pod::from_bytes(bytes).unwrap())
							.collect();
						stream.update_params(&mut params).unwrap();
					}
				}
			})
			.process(move |stream, ()| {
				// SAFETY: this is the callback's only dequeue.
				let Some(mut buffer) = (unsafe { Dequeued::new(stream) }) else {
					return;
				};
				// SAFETY: the producer owns the writable header until requeue.
				unsafe {
					let header = spa::sys::spa_buffer_find_meta_data(
						(*buffer.raw).buffer,
						spa::sys::SPA_META_Header,
						size_of::<spa::sys::spa_meta_header>(),
					)
					.cast::<spa::sys::spa_meta_header>();
					header.as_mut().expect("negotiated header").pts = pts;
				}
				if let Some(cursor) = &cursor {
					if let Ok(next) = cursor.try_recv() {
						pointer = next;
					}
					set_cursor(&buffer, &pointer);
				}
				let data = &mut buffer.datas_mut()[0];
				data.data().expect("mapped buffer").fill(0x80);
				let chunk = data.chunk_mut();
				*chunk.offset_mut() = 0;
				*chunk.stride_mut() = STRIDE as i32;
				*chunk.size_mut() = STRIDE * HEIGHT;
			})
			.register()
			.unwrap();
		let format = format();
		stream
			.connect(
				spa::utils::Direction::Output,
				None,
				pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS,
				&mut [spa::pod::Pod::from_bytes(&format).unwrap()],
			)
			.unwrap();
		let interval = Duration::from_millis(20);
		let timer = mainloop.loop_().add_timer({
			let stream = stream.clone();
			move |_| {
				// Refused until a consumer links, as a compositor paints for none.
				// SAFETY: the stream is live, and this runs on its loop's thread.
				unsafe { pw::sys::pw_stream_trigger_process(stream.as_raw_ptr()) };
			}
		});
		timer
			.update_timer(Some(interval), Some(interval))
			.into_result()
			.unwrap();
		mainloop.run();
	}

	/// End the session: the node leaves PipeWire.
	fn stop(&mut self) {
		if let Some(thread) = self.thread.take() {
			let _ = self.quit.send(());
			let ended = thread.join();
			if !std::thread::panicking() {
				ended.expect("compositor thread");
			}
		}
	}
}

impl Drop for Compositor {
	fn drop(&mut self) {
		self.stop();
	}
}

/// Write a buffer's cursor metadata, if its consumer asked for any.
fn set_cursor(buffer: &Dequeued<'_>, bytes: &[u8]) {
	// SAFETY: the producer alone may write a dequeued buffer's metadata, and
	// PipeWire keeps both arrays until the buffer is queued.
	unsafe {
		let buffer = &*(*buffer.raw).buffer;
		let metas = std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize);
		if let Some(meta) = metas.iter().find(|meta| meta.type_ == spa::sys::SPA_META_Cursor) {
			std::slice::from_raw_parts_mut(meta.data.cast::<u8>(), meta.size as usize)[..bytes.len()]
				.copy_from_slice(bytes);
		}
	}
}

/// A variable rate, as compositors offer, at the screen's size unless the
/// consumer names another, as KWin offers for a virtual output.
fn format() -> Vec<u8> {
	use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
	serialize_format(spa::pod::object!(
		spa::utils::SpaTypes::ObjectParamFormat,
		spa::param::ParamType::EnumFormat,
		spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
		spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
		spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
		spa::pod::property!(
			FormatProperties::VideoSize,
			Choice,
			Range,
			Rectangle,
			spa::utils::Rectangle {
				width: WIDTH,
				height: HEIGHT
			},
			spa::utils::Rectangle {
				width: 200,
				height: 200
			},
			spa::utils::Rectangle {
				width: 10_000,
				height: 10_000
			}
		),
		spa::pod::property!(
			FormatProperties::VideoFramerate,
			Fraction,
			spa::utils::Fraction { num: 0, denom: 1 }
		),
	))
}

/// Shared memory holding one frame per buffer.
fn buffers() -> Vec<u8> {
	use spa::pod::{Property, Value};
	let property = |key, value| Property::new(key, Value::Int(value));
	let object = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
		id: spa::param::ParamType::Buffers.as_raw(),
		properties: vec![
			property(spa::sys::SPA_PARAM_BUFFERS_blocks, 1),
			property(spa::sys::SPA_PARAM_BUFFERS_size, (STRIDE * HEIGHT) as i32),
			property(spa::sys::SPA_PARAM_BUFFERS_stride, STRIDE as i32),
			property(spa::sys::SPA_PARAM_BUFFERS_dataType, 1 << DataType::MemFd.as_raw()),
		],
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
		.unwrap()
		.0
		.into_inner()
}

/// One session serves every reopen, each through a remote of its own, and its
/// end ends the capture with an error rather than a reopenable `None`.
#[tokio::test]
#[ignore = "needs a private PipeWire daemon; run by just rs audio-devices"]
async fn a_callers_session_reopens_until_it_ends() {
	kio::clock::host_time();
	let mut compositor = Compositor::start(SCREENCAST);
	let opened = Arc::new(AtomicUsize::new(0));
	// A monitor scaled 2x, so the portal's size is not the frames'.
	let mut described = portal::Stream::new(compositor.node_id, portal::CursorMode::Metadata);
	described.mapping_id = Some("region".to_string());
	described.size = Some((WIDTH as i32 / 2, HEIGHT as i32 / 2));
	let config = Config {
		source: Source::PortalSession(portal::Session::new(described.clone(), Remote(opened.clone()))),
		cursor: Cursor::Hidden,
		..Default::default()
	};

	for opens in 1..=2 {
		let mut stream = capture::open(&config).await.unwrap();
		assert_eq!(opened.load(Ordering::Relaxed), opens);
		assert_eq!((stream.width(), stream.height()), (WIDTH, HEIGHT));
		assert_eq!(stream.portal(), Some(&described));
		for index in 0..3 {
			let frame = stream.read().await.unwrap().expect("a frame");
			assert_eq!((frame.surface.width(), frame.surface.height()), (WIDTH, HEIGHT));
			if index == 0 {
				// The pre-existing picture clamps to the stream epoch, even on reopen.
				assert_eq!(frame.timestamp.as_micros().unwrap(), 0);
			}
		}
	}

	let mut stream = capture::open(&config).await.unwrap();
	compositor.stop();
	let error = loop {
		match stream.read().await {
			Ok(Some(_)) => {}
			Ok(None) => panic!("the session's end looked reopenable"),
			Err(error) => break error,
		}
	};
	assert!(matches!(error, Error::SourceUnavailable(_)), "{error}");

	// The session may outlive its screen, such as an unplugged monitor. A remote
	// still opens, and nothing else may be captured in the screen's place.
	let _webcam = Compositor::start("Video/Source");
	let error = capture::open(&config).await.map(drop).unwrap_err();
	assert!(matches!(error, Error::SourceUnavailable(_)), "{error}");

	// Nor may a source that was given the screen's old node id.
	let mut others = Vec::new();
	while others
		.last()
		.is_none_or(|other: &Compositor| other.node_id != compositor.node_id)
	{
		assert!(others.len() < 64, "PipeWire never reused the node id");
		others.push(Compositor::start("Video/Source"));
	}
	let error = capture::open(&config).await.map(drop).unwrap_err();
	assert!(matches!(error, Error::SourceUnavailable(_)), "{error}");
}

/// Opening a camera twice keeps the selected node linked after WirePlumber's
/// default-target metadata is updated by the first link.
#[tokio::test]
#[ignore = "needs a private PipeWire daemon; run by just rs audio-devices"]
async fn a_camera_reopens_after_its_first_link() {
	kio::clock::host_time();
	let compositor = Compositor::camera();
	let config = Config {
		source: Source::Camera(Some("pipewire:moq-test-camera".to_string())),
		width: Some(WIDTH),
		height: Some(HEIGHT),
		..Default::default()
	};
	for _ in 0..2 {
		let mut stream = capture::open(&config).await.expect("camera opens");
		assert_eq!((stream.width(), stream.height()), (WIDTH, HEIGHT));
		assert!(stream.read().await.expect("camera read").is_some());
	}
	drop(compositor);
}

/// The next pointer whose position is at `x`, `y`.
async fn seen(cursor: &mut Consumer, x: u32, y: u32) -> Pointer {
	loop {
		let state = cursor.next().await.expect("the capture is live");
		if let Some(pointer) = state.pointer.filter(|pointer| pointer.position == Position { x, y }) {
			return pointer;
		}
	}
}

/// A session in the metadata mode reports the cursor from its buffers: the image
/// once, however often the session is reopened, then each move, and its leaving.
#[tokio::test]
#[ignore = "needs a private PipeWire daemon; run by just rs audio-devices"]
async fn a_callers_session_reports_its_cursor() {
	kio::clock::host_time();
	let config = |compositor: &Compositor| Config {
		source: Source::PortalSession(portal::Session::new(
			portal::Stream::new(compositor.node_id, portal::CursorMode::Metadata),
			Remote(Arc::default()),
		)),
		cursor: Cursor::Separate,
		..Default::default()
	};
	let (pointer, cursor) = mpsc::channel();
	let compositor = Compositor::with_cursor(cursor);
	let red = [255, 0, 0, 255];
	pointer
		.send(shaped((10, 20), (1, 0), bitmap(RGBA, 2, 1, 8), &[red, red].concat()))
		.unwrap();
	let session = config(&compositor);
	let mut stream = capture::open(&session).await.unwrap();
	let mut cursor = stream.cursor().expect("a separate cursor");
	let first = seen(&mut cursor, 10, 20).await;
	assert_eq!(first.shape.image().data(), [red, red].concat());
	assert_eq!(first.shape.hotspot(), Hotspot { x: 1, y: 0 });

	pointer.send(moved((WIDTH as i32 - 1, 40))).unwrap();
	assert_eq!(seen(&mut cursor, WIDTH - 1, 40).await.shape, first.shape);
	pointer.send(hidden()).unwrap();
	while cursor.next().await.expect("the capture is live").pointer.is_some() {}
	pointer.send(moved((30, 40))).unwrap();
	assert_eq!(seen(&mut cursor, 30, 40).await.shape, first.shape);
	assert!(stream.read().await.unwrap().is_some());

	// The compositor sent this node the image already, so a reopen only moves it.
	drop(stream);
	let stream = capture::open(&session).await.unwrap();
	let mut cursor = stream.cursor().expect("a separate cursor");
	pointer.send(moved((50, 60))).unwrap();
	let reopened = kio::clock::timeout(Duration::from_secs(10), seen(&mut cursor, 50, 60)).await;
	assert_eq!(reopened.expect("the pointer after a reopen").shape, first.shape);

	drop(compositor);
	while cursor.next().await.is_some() {}

	// A session described wrongly, whose buffers carry no cursor.
	let compositor = Compositor::start(SCREENCAST);
	match capture::open(&config(&compositor)).await.map(drop) {
		Err(Error::Unsupported(message)) => assert!(message.contains("metadata"), "{message}"),
		other => panic!("reported a cursor nobody sent: {other:?}"),
	}
}
