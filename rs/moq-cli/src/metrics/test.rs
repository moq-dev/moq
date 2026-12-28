use super::*;

fn summary(path: &Path) -> serde_json::Value {
	let written = std::fs::read_to_string(path).unwrap();
	serde_json::from_str(written.lines().last().expect("a summary")).unwrap()
}

/// What a writer dropped now would report.
fn dropped(lifecycle: &Lifecycle) -> String {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("out.ndjson");
	let mut writer = Writer::create(&path, "import").unwrap();
	writer.set_lifecycle(lifecycle.clone());
	drop(writer);
	summary(&path)["status"].as_str().unwrap().into()
}

/// A failure outranks a signal whichever comes first, and only a failure drops a stage that is
/// still being set up.
#[tokio::test(start_paused = true)]
async fn a_failure_outranks_a_signal() {
	let lifecycle = Lifecycle::default();
	assert_eq!(dropped(&lifecycle), "error");
	lifecycle.started();
	assert_eq!(lifecycle.status(&Ok(())), "ok");
	assert_eq!(dropped(&lifecycle), "aborted");
	lifecycle.abort();
	assert_eq!(lifecycle.status(&Ok(())), "aborted");
	assert_eq!(dropped(&lifecycle), "aborted");
	lifecycle.fail();
	lifecycle.abort();
	assert_eq!(lifecycle.status(&Ok(())), "error");
	assert_eq!(dropped(&lifecycle), "error");
}

/// The totals that move with the update ending a rendition still reach the summary.
#[test]
fn totals_outlive_the_rendition() {
	let mut media = Media::default();
	let mut stats = moq_watch::Stats::default();
	stats.trimmed = Duration::from_millis(5);
	media.update(stats.clone(), None);
	assert!(media.audio.is_none(), "nothing has played");

	media.audio = Some(Audio {
		rendition: Some("audio".into()),
		..Default::default()
	});
	stats.trimmed = Duration::from_millis(20);
	(stats.skips, stats.underruns) = (2, 3);
	stats.accelerated = Duration::from_millis(40);
	media.update(stats, None);
	let audio = media.audio.unwrap();
	assert_eq!(audio.rendition.as_deref(), Some("audio"));
	assert_eq!((audio.skips, audio.underruns), (2, 3));
	assert_eq!((audio.trimmed, audio.accelerated), (20.0, 40.0));
}

#[test]
fn metrics_never_share_a_file() {
	let directory = tempfile::tempdir().unwrap();
	let path = |name: &str| directory.path().join(name);
	let (media, other, absent) = (path("in.wav"), path("other.ndjson"), path("out.mp4"));
	std::fs::write(&media, "media").unwrap();
	std::fs::write(&other, "metrics").unwrap();
	std::fs::hard_link(&media, path("hard.wav")).unwrap();

	check_paths(&[&other, &path("new.ndjson")], &[&media, &absent]).unwrap();
	// Media whose directory is missing collides with nothing, and fails when it is opened.
	check_paths(&[&other], &[&path("missing/in.wav")]).unwrap();

	let refused = |metrics: &[&Path], media: &[&Path]| check_paths(metrics, media).unwrap_err().to_string();
	let dotted = directory.path().join(".").join("out.mp4");
	for (metrics, media) in [
		(&media, &media),
		(&path("hard.wav"), &media),
		(&absent, &absent),
		(&dotted, &absent),
	] {
		let err = refused(&[metrics], &[media]);
		assert!(err.contains("must not overwrite a media file"), "{err}");
	}
	for shared in [&other, &absent] {
		let err = refused(&[shared, shared], &[]);
		assert!(err.contains("a --metrics file of its own"), "{err}");
	}
	assert!(refused(&[directory.path()], &[]).contains("not a regular file"));
	assert_eq!(std::fs::read_to_string(&media).unwrap(), "media");
	assert!(!absent.exists());
}

/// A link reaches the file it names, even one not created yet, and a loop reaches none.
#[cfg(unix)]
#[test]
fn metrics_links_are_followed() {
	use std::os::unix::fs::symlink;

	let directory = tempfile::tempdir().unwrap();
	let path = |name: &str| directory.path().join(name);
	std::fs::write(path("in.wav"), "media").unwrap();
	symlink("in.wav", path("existing")).unwrap();
	symlink("out.mp4", path("dangling")).unwrap();
	symlink("dangling", path("chained")).unwrap();
	symlink("loop", path("loop")).unwrap();

	assert!(check_paths(&[&path("existing")], &[&path("in.wav")]).is_err());
	assert!(check_paths(&[&path("dangling")], &[&path("out.mp4")]).is_err());
	assert!(check_paths(&[&path("chained")], &[&path("out.mp4")]).is_err());
	check_paths(&[&path("loop")], &[&path("in.wav")]).unwrap();
}
