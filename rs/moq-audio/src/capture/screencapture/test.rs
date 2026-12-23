use super::*;

fn asbd(format: u32, flags: u32, bits: u32) -> AudioStreamBasicDescription {
	AudioStreamBasicDescription {
		mSampleRate: 48_000.0,
		mFormatID: format,
		mFormatFlags: flags,
		mBytesPerPacket: bits / 8,
		mFramesPerPacket: 1,
		mBytesPerFrame: bits / 8,
		mChannelsPerFrame: 2,
		mBitsPerChannel: bits,
		mReserved: 0,
	}
}

/// Only native-endian 32-bit float PCM is read as `f32`; integer, 64-bit,
/// byte-swapped, or compressed audio is refused rather than misread.
#[test]
fn reads_only_native_f32() {
	use objc2_core_audio_types::{kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatMPEG4AAC};

	let float = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
	assert!(is_f32(&asbd(kAudioFormatLinearPCM, float, 32)));
	assert!(is_f32(&asbd(
		kAudioFormatLinearPCM,
		float | kAudioFormatFlagIsNonInterleaved,
		32
	)));
	assert!(!is_f32(&asbd(kAudioFormatLinearPCM, kAudioFormatFlagIsPacked, 32)));
	assert!(!is_f32(&asbd(kAudioFormatLinearPCM, float, 64)));
	assert!(!is_f32(&asbd(kAudioFormatLinearPCM, float, 16)));
	assert!(!is_f32(&asbd(
		kAudioFormatLinearPCM,
		float | kAudioFormatFlagIsBigEndian,
		32
	)));
	assert!(!is_f32(&asbd(kAudioFormatMPEG4AAC, float, 32)));
}

/// A buffer whose data is not `f32`-aligned is refused rather than cast.
#[test]
fn refuses_misaligned_data() {
	let samples = [0.25f32, -0.5, 1.0];
	let buffer = |data: *const u8, bytes: usize| AudioBuffer {
		mNumberChannels: 1,
		mDataByteSize: bytes as u32,
		mData: data.cast_mut().cast(),
	};

	let aligned = buffer(samples.as_ptr().cast(), size_of_val(&samples));
	assert_eq!(plane(&aligned), Some(&samples[..]));

	let misaligned = buffer(samples.as_ptr().cast::<u8>().wrapping_add(1), 8);
	assert_eq!(plane(&misaligned), None);

	assert_eq!(plane(&buffer(std::ptr::null(), 0)), Some(&[][..]));
}

fn app(id: &str, name: &str) -> App {
	App {
		id: id.into(),
		name: name.into(),
	}
}

/// An application is listed once however many windows or copies it has, and one
/// with no identifier to select it by not at all.
#[test]
fn lists_each_identified_app_once() {
	let owners = vec![
		app("com.example.game", "Game"),
		app("", "unbundled"),
		app("com.example.music", "Music"),
		app("com.example.game", "Game"),
	];
	assert_eq!(
		distinct(owners),
		[app("com.example.game", "Game"), app("com.example.music", "Music")]
	);
}

fn live(running: impl IntoIterator<Item = i32>) -> (Arc<Mutex<State>>, channel::Receiver<Buffer>) {
	let (tx, rx) = channel::bounded();
	let running = running.into_iter().collect();
	(Arc::new(Mutex::new(State::Live { tx, running })), rx)
}

/// A process that runs until its stdin closes.
fn child() -> std::process::Child {
	std::process::Command::new("/bin/cat")
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::null())
		.spawn()
		.unwrap()
}

/// The capture outlives one copy of its application and ends with the last,
/// saying why.
#[tokio::test]
async fn ends_with_the_last_copy() {
	let (state, mut rx) = live([1, 2]);
	state.lock().unwrap().exited(1);
	assert!(matches!(&*state.lock().unwrap(), State::Live { .. }));

	state.lock().unwrap().exited(2);
	// A stream that then stops as well keeps the reason.
	state.lock().unwrap().stopped();
	assert!(rx.recv().await.is_none());
	assert!(matches!(failure(&state), Some(Error::Capture(message)) if message.contains("exited")));
}

/// A real process's exit is reported, whether it happens while watched or
/// between the listing and the watch, when only its pid is left.
#[tokio::test]
async fn reports_a_process_exit() {
	let queue = DispatchQueue::new("dev.moq.audio.test", None);
	for watched in [true, false] {
		let mut child = child();
		let pid = child.id().cast_signed();
		let (state, mut rx) = live([pid]);

		let mut exit = watched.then(|| Exit::watch(pid, &state, &queue));
		drop(child.stdin.take());
		child.wait().unwrap();
		let _exit = exit.get_or_insert_with(|| Exit::watch(pid, &state, &queue));

		assert!(rx.recv().await.is_none());
		assert!(failure(&state).is_some());
	}
}

/// The stream stopping by itself ends the capture without an error.
#[tokio::test]
async fn a_stopped_stream_ends_cleanly() {
	let (state, mut rx) = live([]);
	state.lock().unwrap().stopped();
	assert!(rx.recv().await.is_none());
	assert!(failure(&state).is_none());
}
