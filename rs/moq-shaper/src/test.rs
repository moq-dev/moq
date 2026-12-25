use super::{Args, Cli, JitterModel};
use std::ffi::OsStr;

fn parse(words: &[&str]) -> Args {
	let argv = words.iter().map(OsStr::new).collect::<Vec<_>>();
	Cli::parse_from(&argv).unwrap().args
}

#[test]
fn parses_every_flag_and_value() {
	let args = parse(&[
		"--listen",
		"127.0.0.1:4000",
		"--target",
		"127.0.0.1:5000",
		"--seed",
		"7",
		"--profile",
		"cubic",
	]);
	assert_eq!(args.listen.to_string(), "127.0.0.1:4000");
	assert_eq!(args.target.to_string(), "127.0.0.1:5000");
	assert_eq!(args.seed, Some(7));
	assert_eq!(args.profile.as_deref(), Some("cubic"));

	let args = parse(&[
		"--listen",
		"127.0.0.1:4000",
		"--target",
		"127.0.0.1:5000",
		"--delay",
		"2ms",
		"--jitter",
		"1ms",
		"--jitter-model",
		"gaussian",
		"--loss",
		"0.1",
		"--reorder",
		"0.2",
		"--rate",
		"1000",
		"--burst",
		"2000",
		"--queue",
		"3ms",
		"--batch",
		"4",
		"--batch-window",
		"5ms",
		"--shared",
		"--report",
		"report.json",
		"--report-interval",
		"1s",
	]);
	assert_eq!(args.delay.as_ref(), &std::time::Duration::from_millis(2));
	assert_eq!(args.jitter.as_ref(), &std::time::Duration::from_millis(1));
	assert!(matches!(args.jitter_model, Some(JitterModel::Gaussian)));
	assert_eq!(args.loss, 0.1);
	assert_eq!(args.reorder, 0.2);
	assert_eq!(args.rate, Some(1000));
	assert_eq!(args.burst, 2000);
	assert_eq!(args.queue.as_ref(), &std::time::Duration::from_millis(3));
	assert_eq!(args.batch, Some(4));
	assert_eq!(
		args.batch_window.unwrap().as_ref(),
		&std::time::Duration::from_millis(5)
	);
	assert!(args.shared);
	assert_eq!(args.report.unwrap(), std::path::PathBuf::from("report.json"));
	assert_eq!(
		args.report_interval.unwrap().as_ref(),
		&std::time::Duration::from_secs(1)
	);
}

#[test]
fn defaults_and_relationships_match_clap_contract() {
	let args = parse(&["--listen", "127.0.0.1:4000", "--target", "127.0.0.1:5000"]);
	assert_eq!(args.delay.as_ref(), &std::time::Duration::ZERO);
	assert_eq!(args.jitter.as_ref(), &std::time::Duration::ZERO);
	assert_eq!(args.jitter_model, None);
	assert_eq!(args.loss, 0.0);
	assert_eq!(args.reorder, 0.0);
	assert_eq!(args.burst, 1500);
	assert_eq!(args.queue.as_ref(), &std::time::Duration::from_millis(100));
	assert!(!args.shared);

	assert!(
		Cli::parse_from(&[
			OsStr::new("--listen"),
			OsStr::new("127.0.0.1:4000"),
			OsStr::new("--target"),
			OsStr::new("127.0.0.1:5000"),
			OsStr::new("--profile"),
			OsStr::new("x"),
			OsStr::new("--delay"),
			OsStr::new("1ms"),
		])
		.is_err()
	);
	assert!(
		Cli::parse_from(&[
			OsStr::new("--listen"),
			OsStr::new("127.0.0.1:4000"),
			OsStr::new("--target"),
			OsStr::new("127.0.0.1:5000"),
			OsStr::new("--burst"),
			OsStr::new("1"),
		])
		.is_err()
	);
}
