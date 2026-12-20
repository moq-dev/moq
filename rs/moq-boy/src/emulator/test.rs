use super::*;

#[test]
fn overlapping_inputs_follow_their_viewers() {
	use Button::*;

	let mut emu = Emulator {
		gb: GameBoy::new(Some(GameBoyMode::Cgb)),
		// An empty ROM, as in GameBoy::load_rom_empty.
		rom: vec![0; 32 * 1024],
		viewers: Default::default(),
	};
	emu.reset().unwrap();
	emu.set_buttons("two", [B, A, Up].into());
	emu.set_buttons("one", [Start, A].into());
	assert_eq!(
		emu.viewer_buttons(),
		BTreeMap::from([("one".into(), vec![A, Start]), ("two".into(), vec![Up, A, B])])
	);
	assert_eq!(emu.pressed_buttons().into_iter().collect::<Vec<_>>(), [Up, A, B, Start]);

	emu.set_buttons("two", Default::default());
	assert_eq!(emu.viewer_buttons(), BTreeMap::from([("one".into(), vec![A, Start])]));
	assert_eq!(emu.pressed_buttons(), [A, Start].into());
	emu.viewer_left("one");
	assert!(emu.viewer_buttons().is_empty());

	emu.set_buttons("one", [Down].into());
	emu.reset().unwrap();
	assert!(emu.viewer_buttons().is_empty());
}
