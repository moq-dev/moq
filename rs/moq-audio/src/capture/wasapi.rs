//! System and per-application audio on Windows, through WASAPI process loopback.
//!
//! Both open the same virtual device, `VAD\Process_Loopback`. System audio
//! excludes this process's tree, so what we play back never feeds straight in
//! (matching macOS's `excludesCurrentProcessAudio`); an application includes
//! only its target process's tree. Windows mixes every endpoint the targets play
//! to and converts to whatever format we ask for, like ScreenCaptureKit.
//!
//! A dedicated thread owns the COM objects and waits on the buffer event,
//! forwarding each packet over the bounded channel the macOS backend uses, so
//! dropping the capture stops the thread and releases the stream.
//!
//! The capture itself isn't covered by tests: it needs a Windows audio stack and
//! something playing, so it is verified by hand on real hardware.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_net::clock::Instant;
use tokio::sync::oneshot;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
	AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
	AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
	AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
	AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
	ActivateAudioInterfaceAsync, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IActivateAudioInterfaceAsyncOperation,
	IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
	IAudioClient, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
	PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
	VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{
	BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
	CreateEventW, GetCurrentProcessId, INFINITE, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
	PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, PWSTR, implement};

use crate::Error;

use super::{App, Layout, Samples, channel};

/// The format asked of the loopback device when the caller doesn't pin one,
/// matching ScreenCaptureKit's defaults on macOS.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const DEFAULT_CHANNELS: u32 = 2;

/// `WAVE_FORMAT_IEEE_FLOAT`, from `mmreg.h`.
const IEEE_FLOAT: u16 = 3;

/// How much audio the shared buffer holds, in 100 ns units. The buffer event
/// fires every device period regardless, so this is slack for a late thread,
/// not latency.
const BUFFER_DURATION: i64 = 1_000_000;

/// How long activation may take before setup gives up. Activation completes on
/// a system thread and normally returns within milliseconds.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Longer than any device buffer: a packet the host stamps further in the past
/// than this is not a capture time this process can place.
const MAX_CAPTURE_DELAY: Duration = Duration::from_secs(1);

/// Whose audio a loopback stream captures.
#[derive(Clone, Copy, Debug)]
pub(super) enum Target {
	/// Everything playing except this process's tree.
	System,
	/// One process and every process it started, by process id.
	App(u32),
}

impl Target {
	/// Parse an application id from [`apps`].
	pub(super) fn app(id: &str) -> Result<Self, Error> {
		match id.parse::<u32>() {
			Ok(pid) if pid != 0 => Ok(Self::App(pid)),
			_ => Err(Error::Device(format!(
				"{id:?} is not an application id; run `apps` to list them"
			))),
		}
	}
}

/// One packet read from the loopback device.
struct Packet {
	samples: Vec<f32>,
	captured: Option<Instant>,
	/// Windows reported a glitch before this packet.
	gap: bool,
}

/// An open loopback capture, read buffer-by-buffer via [`read`](Self::read).
pub(crate) struct Loopback {
	rx: channel::Receiver<Packet>,
	layout: Layout,
	/// Why the capture thread ended, read once the channel closes.
	failure: Arc<Mutex<Option<Error>>>,
	_worker: Worker,
}

impl Loopback {
	/// Activate and start a loopback stream. Fails here, not on the first read,
	/// when Windows refuses process loopback or the target is not running.
	pub(super) async fn open(target: Target, sample_rate: Option<u32>, channels: Option<u32>) -> Result<Self, Error> {
		let layout = Layout {
			sample_rate: sample_rate.unwrap_or(DEFAULT_SAMPLE_RATE),
			channels: channels.unwrap_or(DEFAULT_CHANNELS),
		};
		let format = wave_format(layout)?;

		// Opened here so a stale id fails at setup, and waited on by the thread so
		// capture ends when the application exits rather than going quiet.
		let process = match target {
			Target::System => None,
			Target::App(pid) => Some(Handle::process(pid)?),
		};

		let stop = Arc::new(Handle::event()?);
		let failure = Arc::new(Mutex::new(None));
		let (tx, rx) = channel::bounded();
		let (ready_tx, ready_rx) = oneshot::channel();

		let thread = {
			let stop = stop.clone();
			let failure = failure.clone();
			std::thread::Builder::new()
				.name("moq-audio-loopback".into())
				.spawn(move || {
					let result = capture(target, &format, layout, process, &stop, &tx, ready_tx);
					if let Err(err) = result {
						tracing::warn!(error = %err, ?target, "loopback capture ended");
						*failure.lock().unwrap() = Some(err);
					}
					// Closed only now, so a reader that sees the end finds its cause.
					drop(tx);
				})
				.map_err(|err| Error::Capture(format!("spawn loopback thread: {err}")))?
		};
		let worker = Worker {
			stop,
			thread: Some(thread),
		};

		match ready_rx.await {
			Ok(Ok(())) => {}
			Ok(Err(err)) => return Err(err),
			// The thread dropped its sender without answering: it failed before
			// reaching setup, and recorded why.
			Err(_) => return Err(take(&failure).unwrap_or_else(|| Error::Capture("loopback thread exited".into()))),
		}

		tracing::info!(
			?target,
			sample_rate = layout.sample_rate,
			channels = layout.channels,
			"opened loopback audio (WASAPI)"
		);

		Ok(Self {
			rx,
			layout,
			failure,
			_worker: worker,
		})
	}

	/// The PCM layout requested from the loopback device.
	pub(super) fn layout(&self) -> Layout {
		self.layout
	}

	/// Await the next buffer, `None` once the stream stops, or the error that
	/// stopped it. Cancel-safe: drop the future to stop reading.
	pub(super) async fn read(&mut self) -> Result<Option<Samples>, Error> {
		match self.rx.recv().await {
			Some(packet) => {
				let gap = packet.gap | self.rx.gap();
				Ok(Some(Samples::timed(packet.samples, gap, packet.captured)))
			}
			None => match take(&self.failure) {
				Some(err) => Err(err),
				None => Ok(None),
			},
		}
	}
}

fn take(failure: &Mutex<Option<Error>>) -> Option<Error> {
	failure.lock().unwrap().take()
}

/// The capture thread: stopped and joined on drop.
struct Worker {
	stop: Arc<Handle>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
	fn drop(&mut self) {
		// SAFETY: the event handle stays open until both this and the thread drop
		// their `Arc`.
		if let Err(err) = unsafe { SetEvent(self.stop.0) } {
			tracing::error!(error = %err, "failed to stop the loopback thread");
			return;
		}
		if let Some(thread) = self.thread.take() {
			// The thread wakes on the stop event and returns without blocking.
			let _ = thread.join();
		}
	}
}

/// The PCM format asked of the loopback device: interleaved `f32`, which
/// `AUTOCONVERTPCM` makes Windows produce from whatever the targets render.
fn wave_format(layout: Layout) -> Result<WAVEFORMATEX, Error> {
	let Layout { sample_rate, channels } = layout;
	// More channels need `WAVEFORMATEXTENSIBLE` and a speaker mask, which the
	// discrete layout a capture reports above stereo has no positions for.
	let channels = match channels {
		1 | 2 => channels as u16,
		_ => {
			return Err(Error::Unsupported(format!(
				"loopback audio captures mono or stereo, not {channels} channels"
			)));
		}
	};
	let refuse = || Error::Unsupported(format!("loopback audio at {sample_rate} Hz"));
	if sample_rate == 0 {
		return Err(refuse());
	}
	let block_align = channels * size_of::<f32>() as u16;
	let bytes_per_second = sample_rate.checked_mul(u32::from(block_align)).ok_or_else(refuse)?;
	Ok(WAVEFORMATEX {
		wFormatTag: IEEE_FLOAT,
		nChannels: channels,
		nSamplesPerSec: sample_rate,
		nAvgBytesPerSec: bytes_per_second,
		nBlockAlign: block_align,
		wBitsPerSample: 32,
		cbSize: 0,
	})
}

/// Run one loopback stream on the current thread until `stop` is signalled, the
/// target exits, or WASAPI fails. Reports setup through `ready` first.
fn capture(
	target: Target,
	format: &WAVEFORMATEX,
	layout: Layout,
	process: Option<Handle>,
	stop: &Handle,
	tx: &channel::Sender<Packet>,
	ready: oneshot::Sender<Result<(), Error>>,
) -> Result<(), Error> {
	// Declared first so it uninitializes COM after every interface below drops.
	let _com = match Com::init() {
		Ok(com) => com,
		Err(err) => {
			let _ = ready.send(Err(err));
			return Ok(());
		}
	};

	let stream = match Stream::start(target, format) {
		Ok(stream) => stream,
		Err(err) => {
			let _ = ready.send(Err(err));
			return Ok(());
		}
	};
	if ready.send(Ok(())).is_err() {
		// `open` was cancelled; nobody will read.
		return Ok(());
	}

	let mut handles = vec![stop.0, stream.event.0];
	if let Some(process) = &process {
		handles.push(process.0);
	}
	let clock = Qpc::new()?;
	let channels = layout.channels as usize;

	loop {
		// SAFETY: every handle stays open for the duration of the wait.
		let signalled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
		match signalled.0.wrapping_sub(WAIT_OBJECT_0.0) {
			0 => return Ok(()),
			1 => stream.drain(channels, &clock, tx)?,
			2 => return Err(Error::Capture("the captured application exited".into())),
			_ => {
				return Err(Error::Capture(format!(
					"waiting for loopback audio: {}",
					windows::core::Error::from_thread()
				)));
			}
		}
	}
}

/// A started loopback stream.
struct Stream {
	client: IAudioClient,
	capture: IAudioCaptureClient,
	/// Signalled by WASAPI each time a packet is ready.
	event: Handle,
}

impl Stream {
	fn start(target: Target, format: &WAVEFORMATEX) -> Result<Self, Error> {
		let client = activate(target)?;
		let event = Handle::event()?;
		let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
			| AUDCLNT_STREAMFLAGS_EVENTCALLBACK
			| AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
			| AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
		let Layout { sample_rate, channels } = Layout {
			sample_rate: format.nSamplesPerSec,
			channels: u32::from(format.nChannels),
		};
		// SAFETY: `format` is a complete `WAVEFORMATEX` with no trailing extension
		// (`cbSize` is 0), and the event handle outlives the client.
		unsafe {
			client
				.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_DURATION, 0, format, None)
				.map_err(|err| {
					Error::Unsupported(format!(
						"loopback audio at {sample_rate} Hz with {channels} channels: {err}"
					))
				})?;
			client
				.SetEventHandle(event.0)
				.map_err(|err| wasapi_err("set the loopback event", err))?;
		}
		let capture: IAudioCaptureClient =
			unsafe { client.GetService() }.map_err(|err| wasapi_err("get the loopback capture client", err))?;
		unsafe { client.Start() }.map_err(|err| wasapi_err("start loopback audio", err))?;
		Ok(Self { client, capture, event })
	}

	/// Forward every packet ready now.
	fn drain(&self, channels: usize, clock: &Qpc, tx: &channel::Sender<Packet>) -> Result<(), Error> {
		loop {
			let frames =
				unsafe { self.capture.GetNextPacketSize() }.map_err(|err| wasapi_err("read loopback audio", err))?;
			if frames == 0 {
				return Ok(());
			}

			let mut data = std::ptr::null_mut();
			let mut frames = 0u32;
			let mut flags = 0u32;
			let mut qpc = 0u64;
			// SAFETY: every out-pointer is a live local.
			unsafe {
				self.capture
					.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
					.map_err(|err| wasapi_err("read loopback audio", err))?;
			}
			let now = Instant::now();
			let len = frames as usize * channels;
			let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
				vec![0.0; len]
			} else {
				// SAFETY: WASAPI hands back `frames` frames of the format we asked for,
				// `channels` interleaved `f32`s each, valid until `ReleaseBuffer`. Its
				// buffers are allocated with at least 4-byte alignment.
				unsafe { std::slice::from_raw_parts(data.cast::<f32>(), len) }.to_vec()
			};
			unsafe { self.capture.ReleaseBuffer(frames) }.map_err(|err| wasapi_err("release loopback audio", err))?;

			let captured = match flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 {
				0 => clock.place(qpc, now),
				_ => None,
			};
			tx.push(Packet {
				samples,
				captured,
				gap: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
			});
		}
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		let _ = unsafe { self.client.Stop() };
	}
}

/// Activate an `IAudioClient` on the process loopback device for `target`.
///
/// Activation is asynchronous only in form: it completes on a system thread,
/// which this blocks on.
fn activate(target: Target) -> Result<IAudioClient, Error> {
	let (pid, mode) = match target {
		// SAFETY: no preconditions.
		Target::System => (
			unsafe { GetCurrentProcessId() },
			PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
		),
		Target::App(pid) => (pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE),
	};
	let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
		ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
		Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
			ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
				TargetProcessId: pid,
				ProcessLoopbackMode: mode,
			},
		},
	};
	// A `VT_BLOB` pointing at `params`. Built by hand rather than through
	// `PROPVARIANT`'s helpers so dropping it never frees the borrowed blob.
	let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
		Anonymous: PROPVARIANT_0 {
			Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
				vt: VT_BLOB,
				wReserved1: 0,
				wReserved2: 0,
				wReserved3: 0,
				Anonymous: PROPVARIANT_0_0_0 {
					blob: BLOB {
						cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
						pBlobData: (&raw mut params).cast(),
					},
				},
			}),
		},
	});

	let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
	let handler: IActivateAudioInterfaceCompletionHandler = Activated(done_tx).into();
	let refused = |err: windows::core::Error| match target {
		Target::System => Error::Unsupported(format!("system audio needs WASAPI process loopback: {err}")),
		Target::App(pid) => Error::Unsupported(format!(
			"application {pid}'s audio needs WASAPI process loopback: {err}"
		)),
	};

	// SAFETY: `params` and the variant pointing at it outlive the activation,
	// which this waits for below; ActivateAudioInterfaceAsync copies the blob.
	let operation = unsafe {
		ActivateAudioInterfaceAsync(
			VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
			&IAudioClient::IID,
			Some(&raw const *variant),
			&handler,
		)
	}
	.map_err(refused)?;

	done_rx.recv_timeout(ACTIVATE_TIMEOUT).map_err(|_| {
		Error::Capture(format!(
			"loopback activation did not complete within {ACTIVATE_TIMEOUT:?}"
		))
	})?;

	let mut result = windows::core::HRESULT(0);
	let mut activated = None;
	// SAFETY: both out-pointers are live locals, and the operation has completed.
	unsafe { operation.GetActivateResult(&mut result, &mut activated) }.map_err(refused)?;
	result.ok().map_err(refused)?;
	activated
		.ok_or_else(|| Error::Capture("loopback activation returned no interface".into()))?
		.cast()
		.map_err(|err| wasapi_err("loopback activation", err))
}

/// Signals activation's completion to the thread blocked in [`activate`].
///
/// `implement` objects are agile, which `ActivateAudioInterfaceAsync` requires
/// of its handler.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
	fn ActivateCompleted(
		&self,
		_operation: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
	) -> windows::core::Result<()> {
		// A full channel or a gone receiver both mean nobody is waiting any more.
		let _ = self.0.try_send(());
		Ok(())
	}
}

/// List the processes with an audio session on an active output.
///
/// A process's session outlives the stream that opened it, so this includes
/// applications that played audio earlier and are quiet now, as long as they
/// still run.
pub(super) async fn apps() -> Result<Vec<App>, Error> {
	let (tx, rx) = oneshot::channel();
	std::thread::Builder::new()
		.name("moq-audio-apps".into())
		.spawn(move || {
			let result = Com::init().and_then(|_com| sessions());
			let _ = tx.send(result);
		})
		.map_err(|err| Error::Capture(format!("spawn audio session thread: {err}")))?;
	rx.await
		.map_err(|_| Error::Capture("audio session thread exited".into()))?
}

/// The blocking half of [`apps`], on a thread that has initialized COM.
fn sessions() -> Result<Vec<App>, Error> {
	let list = |err| wasapi_err("list audio sessions", err);
	// SAFETY: COM is initialized on this thread, and every interface below is
	// used only here.
	unsafe {
		let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(list)?;
		let devices = enumerator
			.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
			.map_err(list)?;
		let own = GetCurrentProcessId();
		let mut apps: Vec<App> = Vec::new();

		for index in 0..devices.GetCount().map_err(list)? {
			let device = devices.Item(index).map_err(list)?;
			let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None).map_err(list)?;
			let sessions = manager.GetSessionEnumerator().map_err(list)?;
			for index in 0..sessions.GetCount().map_err(list)? {
				let session: IAudioSessionControl2 = sessions.GetSession(index).map_err(list)?.cast().map_err(list)?;
				// System sounds play from the audio service, not an application.
				if session.IsSystemSoundsSession().0 == 0
					|| session.GetState().map_err(list)? == AudioSessionStateExpired
				{
					continue;
				}
				// A session shared across processes has no one process to capture.
				let Ok(pid) = session.GetProcessId() else { continue };
				if pid == 0 || pid == own || apps.iter().any(|app| app.id == pid.to_string()) {
					continue;
				}
				// A process that exited since its session was listed is not capturable.
				let Some(name) = process_name(pid) else { continue };
				apps.push(App {
					id: pid.to_string(),
					name,
				});
			}
		}

		apps.sort_by(|a, b| {
			a.name
				.to_lowercase()
				.cmp(&b.name.to_lowercase())
				.then_with(|| a.id.cmp(&b.id))
		});
		Ok(apps)
	}
}

/// The executable's file stem, e.g. "chrome", or `None` if the process is gone
/// or not ours to query.
fn process_name(pid: u32) -> Option<String> {
	// SAFETY: the handle is closed by `Handle`'s drop, and the buffer outlives the call.
	let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
	let mut buffer = [0u16; 1024];
	let mut len = buffer.len() as u32;
	unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len) }.ok()?;
	let path = String::from_utf16_lossy(&buffer[..len as usize]);
	let stem = std::path::Path::new(&path).file_stem()?.to_string_lossy().into_owned();
	Some(stem)
}

/// The performance counter that stamps WASAPI packets, in 100 ns units.
struct Qpc {
	frequency: u64,
}

impl Qpc {
	fn new() -> Result<Self, Error> {
		let mut frequency = 0i64;
		// SAFETY: the out-pointer is a live local.
		unsafe { QueryPerformanceFrequency(&mut frequency) }
			.map_err(|err| wasapi_err("read the performance counter", err))?;
		match u64::try_from(frequency) {
			Ok(frequency) if frequency > 0 => Ok(Self { frequency }),
			_ => Err(Error::Capture("the performance counter has no frequency".into())),
		}
	}

	/// The current counter, in 100 ns units.
	fn now(&self) -> Option<u64> {
		let mut counter = 0i64;
		// SAFETY: the out-pointer is a live local.
		unsafe { QueryPerformanceCounter(&mut counter) }.ok()?;
		let counter = u128::from(u64::try_from(counter).ok()?);
		u64::try_from(counter * 10_000_000 / u128::from(self.frequency)).ok()
	}

	/// Place a packet stamped `qpc` (100 ns units) on the monotonic clock, given
	/// the `Instant` it was read at. `None` when the stamp is in the future or too
	/// far in the past to be a device buffer.
	fn place(&self, qpc: u64, now: Instant) -> Option<Instant> {
		age(self.now()?, qpc).and_then(|age| now.checked_sub(age))
	}
}

/// How long before `now` a packet stamped `stamp` was captured, both in 100 ns
/// units, or `None` when that is not a device buffer's delay.
fn age(now: u64, stamp: u64) -> Option<Duration> {
	let age = Duration::from_nanos(now.checked_sub(stamp)?.checked_mul(100)?);
	(age <= MAX_CAPTURE_DELAY).then_some(age)
}

/// An owned kernel handle, closed on drop.
struct Handle(HANDLE);

// SAFETY: a kernel handle is a process-wide value; waiting on, signalling, and
// closing it are thread-safe.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
	/// An auto-reset event, initially unsignalled.
	fn event() -> Result<Self, Error> {
		// SAFETY: no pointers are passed.
		let event =
			unsafe { CreateEventW(None, false, false, None) }.map_err(|err| wasapi_err("create an event", err))?;
		Ok(Self(event))
	}

	/// A handle to wait for process `pid` to exit.
	fn process(pid: u32) -> Result<Self, Error> {
		// SAFETY: no pointers are passed.
		let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
			.map_err(|err| Error::Device(format!("application {pid} is not running: {err}")))?;
		Ok(Self(process))
	}
}

impl Drop for Handle {
	fn drop(&mut self) {
		// SAFETY: this handle owns the kernel handle and closes it once.
		let _ = unsafe { CloseHandle(self.0) };
	}
}

/// Initializes COM on the current thread for as long as it lives.
struct Com;

impl Com {
	fn init() -> Result<Self, Error> {
		// SAFETY: paired with `CoUninitialize` on drop, on the same thread.
		unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
			.ok()
			.map_err(|err| wasapi_err("initialize COM", err))?;
		Ok(Self)
	}
}

impl Drop for Com {
	fn drop(&mut self) {
		// SAFETY: `init` succeeded on this thread.
		unsafe { CoUninitialize() };
	}
}

fn wasapi_err(context: &str, err: windows::core::Error) -> Error {
	Error::Capture(format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_app_id_is_a_nonzero_process_id() {
		assert!(matches!(Target::app("1234"), Ok(Target::App(1234))));
		for bad in ["0", "", "-1", "chrome", "4294967296"] {
			assert!(matches!(Target::app(bad), Err(Error::Device(_))), "{bad:?}");
		}
	}

	#[test]
	fn a_packet_age_is_bounded_by_a_device_buffer() {
		assert_eq!(age(1_000_000, 800_000), Some(Duration::from_millis(20)));
		assert_eq!(age(5, 5), Some(Duration::ZERO));
		// Stamped after it was read.
		assert_eq!(age(5, 6), None);
		// An uptime-sized delay is not a device buffer.
		assert_eq!(age(600_000_000, 0), None);
	}

	#[test]
	fn the_wave_format_is_interleaved_f32() {
		let format = wave_format(Layout {
			sample_rate: 48_000,
			channels: 2,
		})
		.unwrap();
		let WAVEFORMATEX {
			wFormatTag,
			nChannels,
			nBlockAlign,
			nAvgBytesPerSec,
			wBitsPerSample,
			..
		} = format;
		assert_eq!(
			(wFormatTag, nChannels, nBlockAlign, nAvgBytesPerSec, wBitsPerSample),
			(IEEE_FLOAT, 2, 8, 384_000, 32)
		);

		for (sample_rate, channels) in [(0, 2), (48_000, 0), (48_000, 6), (u32::MAX, 2)] {
			let layout = Layout { sample_rate, channels };
			assert!(matches!(wave_format(layout), Err(Error::Unsupported(_))), "{layout:?}");
		}
	}
}
