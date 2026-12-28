use super::*;

fn validate(line: &str, directory: &Path) -> anyhow::Result<()> {
	let argv = line.split(' ').map(|arg| match arg.strip_prefix('@') {
		Some(name) => directory.join(name).into_os_string(),
		None => arg.into(),
	});
	Invocation::try_parse_from(std::iter::once("moq".into()).chain(argv))
		.unwrap()
		.validate()
}

/// No stage's metrics may land on a file any stage reads or writes, checked before one opens.
#[test]
fn metrics_spare_every_stages_files() {
	let directory = tempfile::tempdir().unwrap();
	let directory = directory.path();
	std::fs::create_dir(directory.join("recording")).unwrap();
	for name in ["a.wav", "b.wav", "live.m3u8", "recording/master.m3u8"] {
		std::fs::write(directory.join(name), name).unwrap();
	}
	for line in [
		"import raw --audio-file @a.wav --metrics @a.wav",
		"import --metrics @b.wav raw --audio-file @a.wav -- import raw --audio-file @b.wav",
		"import raw --audio-file @a.wav -- import raw --audio-file @b.wav --metrics @a.wav",
		"import --metrics @live.m3u8 hls @live.m3u8",
		"export --metrics @live.m3u8 ts -- import hls @live.m3u8",
		"export --metrics @out.mp4 mp4 --output @out.mp4",
		"export --metrics @recording/master.m3u8 hls --output @recording",
		"export --metrics @recording/new.ndjson hls --output @recording",
		"play --metrics @out.wav --output-audio @out.wav",
		"play --metrics @out.y4m --output-video @out.y4m",
	] {
		let err = validate(line, directory).expect_err(line).to_string();
		assert!(err.contains("must not overwrite a media file"), "{line}: {err}");
	}
	let shared = "import --metrics @m.ndjson raw --audio-file @a.wav -- export --metrics @m.ndjson ts";
	let err = validate(shared, directory).unwrap_err().to_string();
	assert!(err.contains("a --metrics file of its own"), "{err}");

	for line in [
		"import --metrics @a.ndjson raw --audio-file @a.wav -- import --metrics @b.ndjson raw --audio-file @b.wav",
		"import --metrics @a.ndjson hls https://example.com/live.m3u8",
		"export --metrics @recording.ndjson hls --output @recording",
		"export --metrics @a.ndjson mp4 --output @out.mp4",
	] {
		validate(line, directory).expect(line);
	}
	for name in ["a.wav", "b.wav", "live.m3u8", "recording/master.m3u8"] {
		assert_eq!(std::fs::read_to_string(directory.join(name)).unwrap(), name);
	}
}
