//! Typed check of `moq export echo` output, for the media harness's feedback case.
//!
//! Reads `export echo` lines on stdin and parses each feedback payload as
//! [`hang::echo::Snapshot`], so a break between the browser's writer and Rust's schema fails here
//! rather than in a JavaScript reading of the raw JSON. Exits once two snapshots from BROADCAST
//! report every RENDITION decoding, each with frames received and decoded advancing between them.
//! Serde defaults a missing counter to zero, so a renamed field never reports decoding.
use anyhow::{Context, ensure};
use tokio::io::AsyncBufReadExt;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().skip(1).collect();
	let [broadcast, renditions @ ..] = args.as_slice() else {
		anyhow::bail!("usage: interop-echo BROADCAST RENDITION...");
	};
	ensure!(!renditions.is_empty(), "usage: interop-echo BROADCAST RENDITION...");

	let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
	let mut first: Option<hang::echo::Snapshot> = None;
	while let Some(line) = lines.next_line().await? {
		// One `{"broadcast", "feedback"}` object per line.
		let mut line: serde_json::Value =
			serde_json::from_str(&line).with_context(|| format!("not an export echo line: {line}"))?;
		ensure!(
			line["broadcast"].as_str() == Some(broadcast),
			"unexpected feedback broadcast: {}",
			line["broadcast"]
		);
		let snapshot: hang::echo::Snapshot =
			serde_json::from_value(line["feedback"].take()).context("feedback is not a hang echo snapshot")?;

		// The first lines can predate the first decoded frame; count only snapshots naming every rendition.
		let decoding = renditions
			.iter()
			.all(|id| snapshot.renditions.get(id).is_some_and(|r| r.decoded > 0));
		if !decoding {
			continue;
		}
		let Some(before) = &first else {
			first = Some(snapshot);
			continue;
		};
		let advanced = renditions.iter().all(|id| {
			let (before, after) = (&before.renditions[id], &snapshot.renditions[id]);
			after.frames > before.frames && after.decoded > before.decoded
		});
		if !advanced {
			// Snapshots arrive about once a second; a pair can straddle a quiet moment.
			continue;
		}
		let summary: Vec<_> = renditions
			.iter()
			.map(|id| format!("{id} {} decoded", snapshot.renditions[id].decoded))
			.collect();
		println!("{broadcast} reported {}", summary.join(", "));
		return Ok(());
	}
	anyhow::bail!("export echo ended before two advancing snapshots from {broadcast}")
}
