use super::*;

/// A last sample that failed is the run's error, in the summary as in the exit.
#[tokio::test(start_paused = true)]
async fn a_failed_last_sample_is_an_error() {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("play.ndjson");
	for (failed, expected) in [(true, "error"), (false, "ok")] {
		let mut file = metrics::Writer::create(&path, "play").unwrap();
		let sampled = match failed {
			true => Err(anyhow::anyhow!("lost events")),
			false => Ok(()),
		};
		let result = conclude(&mut file, sampled, "ok");
		assert_eq!(
			result.map_err(|err| err.to_string()).err().as_deref(),
			failed.then_some("lost events")
		);
		let written = std::fs::read_to_string(&path).unwrap();
		let summary: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
		assert_eq!(summary["status"], expected);
		assert_eq!(summary["schema"]["session"]["status"], expected);
	}
}
