use super::*;

#[test]
fn channels_map_both_ways() {
	// Same width round-trips exactly.
	let stereo = [0.1, 0.2, 0.3, 0.4];
	let mut planes = vec![Vec::new(), Vec::new()];
	deinterleave(&stereo, 2, &mut planes);
	assert_eq!(planes, vec![vec![0.1, 0.3], vec![0.2, 0.4]]);
	let mut out = [0.0; 4];
	interleave(&planes, 2, &mut out);
	assert_eq!(out, stereo);

	// Mono into a stereo plugin feeds both sides and averages back.
	let mono = [0.5, -0.5];
	deinterleave(&mono, 1, &mut planes);
	assert_eq!(planes, vec![vec![0.5, -0.5], vec![0.5, -0.5]]);
	let mut out = [0.0; 2];
	interleave(&planes, 1, &mut out);
	assert_eq!(out, mono);

	// Stereo into a mono plugin averages and feeds both sides back.
	let mut plane = vec![Vec::new()];
	deinterleave(&stereo, 2, &mut plane);
	assert_eq!(plane[0].len(), 2);
	assert!((plane[0][0] - 0.15).abs() < 1e-6);
	let mut out = [0.0; 4];
	interleave(&plane, 2, &mut out);
	assert_eq!(out[0], out[1]);

	assert!(check_channels(2, 2).is_ok());
	assert!(check_channels(1, 2).is_ok());
	assert!(check_channels(2, 1).is_ok());
	assert!(check_channels(6, 2).is_err());
}

/// A plugin whose editor is only its id, so a test can hand the main thread
/// tasks in whatever order a race would.
#[derive(Default)]
struct Fake {
	editor: Option<u64>,
	resized: Vec<(u32, u32)>,
}

struct Silent;

impl Audio for Silent {
	type Stopped = ();

	fn process(&mut self, _input: &[f32], _output: &mut [f32]) -> Result<(), String> {
		Ok(())
	}

	fn flush(&mut self) -> Result<(), String> {
		Ok(())
	}

	fn stop(self) {}
}

impl Plugin for Fake {
	type Audio = Silent;

	fn save(&mut self) -> Result<Option<State>, String> {
		Ok(None)
	}

	fn open_editor(&mut self, id: u64, _events: &mut Events) -> Result<(), String> {
		self.editor = Some(id);
		Ok(())
	}

	fn close_editor(&mut self) {
		self.editor = None;
	}

	fn editor_closed(&self) -> bool {
		false
	}

	fn resize(&mut self, width: u32, height: u32) {
		self.resized.push((width, height));
	}

	fn close(self, (): ()) {}
}

/// What the host answered, for a test to read back.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(bytes);
		Ok(bytes.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl Sink {
	/// The responses written since the last call.
	fn take(&self) -> Vec<Response> {
		let bytes = std::mem::take(&mut *self.0.lock().unwrap());
		let mut input = bytes.as_slice();
		std::iter::from_fn(|| Response::read(&mut input).unwrap()).collect()
	}
}

/// A close an earlier editor asked for, landing once the chain has closed it
/// and asked for the next, leaves the next one open.
#[test]
fn a_late_callback_from_an_earlier_editor_leaves_the_next_alone() {
	let mut plugin = Fake::default();
	let mut events = Events::new().unwrap();
	let (tasks, inbox) = mpsc::channel();
	let (work, _queue) = mpsc::channel();
	let sink = Sink::default();
	let output = Output(Mutex::new(Box::new(sink.clone())));
	let mut main = Main {
		plugin: &mut plugin,
		events: &mut events,
		inbox: &inbox,
		work: &work,
		output: &output,
		name: "Fake".into(),
		editor: None,
	};
	// Each turn takes one queued task; none waits on the event loop.
	let turn = |main: &mut Main<'_, Fake>, task: Task| {
		tasks.send(task).unwrap();
		assert!(!main.turn().unwrap());
	};

	turn(&mut main, Task::OpenEditor(0));
	assert_eq!(sink.take(), [Response::EditorOpened { id: 0, error: None }]);
	turn(&mut main, Task::CloseEditor(0));
	turn(&mut main, Task::OpenEditor(1));
	turn(&mut main, Task::EditorClosed(0));
	turn(
		&mut main,
		Task::Resize {
			id: 0,
			width: 1,
			height: 1,
		},
	);
	assert_eq!(main.editor, Some(1));
	assert_eq!(main.plugin.editor, Some(1));
	assert!(main.plugin.resized.is_empty());
	assert_eq!(sink.take(), [Response::EditorOpened { id: 1, error: None }]);

	turn(
		&mut main,
		Task::Resize {
			id: 1,
			width: 2,
			height: 2,
		},
	);
	assert_eq!(main.plugin.resized, [(2, 2)]);
	turn(&mut main, Task::EditorClosed(1));
	assert_eq!(main.editor, None);
	assert_eq!(main.plugin.editor, None);
	assert_eq!(sink.take(), [Response::EditorClosed { id: 1 }]);
}
