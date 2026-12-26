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

#[test]
fn audio_is_scaled_to_16_bit_pcm() {
	let mut emu = Emulator {
		gb: GameBoy::new(Some(GameBoyMode::Cgb)),
		rom: vec![0; 32 * 1024],
		viewers: Default::default(),
	};
	emu.reset().unwrap();

	// Play a full-volume tone on channel 1: sound on, 50% duty, volume 15, trigger.
	for (register, value) in [
		(0xff26, 0x80),
		(0xff11, 0x80),
		(0xff12, 0xf0),
		(0xff13, 0),
		(0xff14, 0x87),
	] {
		emu.gb.write_memory(register, value);
	}
	emu.audio_samples();
	emu.tick();
	let samples = emu.audio_samples();
	let peak = samples.iter().map(|sample| sample.unsigned_abs()).max().unwrap();
	// One of four channels swings by 15 of the web player's 100 full scale.
	assert!((3_000..=5_000).contains(&peak), "peak {peak}");

	// All four channels at full volume fit, and anything louder saturates instead of wrapping.
	emu.gb.apu().audio_buffer_mut().extend([60, -60, 101, -101]);
	assert_eq!(emu.audio_samples(), [19_620, -19_620, i16::MAX, i16::MIN]);
	assert!(emu.audio_samples().is_empty());
}
