//! System and per-application audio on Windows, through WASAPI process loopback.
//!
//! Both open the same virtual device, `VAD\Process_Loopback`. System audio
//! excludes this process's tree, so what we play back never feeds straight in
//! (matching macOS's `excludesCurrentProcessAudio`); an application includes
//! only its target process's tree. Windows mixes every endpoint the targets play
//! to and converts to whatever format we ask for, like ScreenCaptureKit.
//!
//! An application is named by an identity that outlives its processes: a
//! packaged app's application user model id, otherwise its executable's path.
//! Opening one finds its running root process, the one not started by another
//! process of the same application, and captures that process's tree.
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
use windows::Win32::Foundation::{
	APPMODEL_ERROR_NO_APPLICATION, CloseHandle, ERROR_NO_MORE_FILES, ERROR_SUCCESS, FILETIME, HANDLE, S_OK,
	WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
	AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
	AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
	AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
	AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
	ActivateAudioInterfaceAsync, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IActivateAudioInterfaceAsyncOperation,
	IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
	IAudioClient, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
	PROCESS_LOOPBACK_MODE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
	PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eRender,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{
	BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
	CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
	CreateEventW, GetCurrentProcessId, GetProcessTimes, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
	PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, SetEvent,
	WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, PWSTR, implement};

use crate::Error;

use super::{App, Layout, Samples, channel, unstamped};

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
#[derive(Clone, Debug)]
pub(super) enum Target {
	/// Everything playing except this process's tree.
	System,
	/// One application's root process and every process it started, by the
	/// identity [`apps`] reports.
	App(String),
}

/// One packet read from the loopback device.
struct Packet {
	samples: Vec<f32>,
	/// When the first sample was captured, or, if Windows gave no usable stamp, the estimate
	/// [`place`] makes from when the pass read it.
	captured: Instant,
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

		let stop = Arc::new(Handle::event()?);
		let failure = Arc::new(Mutex::new(None));
		let (tx, rx) = channel::bounded();
		let (ready_tx, ready_rx) = oneshot::channel();

		{
			let stop = stop.clone();
			let failure = failure.clone();
			let target = target.clone();
			std::thread::Builder::new()
				.name("moq-audio-loopback".into())
				.spawn(move || {
					let result = capture(&target, &format, layout, &stop, &tx, ready_tx);
					if let Err(err) = result {
						tracing::warn!(error = %err, ?target, "loopback capture ended");
						*failure.lock().unwrap() = Some(err);
					}
					// Closed only now, so a reader that sees the end finds its cause.
					drop(tx);
				})
				.map_err(|err| Error::Capture(format!("spawn loopback thread: {err}")))?;
		}
		let worker = Worker { stop };

		match ready_rx.await {
			Ok(Ok(())) => {}
			Ok(Err(err)) => return Err(err),
			// Every setup failure answers through `ready`, so only a panic gets here.
			Err(_) => return Err(Error::Capture("loopback thread exited during setup".into())),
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
				let dropped = self.rx.gap();
				Ok(Some(Samples::timed(
					packet.samples,
					packet.gap || dropped.is_some(),
					dropped.unwrap_or(0),
					packet.captured,
				)))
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

/// The capture thread: told to stop on drop, and left to release its stream on
/// its own, since it may be blocked in activation and dropping must not block
/// the async caller.
struct Worker {
	stop: Arc<Handle>,
}

impl Drop for Worker {
	fn drop(&mut self) {
		// SAFETY: the event handle stays open until both this and the thread drop
		// their `Arc`.
		if let Err(err) = unsafe { SetEvent(self.stop.0) } {
			tracing::error!(error = %err, "failed to stop the loopback thread");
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
	target: &Target,
	format: &WAVEFORMATEX,
	layout: Layout,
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

	// The application's root is found here so an id with no running process
	// fails at setup, and its handle is waited on below so capture ends when it
	// exits rather than going quiet.
	let (process, activation) = match target {
		// SAFETY: no preconditions.
		Target::System => (
			None,
			Activation {
				pid: unsafe { GetCurrentProcessId() },
				mode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
				what: "system audio".into(),
			},
		),
		Target::App(id) => match resolve(id) {
			Ok((pid, process)) => (
				Some(process),
				Activation {
					pid,
					mode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
					what: format!("{id:?}'s audio"),
				},
			),
			Err(err) => {
				let _ = ready.send(Err(err));
				return Ok(());
			}
		},
	};

	let stream = match Stream::start(&activation, format) {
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

	loop {
		// SAFETY: every handle stays open for the duration of the wait.
		let signalled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
		match signalled.0.wrapping_sub(WAIT_OBJECT_0.0) {
			0 => return Ok(()),
			1 => stream.drain(layout, &clock, tx)?,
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
	fn start(activation: &Activation, format: &WAVEFORMATEX) -> Result<Self, Error> {
		// Created first so it outlives the client on every early return too.
		let event = Handle::event()?;
		let client = activate(activation)?;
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
	fn drain(&self, layout: Layout, clock: &Qpc, tx: &channel::Sender<Packet>) -> Result<(), Error> {
		let channels = layout.channels as usize;
		let mut pass = Vec::new();
		loop {
			let frames =
				unsafe { self.capture.GetNextPacketSize() }.map_err(|err| wasapi_err("read loopback audio", err))?;
			if frames == 0 {
				break;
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
			// Both clocks are read together, before the copy, so a preemption while
			// copying can't skew the stamp.
			let now = Instant::now();
			let stamped = match flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 {
				0 => clock.place(qpc, now),
				_ => None,
			};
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
			pass.push(Read {
				packet: Packet {
					samples,
					captured: now,
					gap: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
				},
				read: now,
				stamped,
			});
		}
		place(&mut pass, layout);
		for Read { packet, .. } in pass {
			let len = packet.samples.len() as u64;
			tx.push(packet, len);
		}
		Ok(())
	}
}

/// A packet read in one [`Stream::drain`] pass, before it is placed.
struct Read {
	packet: Packet,
	/// When the packet was read from the device.
	read: Instant,
	/// Its capture instant, when Windows gave a usable stamp.
	stamped: Option<Instant>,
}

/// Places a pass's packets on the monotonic clock, in read order.
///
/// A packet without a usable stamp is placed by [`unstamped`] to end where the next packet
/// starts, or when it was read if that is earlier. Packets that queued while the thread was
/// late are then placed one behind another rather than all at the read, so those captured
/// before an unmute still read as captured before it.
fn place(pass: &mut [Read], layout: Layout) {
	let channels = (layout.channels as usize).max(1);
	let mut next = None;
	for read in pass.iter_mut().rev() {
		let frames = read.packet.samples.len() / channels;
		let captured = read
			.stamped
			.unwrap_or_else(|| unstamped(read.read, next, frames, layout.sample_rate));
		read.packet.captured = captured;
		next = Some(captured);
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		let _ = unsafe { self.client.Stop() };
	}
}

/// The process tree a loopback stream includes or excludes.
struct Activation {
	pid: u32,
	mode: PROCESS_LOOPBACK_MODE,
	/// What is captured, for errors.
	what: String,
}

/// Activate an `IAudioClient` on the process loopback device.
///
/// Activation is asynchronous only in form: it completes on a system thread,
/// which this blocks on.
fn activate(activation: &Activation) -> Result<IAudioClient, Error> {
	let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
		ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
		Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
			ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
				TargetProcessId: activation.pid,
				ProcessLoopbackMode: activation.mode,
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
	let refused = |err: windows::core::Error| {
		Error::Unsupported(format!("{} needs WASAPI process loopback: {err}", activation.what))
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

/// List the applications with an audio session on an active output and exactly
/// one running instance, the ones [`Target::App`] can open.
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
		let mut pids: Vec<u32> = Vec::new();
		let mut failed = None;
		let mut answered = false;

		for index in 0..devices.GetCount().map_err(list)? {
			let device = devices.Item(index).map_err(list)?;
			// An endpoint removed mid-listing takes only its own sessions with it.
			let sessions = match device
				.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)
				.and_then(|manager| manager.GetSessionEnumerator())
			{
				Ok(sessions) => sessions,
				Err(err) => {
					tracing::debug!(error = %err, "skipping an audio endpoint's sessions");
					failed.get_or_insert(err);
					continue;
				}
			};
			answered = true;
			for index in 0..sessions.GetCount().map_err(list)? {
				let session: IAudioSessionControl2 = sessions.GetSession(index).map_err(list)?.cast().map_err(list)?;
				// System sounds play from the audio service, not an application.
				if session.IsSystemSoundsSession().0 == 0
					|| session.GetState().map_err(list)? == AudioSessionStateExpired
				{
					continue;
				}
				// Called raw because the wrapper hides the success code
				// `AUDCLNT_S_NO_SINGLE_PROCESS`, which marks a session shared across
				// processes: it has no one process to capture.
				let mut pid = 0u32;
				let status = (Interface::vtable(&session).GetProcessId)(Interface::as_raw(&session), &mut pid);
				if status == S_OK && pid != 0 && pid != own && !pids.contains(&pid) {
					pids.push(pid);
				}
			}
		}
		// With no endpoint answering, an empty list would claim nothing plays.
		if let (false, Some(err)) = (answered, failed) {
			return Err(list(err));
		}

		// Listed only when opening the id finds exactly one root process, so
		// every listed app can be opened.
		let running = running()?;
		let mut apps: Vec<App> = Vec::new();
		for pid in pids {
			// A process that exited since its session was listed is not capturable.
			let Some(found) = running.iter().find(|found| found.instance.pid == pid) else {
				continue;
			};
			if apps.iter().any(|app| same(&app.id, &found.id)) {
				continue;
			}
			if let Err(err) = root(&running, &found.id) {
				tracing::debug!(error = %err, "skipping an application whose audio can't be opened");
				continue;
			}
			let name = executable(&found.process)
				.as_deref()
				.and_then(|path| std::path::Path::new(path).file_stem())
				.map_or_else(|| found.id.clone(), |stem| stem.to_string_lossy().into_owned());
			apps.push(App {
				id: found.id.clone(),
				name,
			});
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

/// The application a process belongs to, by an identity that is the same after
/// it restarts: a packaged app's application user model id, otherwise the
/// executable's path. `None` if the process is gone or not ours to query.
fn identity(process: &Handle) -> Option<String> {
	// `APPLICATION_USER_MODEL_ID_MAX_LENGTH`, including the terminator.
	let mut buffer = [0u16; 130];
	let mut len = buffer.len() as u32;
	// SAFETY: `len` is the buffer's length, and both outlive the call.
	match unsafe { GetApplicationUserModelId(process.0, &mut len, Some(PWSTR(buffer.as_mut_ptr()))) } {
		ERROR_SUCCESS => Some(wide(&buffer)),
		// The documented answer for a process with no package identity.
		APPMODEL_ERROR_NO_APPLICATION => executable(process),
		_ => None,
	}
}

/// The executable's full path, or `None` if the process is gone or not ours to
/// query.
fn executable(process: &Handle) -> Option<String> {
	// Most paths fit on the stack; the longest path Windows supports does not.
	image_name(process, &mut [0u16; 512]).or_else(|| image_name(process, &mut vec![0u16; 32_768]))
}

fn image_name(process: &Handle, buffer: &mut [u16]) -> Option<String> {
	let mut len = buffer.len() as u32;
	// SAFETY: `len` is the buffer's length, and both outlive the call.
	unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len) }.ok()?;
	Some(String::from_utf16_lossy(&buffer[..len as usize]))
}

/// A NUL-terminated wide string.
fn wide(buffer: &[u16]) -> String {
	let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
	String::from_utf16_lossy(&buffer[..len])
}

/// Whether two application identities name the same application. Paths and
/// package names are both case-insensitive on Windows.
fn same(a: &str, b: &str) -> bool {
	a.to_lowercase() == b.to_lowercase()
}

/// A running process, placed in the process tree.
#[derive(Clone, Copy, Debug)]
struct Instance {
	pid: u32,
	parent: u32,
	/// When the process started, in 100 ns units.
	created: u64,
}

/// A running process this process can open, with its application's identity.
struct Running {
	instance: Instance,
	id: String,
	process: Handle,
}

/// Every running process this process can open and identify.
fn running() -> Result<Vec<Running>, Error> {
	let mut running = Vec::new();
	for (pid, parent) in processes()? {
		let Some(process) = Handle::process(pid) else { continue };
		let (Some(id), Some(created)) = (identity(&process), created(&process)) else {
			continue;
		};
		running.push(Running {
			instance: Instance { pid, parent, created },
			id,
			process,
		});
	}
	Ok(running)
}

/// The running root process of application `id`, with a handle to wait for it
/// to exit.
fn resolve(id: &str) -> Result<(u32, Handle), Error> {
	let mut running = running()?;
	let found = running.swap_remove(root(&running, id)?);
	Ok((found.instance.pid, found.process))
}

/// The index in `running` of application `id`'s one root process.
fn root(running: &[Running], id: &str) -> Result<usize, Error> {
	let matches: Vec<usize> = (0..running.len()).filter(|&i| same(&running[i].id, id)).collect();
	let instances: Vec<Instance> = matches.iter().map(|&i| running[i].instance).collect();
	match roots(&instances).as_slice() {
		[] => Err(Error::Device(format!("application {id:?} is not running"))),
		[root] => Ok(matches[instances.iter().position(|instance| instance.pid == root.pid).unwrap()]),
		roots => {
			let pids: Vec<String> = roots.iter().map(|root| root.pid.to_string()).collect();
			Err(Error::Device(format!(
				"{} separate instances of application {id:?} are running (processes {}); capture needs exactly one",
				roots.len(),
				pids.join(", ")
			)))
		}
	}
}

/// The instances no other instance started. A parent that started after its
/// child is an unrelated process that reused the parent's id.
fn roots(instances: &[Instance]) -> Vec<Instance> {
	instances
		.iter()
		.filter(|child| {
			!instances
				.iter()
				.any(|parent| parent.pid == child.parent && parent.pid != child.pid && parent.created <= child.created)
		})
		.copied()
		.collect()
}

/// Every running process's id and its parent's id.
fn processes() -> Result<Vec<(u32, u32)>, Error> {
	let list = |err| wasapi_err("list processes", err);
	// SAFETY: no pointers are passed; `Handle` closes the snapshot.
	let snapshot = Handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(list)?);
	let mut entry = PROCESSENTRY32W {
		dwSize: size_of::<PROCESSENTRY32W>() as u32,
		..Default::default()
	};
	let mut processes = Vec::new();
	// SAFETY: `entry` is a live local with `dwSize` set, as both calls require.
	let mut next = unsafe { Process32FirstW(snapshot.0, &mut entry) };
	loop {
		match next {
			Ok(()) => processes.push((entry.th32ProcessID, entry.th32ParentProcessID)),
			Err(err) if err.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(processes),
			Err(err) => return Err(list(err)),
		}
		next = unsafe { Process32NextW(snapshot.0, &mut entry) };
	}
}

/// When a process started, in 100 ns units.
fn created(process: &Handle) -> Option<u64> {
	let (mut created, mut exited, mut kernel, mut user) = Default::default();
	// SAFETY: every out-pointer is a live local.
	unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
	let FILETIME {
		dwLowDateTime,
		dwHighDateTime,
	} = created;
	Some((u64::from(dwHighDateTime) << 32) | u64::from(dwLowDateTime))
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

	/// A handle to query process `pid` and wait for it to exit, or `None` if it
	/// is gone or not ours to open.
	fn process(pid: u32) -> Option<Self> {
		// SAFETY: no pointers are passed.
		let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
		Some(Self(process.ok()?))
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

	/// Packets that queued while the thread was late are placed one behind another, ending
	/// at the read, so the oldest reads as captured well before it; a stamped one keeps its
	/// stamp and bounds the packet before it.
	#[test]
	fn unstamped_packets_queued_in_one_pass_are_placed_one_behind_another() {
		let layout = Layout {
			sample_rate: 48_000,
			channels: 2,
		};
		let read = Instant::now().saturating_add(Duration::from_secs(1));
		let ten = Duration::from_millis(10);
		let stamp = read.checked_sub(ten * 3).unwrap();
		let packet = |stamped| Read {
			// 10 ms at 48 kHz stereo.
			packet: Packet {
				samples: vec![0.0; 960],
				captured: read,
				gap: false,
			},
			read,
			stamped,
		};
		let mut pass = [packet(None), packet(Some(stamp)), packet(None), packet(None)];
		place(&mut pass, layout);
		let captured: Vec<_> = pass.iter().map(|read| read.packet.captured).collect();
		assert_eq!(
			captured,
			[
				stamp.checked_sub(ten).unwrap(),
				stamp,
				read.checked_sub(ten * 2).unwrap(),
				read.checked_sub(ten).unwrap(),
			]
		);
	}

	fn instance(pid: u32, parent: u32, created: u64) -> Instance {
		Instance { pid, parent, created }
	}

	fn root_pids(instances: &[Instance]) -> Vec<u32> {
		roots(instances).iter().map(|root| root.pid).collect()
	}

	#[test]
	fn the_root_is_the_instance_no_other_started() {
		// A browser: the root, started by the shell (pid 1), and its helpers,
		// one of which started another.
		let browser = [
			instance(20, 10, 3),
			instance(10, 1, 1),
			instance(30, 10, 2),
			instance(40, 30, 4),
		];
		assert_eq!(root_pids(&browser), [10]);

		// Two separate launches are two roots.
		let twice = [instance(10, 1, 1), instance(20, 1, 2), instance(30, 20, 3)];
		assert_eq!(root_pids(&twice), [10, 20]);

		assert_eq!(root_pids(&[]), Vec::<u32>::new());
	}

	#[test]
	fn a_reused_parent_id_is_not_the_parent() {
		// The child's parent exited and an unrelated later instance took its id.
		let reused = [instance(10, 5, 3), instance(5, 1, 7)];
		assert_eq!(root_pids(&reused), [10, 5]);
		// The System Idle process lists itself as its own parent.
		assert_eq!(root_pids(&[instance(0, 0, 0)]), [0]);
	}

	#[test]
	fn identities_compare_case_insensitively() {
		assert!(same(
			r"C:\Program Files\Mozilla Firefox\firefox.exe",
			r"c:\program files\mozilla firefox\FIREFOX.EXE"
		));
		assert!(!same(
			r"C:\Program Files\Mozilla Firefox\firefox.exe",
			r"C:\Program Files\Mozilla Firefox\updater.exe"
		));
	}

	#[test]
	fn a_wide_string_ends_at_its_terminator() {
		let mut buffer = [0u16; 8];
		buffer[..3].copy_from_slice(&[b'a'.into(), b'!'.into(), b'b'.into()]);
		assert_eq!(wide(&buffer), "a!b");
		assert_eq!(wide(&[b'x'.into()]), "x");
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
