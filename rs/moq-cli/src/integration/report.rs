//! `moq import --report` over a real relay, read back through the `export report` sink:
//! each report counts what the import carried.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use moq_mux::container::ts;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout};

const TIMEOUT: Duration = Duration::from_secs(30);
/// Five seconds of HEVC and Opus at a constant 400 kb/s.
const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
/// Past the two seconds of PCR a live TS catalog waits for.
const HALF: usize = CLIP.len() / 2;

use super::Relay;

fn moq(relay: &Relay, broadcast: &str, args: &[&str]) -> tokio::process::Command {
	let mut command = super::moq();
	command
		.args(relay.connect())
		.args(["--broadcast", broadcast])
		.args(args);
	command
}

/// Start `moq export <sink>` on `broadcast`, reading the JSON lines it prints.
fn spawn_sink(relay: &Relay, broadcast: &str, sink: &str) -> (Child, Lines<BufReader<ChildStdout>>) {
	let mut child = moq(relay, broadcast, &["export", sink])
		.stdout(Stdio::piped())
		.spawn()
		.expect("spawn the sink");
	let lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
	(child, lines)
}

/// The next line the sink prints, or `None` once it exits.
async fn next<T: serde::de::DeserializeOwned>(lines: &mut Lines<BufReader<ChildStdout>>) -> Option<T> {
	let line = kio::clock::timeout(TIMEOUT, lines.next_line())
		.await
		.expect("the sink printed nothing")
		.expect("read the sink");
	line.map(|line| serde_json::from_str(&line).unwrap_or_else(|err| panic!("`{line}` is not a report: {err}")))
}

async fn wait(child: &mut Child) -> std::process::ExitStatus {
	kio::clock::timeout(TIMEOUT, child.wait())
		.await
		.expect("moq never exited")
		.expect("wait for moq")
}

/// What a TS import of `clip` writes to each rendition, and its MPEG-TS counters, from an
/// in-process import.
fn written(clip: &[u8]) -> (BTreeMap<String, hang::stats::Rendition>, ts::stats::Snapshot) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config =
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<ts::Ext>::default());
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut import = ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(clip, None).unwrap();
	let import = import.finish().unwrap();
	(catalog.stats(), import.stats())
}

/// Each elementary stream's access units, by PID.
fn units(mpegts: &ts::stats::Snapshot) -> BTreeMap<u16, u64> {
	mpegts.streams.iter().map(|(pid, row)| (*pid, row.units)).collect()
}

/// Every TR 101 290 counter, PSI CRC error, and per-PID loss reads zero.
fn assert_clean(mpegts: &ts::stats::Snapshot) {
	let mut stream = mpegts.clone();
	stream.streams.clear();
	assert_eq!(
		stream,
		ts::stats::Snapshot::default(),
		"a stream-wide error was counted"
	);
	for (pid, row) in &mpegts.streams {
		let lost = [
			row.resyncs,
			row.discarded,
			row.unconfirmed,
			row.damaged,
			row.continuity_count_error,
			row.transport_error,
			row.pts_error,
		];
		assert_eq!(lost, [0; 7], "PID {pid} counted a loss: {row:?}");
	}
}

/// Each PID's access units in `first` fell short of `last`'s: the rows advance while it runs.
/// An SI row counts only the sections the program clock could not place, so it has none.
fn assert_advancing(first: &ts::stats::Snapshot, last: &ts::stats::Snapshot) {
	assert!(!last.streams.is_empty(), "no elementary stream reported");
	let first = units(first);
	for (pid, units) in units(last) {
		if last.streams[&pid].track == ".si" {
			continue;
		}
		let before = first.get(&pid).copied().unwrap_or(0);
		assert!(before < units, "PID {pid}: {before} access units, then {units}");
	}
}

/// The reports an import names in its catalog count each rendition and elementary stream while
/// it runs, and its last report holds what the import wrote in full, with every TR 101 290
/// counter at zero on a clean clip.
#[tokio::test]
async fn import_reports_count_what_each_rendition_wrote() {
	let relay = Relay::start(moq_relay::test_config()).await;
	let (expected, health) = written(CLIP);
	assert_eq!(expected.len(), 2, "the clip carries video and audio: {expected:?}");
	assert_clean(&health);

	let mut import = moq(&relay, "demo", &["import", "--report", "--linger", "500ms", "ts"])
		.stdin(Stdio::piped())
		.spawn()
		.expect("spawn the import");
	let mut stdin = import.stdin.take().expect("stdin");
	let (mut sink, mut lines) = spawn_sink(&relay, "demo", "report");
	let (mut health_sink, mut grades) = spawn_sink(&relay, "demo", "health");

	// Hold stdin open until both sinks have seen a full sampling interval.
	// MPEG-TS counters are sampled on the first read after each interval.
	stdin.write_all(&CLIP[..HALF]).await.unwrap();
	let mut reports: Vec<hang::stats::Snapshot<ts::stats::Report>> =
		vec![next(&mut lines).await.expect("a report mid-import")];
	let first = next::<serde_json::Value>(&mut grades).await.expect("first grade");
	assert_eq!(first["role"], "publisher");
	assert!(first.get("interval").is_none(), "no previous report");
	let second = next::<serde_json::Value>(&mut grades).await.expect("second grade");
	assert_eq!(second["role"], "publisher");
	assert!(second.get("interval").is_some(), "expected a diff");
	let tail = HALF + 188 * 40;
	stdin.write_all(&CLIP[HALF..tail]).await.unwrap();
	while reports.last().unwrap().ext.mpegts.is_none() {
		reports.push(next(&mut lines).await.expect("mid-import TS counters"));
	}
	stdin.write_all(&CLIP[tail..]).await.unwrap();
	drop(stdin);
	assert!(wait(&mut health_sink).await.success());
	while let Some(report) = next(&mut lines).await {
		reports.push(report);
	}
	assert!(wait(&mut import).await.success());
	assert!(wait(&mut sink).await.success(), "the sink ends with the broadcast");

	let last = reports.last().unwrap();
	assert_eq!(last.renditions, expected, "the last report holds everything written");
	let (first, written) = (&reports[0].renditions, &last.renditions);
	assert!(
		!first.is_empty()
			&& first
				.iter()
				.all(|(name, rendition)| rendition.frames < written[name].frames),
		"the first report counts half the clip: {first:?}"
	);
	assert!(
		reports.iter().any(|report| report.transport.rtt.is_some()),
		"the import reports its connection"
	);
	assert!(
		reports.iter().any(|report| report.transport.sent_bytes.is_some()),
		"the import reports the bytes its connection sent"
	);
	assert_eq!(last.transport.transport, Some(hang::stats::TransportKind::WebTransport));
	assert!(last.transport.credit_stalls.is_some());
	assert!(last.transport.credit_stalled.is_some());

	let mpegts = last.ext.mpegts.as_ref().expect("a TS import reports its counters");
	assert_clean(mpegts);
	assert_eq!(units(mpegts), units(&health), "the last report holds every access unit");
	let first = reports.iter().find_map(|report| report.ext.mpegts.as_ref()).unwrap();
	assert_advancing(first, mpegts);
	assert!(
		reports.iter().all(|report| report.ext.release.is_none()),
		"an import has no release clock"
	);
}

/// A sink that joins once the import has finished, while it lingers, still reads its final
/// counts.
#[tokio::test]
async fn a_late_sink_reads_the_final_report() {
	let relay = Relay::start(moq_relay::test_config()).await;
	let (expected, health) = written(CLIP);

	// The test owns the publisher until it reads the report. Start one deadline before
	// EOF so the import's linger cannot expire inside the sink's time budget.
	let linger = format!("{}s", TIMEOUT.as_secs());
	let mut import = moq(&relay, "demo", &["import", "--report", "--linger", &linger, "ts"])
		// Readiness is an INFO event, independent of the invoking shell's filter.
		.env("RUST_LOG", "info")
		.stdin(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("spawn the import");
	let mut stdin = import.stdin.take().expect("stdin");
	stdin.write_all(CLIP).await.expect("write stdin");
	let deadline = kio::clock::now().checked_add(TIMEOUT).unwrap();
	drop(stdin);
	let mut stderr = BufReader::new(import.stderr.take().expect("stderr")).lines();
	let ended = kio::clock::timeout_at(deadline, async {
		while let Some(line) = stderr.next_line().await.expect("read the import's stderr") {
			if line.contains("input ended") {
				return;
			}
		}
		panic!("the import exited before its input ended");
	});
	ended.await.expect("the import never reached the end of its input");

	let (mut sink, mut lines) = spawn_sink(&relay, "demo", "report");
	let report: hang::stats::Snapshot<ts::stats::Report> = kio::clock::timeout_at(deadline, next(&mut lines))
		.await
		.expect("the sink did not read the report during the linger")
		.expect("the final report");
	assert_eq!(report.renditions, expected);
	assert_eq!(report.ext.mpegts.as_ref().map(units), Some(units(&health)));
	sink.kill().await.unwrap();
	import.kill().await.unwrap();
}
