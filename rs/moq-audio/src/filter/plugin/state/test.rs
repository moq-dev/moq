use super::*;

#[test]
fn states_round_trip_through_bytes() {
	let clap = State::clap(b"gain").unwrap();
	let back = State::from_bytes(clap.as_bytes().to_vec()).unwrap();
	assert_eq!(back, clap);
	assert!(matches!(back.parts(), Parts::Clap(b"gain")));
	assert_eq!(back.standard(), Standard::Clap);

	let vst3 = State::vst3(b"component", b"controller").unwrap();
	let back = State::from_bytes(vst3.as_bytes().to_vec()).unwrap();
	assert_eq!(back.standard(), Standard::Vst3);
	let Parts::Vst3 { component, controller } = back.parts() else {
		panic!("a VST3 state");
	};
	assert_eq!((component, controller), (&b"component"[..], &b"controller"[..]));

	// Either part may be empty.
	let empty = State::vst3(b"", b"").unwrap();
	assert!(matches!(
		State::from_bytes(empty.as_bytes().to_vec()).unwrap().parts(),
		Parts::Vst3 {
			component: b"",
			controller: b""
		}
	));
}

/// Version 1 blobs as stored, built by hand so the encoder cannot drift from them.
#[test]
fn version_one_reads_as_stored() {
	let clap = b"moqp\x01\x00\x04\x00\x00\x00gain";
	assert_eq!(State::clap(b"gain").unwrap().as_bytes(), clap);
	assert!(matches!(
		State::from_bytes(&clap[..]).unwrap().parts(),
		Parts::Clap(b"gain")
	));

	let component = b"moqp\x01\x01\x04\x00\x00\x00comp\x00\x00\x00\x00";
	assert_eq!(State::vst3(b"comp", b"").unwrap().as_bytes(), component);
	assert_eq!(
		State::from_bytes(&component[..]).unwrap().parts(),
		Parts::Vst3 {
			component: b"comp",
			controller: b""
		}
	);

	let controller = b"moqp\x01\x01\x00\x00\x00\x00\x04\x00\x00\x00moqc";
	assert_eq!(State::vst3(b"", b"moqc").unwrap().as_bytes(), controller);
	assert_eq!(
		State::from_bytes(&controller[..]).unwrap().parts(),
		Parts::Vst3 {
			component: b"",
			controller: b"moqc"
		}
	);

	// A stream cut short, a missing stream, or anything after the last is refused.
	assert!(State::from_bytes(&clap[..clap.len() - 1]).is_err());
	assert!(State::from_bytes(&controller[..controller.len() - 1]).is_err());
	assert!(State::from_bytes(&component[..component.len() - 4]).is_err());
	let mut trailing = clap.to_vec();
	trailing.push(0);
	assert!(State::from_bytes(trailing).is_err());
}

#[test]
fn anything_else_is_refused() {
	let vst3 = State::vst3(b"component", b"controller").unwrap();
	let mut bytes = vst3.as_bytes().to_vec();

	// A component longer than what follows it.
	bytes[HEADER..HEADER + 4].copy_from_slice(&1000u32.to_le_bytes());
	assert!(State::from_bytes(bytes.clone()).is_err());

	// Not ours, a later version, an unknown standard, or cut off.
	assert!(State::from_bytes(&b"{\"gain\": 0.5}"[..]).is_err());
	let mut later = vst3.as_bytes().to_vec();
	later[MAGIC.len()] = VERSION + 1;
	assert!(State::from_bytes(later).is_err());
	let mut unknown = vst3.as_bytes().to_vec();
	unknown[MAGIC.len() + 1] = 9;
	assert!(State::from_bytes(unknown).is_err());
	assert!(State::from_bytes(vst3.as_bytes()[..HEADER + 2].to_vec()).is_err());
	assert!(State::from_bytes(&MAGIC[..]).is_err());

	// Too large to cross the pipe, whether read back or saved, by a byte.
	let largest = State::clap(&vec![0; MAX_STATE - HEADER - LENGTH]).unwrap();
	assert_eq!(largest.as_bytes().len(), MAX_STATE);
	assert!(State::from_bytes(largest.as_bytes().to_vec()).is_ok());
	assert!(State::clap(&vec![0; MAX_STATE - HEADER - LENGTH + 1]).is_err());
	let mut huge = largest.as_bytes().to_vec();
	huge.push(0);
	huge[HEADER..HEADER + LENGTH].copy_from_slice(&((MAX_STATE - HEADER - LENGTH + 1) as u32).to_le_bytes());
	assert!(State::from_bytes(huge).is_err());
}
