use super::*;
use crate::filter::plugin::host::Harness;

fn setup(channels: u32) -> Setup {
	Setup {
		sample_rate: 48_000,
		channels,
		max_frames: 64,
	}
}

/// Open a test plugin, failing with the host's message.
fn open_test(id: Option<&str>, channels: u32, state: Option<&State>) -> Result<Opened<Clap>, String> {
	let harness = Harness::new();
	open(
		&super::super::test_plugins(),
		id,
		&setup(channels),
		state,
		&harness.context,
	)
}

fn close(opened: Opened<Clap>) {
	let Opened { plugin, audio, .. } = opened;
	plugin.close(audio.stop());
}

#[test]
fn half_halves_stereo_and_mono() {
	let mut opened = open_test(Some("dev.moq.test.half"), 2, None).unwrap();
	assert!(!opened.name.is_empty());
	let input = [0.5, -1.0, 0.25, 1.0, 0.0, 0.75];
	let mut output = [9.0; 6];
	opened.audio.process(&input, &mut output).unwrap();
	assert_eq!(output, input.map(|sample| sample * 0.5));
	close(opened);

	// A mono source feeds both sides of the stereo plugin and averages back.
	let mut opened = open_test(Some("dev.moq.test.half"), 1, None).unwrap();
	let input = [0.5, -1.0, 0.25];
	let mut output = [9.0; 3];
	opened.audio.process(&input, &mut output).unwrap();
	assert_eq!(output, input.map(|sample| sample * 0.5));
	close(opened);
}

#[test]
fn unknown_id_lists_the_ids() {
	let Err(error) = open_test(Some("dev.moq.test.missing"), 2, None) else {
		panic!("opened a plugin that does not exist");
	};
	assert!(error.contains("dev.moq.test.half"), "{error}");
	assert!(error.contains("dev.moq.test.crash"), "{error}");
}

#[test]
fn no_id_picks_the_first() {
	let mut opened = open_test(None, 2, None).unwrap();
	let mut output = [0.0; 2];
	opened.audio.process(&[1.0, -1.0], &mut output).unwrap();
	assert_eq!(output, [0.5, -0.5]);
	close(opened);
}

#[test]
fn state_loads_and_saves() {
	let mut opened = open_test(Some("dev.moq.test.half"), 2, None).unwrap();
	let saved = opened.plugin.save().unwrap().expect("the plugin keeps settings");
	assert_eq!(saved.parts(), Parts::Clap(&0.5f32.to_le_bytes()));
	close(opened);

	let quarter = State::clap(&0.25f32.to_le_bytes()).unwrap();
	let mut opened = open_test(Some("dev.moq.test.half"), 2, Some(&quarter)).unwrap();
	let mut output = [0.0; 2];
	opened.audio.process(&[1.0, -1.0], &mut output).unwrap();
	assert_eq!(output, [0.25, -0.25]);
	assert_eq!(opened.plugin.save().unwrap(), Some(quarter));
	close(opened);
}

#[test]
fn refused_state_fails_to_open() {
	let loud = State::clap(&2.0f32.to_le_bytes()).unwrap();
	let Err(error) = open_test(Some("dev.moq.test.half"), 2, Some(&loud)) else {
		panic!("opened with a gain out of range");
	};
	assert!(error.contains("refused"), "{error}");

	// A plugin that keeps no settings cannot take any.
	let quarter = State::clap(&0.25f32.to_le_bytes()).unwrap();
	let Err(error) = open_test(Some("dev.moq.test.delay"), 2, Some(&quarter)) else {
		panic!("a plugin without settings took some");
	};
	assert!(error.contains("keeps no settings"), "{error}");
}

#[test]
fn plugin_without_settings_saves_none() {
	let mut opened = open_test(Some("dev.moq.test.delay"), 2, None).unwrap();
	assert_eq!(opened.plugin.save().unwrap(), None);
	close(opened);
}

/// What the plugin says of its editor carries the id of the one it was
/// opened as, and goes nowhere once that one has closed.
#[test]
fn editor_callbacks_carry_their_editor() {
	let harness = Harness::new();
	let Opened { plugin, audio, .. } = open(
		&super::super::test_plugins(),
		Some("dev.moq.test.half"),
		&setup(2),
		None,
		&harness.context,
	)
	.unwrap();
	let call = |plugin: &Clap| {
		plugin.instance.access_shared_handler(|shared| {
			shared.closed(false);
			let _ = shared.request_resize(GuiSize { width: 4, height: 3 });
		});
	};
	call(&plugin);
	plugin.tag(Some(7));
	call(&plugin);
	plugin.tag(None);
	call(&plugin);
	let tasks: Vec<Task> = harness.tasks.try_iter().collect();
	assert!(
		matches!(
			tasks[..],
			[
				Task::EditorClosed(7),
				Task::Resize {
					id: 7,
					width: 4,
					height: 3
				}
			]
		),
		"{tasks:?}"
	);
	plugin.close(audio.stop());
}
