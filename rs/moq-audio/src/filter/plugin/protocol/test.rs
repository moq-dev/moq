use super::*;

#[test]
fn messages_round_trip() {
	let requests = [
		Request::Open {
			standard: Standard::Vst3,
			path: PathBuf::from("/plugins/Gain.vst3"),
			id: Some("ABCD".into()),
			sample_rate: 48_000,
			channels: 2,
			max_frames: 4800,
			state: Some(State::vst3(b"component", b"controller").unwrap()),
		},
		Request::Open {
			standard: Standard::Clap,
			path: PathBuf::from("gain.clap"),
			id: None,
			sample_rate: 44_100,
			channels: 1,
			max_frames: 441,
			state: None,
		},
		Request::Process {
			seq: 7,
			samples: vec![0.5, -0.25, 1.0],
		},
		Request::OpenEditor { id: 3 },
		Request::CloseEditor { id: 3 },
		Request::Save { id: 4 },
	];
	let mut bytes = Vec::new();
	for request in &requests {
		request.write(&mut bytes).unwrap();
	}
	let mut input = bytes.as_slice();
	for request in requests {
		assert_eq!(Request::read(&mut input).unwrap(), Some(request));
	}
	assert_eq!(Request::read(&mut input).unwrap(), None);

	let responses = [
		Response::Opened {
			name: "Gain".into(),
			latency: 64,
		},
		Response::Processed {
			seq: 3,
			samples: vec![0.0; 960],
		},
		Response::State {
			id: 4,
			part: b"quieter".to_vec(),
		},
		Response::StateEnd { id: 4, error: None },
		Response::StateEnd {
			id: 5,
			error: Some("refused".into()),
		},
		Response::EditorOpened { id: 1, error: None },
		Response::EditorOpened {
			id: 2,
			error: Some("no editor".into()),
		},
		Response::EditorClosed { id: 1 },
		Response::Failed {
			message: "no audio ports".into(),
		},
	];
	let mut bytes = Vec::new();
	for response in &responses {
		response.write(&mut bytes).unwrap();
	}
	let mut input = bytes.as_slice();
	for response in responses {
		assert_eq!(Response::read(&mut input).unwrap(), Some(response));
	}
	assert_eq!(Response::read(&mut input).unwrap(), None);
}

#[test]
fn hostile_lengths_are_refused_before_allocating() {
	let mut bytes = vec![PROCESSED];
	bytes.extend_from_slice(&1u64.to_le_bytes());
	bytes.extend_from_slice(&u32::MAX.to_le_bytes());
	assert!(Response::read(&mut bytes.as_slice()).is_err());

	let mut bytes = vec![FAILED];
	bytes.extend_from_slice(&u32::MAX.to_le_bytes());
	assert!(Response::read(&mut bytes.as_slice()).is_err());

	// A state part past the bound.
	let mut bytes = vec![STATE];
	bytes.extend_from_slice(&1u64.to_le_bytes());
	bytes.extend_from_slice(&u32::MAX.to_le_bytes());
	assert!(Response::read(&mut bytes.as_slice()).is_err());

	// A state to load past the bound, or one that is not a state at all.
	let open = |state: &[u8]| {
		let mut bytes = vec![OPEN, Standard::Clap.tag()];
		bytes.extend_from_slice(&1u32.to_le_bytes());
		bytes.push(b'p');
		bytes.push(0);
		for value in [48_000u32, 2, 480] {
			bytes.extend_from_slice(&value.to_le_bytes());
		}
		bytes.push(1);
		bytes.extend_from_slice(state);
		bytes
	};
	assert!(Request::read(&mut open(&u32::MAX.to_le_bytes()).as_slice()).is_err());
	let mut junk = 4u32.to_le_bytes().to_vec();
	junk.extend_from_slice(b"junk");
	assert!(Request::read(&mut open(&junk).as_slice()).is_err());

	// A flag that is neither.
	assert!(Response::read(&mut [EDITOR_OPENED, 1, 0, 0, 0, 0, 0, 0, 0, 2].as_slice()).is_err());

	assert!(Response::read(&mut [99u8].as_slice()).is_err());
	// A message cut off midway is an error, not a clean end.
	assert!(Response::read(&mut [PROCESSED, 1, 2].as_slice()).is_err());
}

#[test]
fn long_failures_are_truncated_to_what_the_reader_accepts() {
	let message = "é".repeat(MAX_STRING);
	let mut bytes = Vec::new();
	Response::Failed { message }.write(&mut bytes).unwrap();
	let Some(Response::Failed { message }) = Response::read(&mut bytes.as_slice()).unwrap() else {
		panic!("a failure");
	};
	assert!(message.len() <= MAX_STRING);
}
