//! Media Foundation is loaded when a decoder first needs it, never imported, so a
//! binary linking moq-audio starts on Windows N without the Media Feature Pack.

use moq_audio::decode;

/// This test binary links moq-audio as any application does, so its import table
/// is what such an application's would carry from this crate.
#[test]
fn mfplat_is_loaded_at_runtime_not_imported() {
	let exe = std::env::current_exe().expect("test binary path");
	let image = std::fs::read(&exe).expect("read test binary");
	let imports = imported_dlls(&image);
	assert!(
		imports.iter().any(|dll| dll.eq_ignore_ascii_case("kernel32.dll")),
		"the import table parsed wrong: {imports:?}"
	);
	assert!(
		!imports.iter().any(|dll| dll.eq_ignore_ascii_case("mfplat.dll")),
		"mfplat.dll is a load-time import: {imports:?}"
	);

	// The runtime load still reaches Media Foundation's AAC decoder, for HE-AAC: a
	// 24 kHz stereo AAC-LC core with SBR to 48 kHz signaled backward-compatibly.
	let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 5 }, 48_000, 2);
	catalog.description = Some(bytes::Bytes::from_static(&[0x13, 0x10, 0x56, 0xE5, 0x98]));
	let decoder = decode::Decoder::new(&catalog, &decode::Config::new()).expect("open HE-AAC decoder");
	assert_eq!(decoder.name(), "mediafoundation");

	// Plain stereo AAC-LC stays on symphonia.
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	let decoder = decode::Decoder::new(&catalog, &decode::Config::new()).expect("open AAC-LC decoder");
	assert_eq!(decoder.name(), "symphonia");
}

/// The DLL names in a PE image's import directory (not its delay-load one).
fn imported_dlls(image: &[u8]) -> Vec<String> {
	let u16_at = |at: usize| u16::from_le_bytes(image[at..at + 2].try_into().unwrap()) as usize;
	let u32_at = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize;

	let pe = u32_at(0x3C);
	assert_eq!(&image[pe..pe + 4], b"PE\0\0", "not a PE image");
	let coff = pe + 4;
	let sections = u16_at(coff + 2);
	let optional = coff + 20;
	let directories = match u16_at(optional) {
		0x20B => optional + 112,
		0x10B => optional + 96,
		magic => panic!("unknown optional header magic {magic:#x}"),
	};
	let section_table = optional + u16_at(coff + 16);

	// The file offset an RVA maps to, through the section that holds it.
	let offset = |rva: usize| {
		(0..sections)
			.map(|index| section_table + index * 40)
			.find_map(|section| {
				let start = u32_at(section + 12);
				let size = u32_at(section + 8).max(u32_at(section + 16));
				(start..start + size)
					.contains(&rva)
					.then(|| rva - start + u32_at(section + 20))
			})
			.unwrap_or_else(|| panic!("RVA {rva:#x} is in no section"))
	};

	let mut dlls = Vec::new();
	let mut descriptor = offset(u32_at(directories + 8));
	loop {
		let name = u32_at(descriptor + 12);
		if name == 0 {
			break;
		}
		let start = offset(name);
		let len = image[start..]
			.iter()
			.position(|&byte| byte == 0)
			.expect("terminated DLL name");
		dlls.push(String::from_utf8_lossy(&image[start..start + len]).into_owned());
		descriptor += 20;
	}
	dlls
}
