use super::{Cli, Task};
use std::ffi::OsStr;

fn parse(words: &[&str]) -> Task {
	let argv = words.iter().map(OsStr::new).collect::<Vec<_>>();
	Cli::parse_from(&argv).unwrap().task
}

#[test]
fn parses_top_level_and_harness_commands() {
	assert!(matches!(parse(&["path"]), Task::Path));
	let Task::Harness(args) = parse(&[
		"harness", "reserve", "/tmp", "42", "run", "2", "--base", "5000", "--cursor", "5001", "--wanted", "5002",
	]) else {
		panic!("expected harness reserve")
	};
	let super::harness::Action::Reserve(reservation) = args.action else {
		panic!("expected reservation")
	};
	assert_eq!(reservation.count, 2);
	assert_eq!(reservation.base, 5000);
	assert_eq!(reservation.cursor, Some(5001));
	assert_eq!(reservation.wanted, Some(5002));

	assert!(matches!(
		parse(&["harness", "release", "run", "target-a", "target-b"]),
		Task::Harness(super::harness::Args {
			action: super::harness::Action::Release { .. }
		})
	));
	assert!(matches!(parse(&["harness", "port", "4500"]), Task::Harness(_)));
	assert!(matches!(parse(&["harness", "ca"]), Task::Harness(_)));
	assert!(matches!(parse(&["harness", "cert", "example"]), Task::Harness(_)));
	assert!(matches!(parse(&["harness", "localhost"]), Task::Harness(_)));
	assert!(matches!(parse(&["harness", "key"]), Task::Harness(_)));
	assert!(matches!(
		parse(&["harness", "wait", "https://localhost", "3"]),
		Task::Harness(_)
	));
	assert!(matches!(
		parse(&["harness", "owns", "42", "4500", "quic"]),
		Task::Harness(_)
	));
}

#[test]
fn parses_jobs_and_forwarded_arguments() {
	let Task::Jobs(args) = parse(&["jobs", "test", "changed.txt"]) else {
		panic!("expected jobs test")
	};
	assert!(matches!(args.pool, super::jobs::Pool::Test { args } if args == ["changed.txt"]));
	let Task::Jobs(args) = parse(&["jobs", "lint", "--", "-p", "foo"]) else {
		panic!("expected jobs lint")
	};
	assert!(matches!(args.pool, super::jobs::Pool::Lint { args } if args == ["-p", "foo"]));
	let Task::Jobs(args) = parse(&["jobs", "test", "--", "-changed.txt"]) else {
		panic!("expected forwarded jobs test")
	};
	assert!(matches!(args.pool, super::jobs::Pool::Test { args } if args == ["-changed.txt"]));
	let Task::Jobs(args) = parse(&["jobs", "lint", "--", "-p", "foo"]) else {
		panic!("expected forwarded jobs lint")
	};
	assert!(matches!(args.pool, super::jobs::Pool::Lint { args } if args == ["-p", "foo"]));
	#[cfg(unix)]
	{
		let Task::Harness(args) = parse(&["harness", "spawn", "--", "echo", "hello", "-n"]) else {
			panic!("expected forwarded harness spawn")
		};
		assert!(
			matches!(args.action, super::harness::Action::Spawn { program, args } if program == "echo" && args == ["hello", "-n"])
		);
		let Task::Harness(args) = parse(&["harness", "lock", "lock", "3", "42", "--", "echo", "-n"]) else {
			panic!("expected forwarded harness lock")
		};
		assert!(matches!(args.action, super::harness::Action::Lock { command, .. } if command == ["echo", "-n"]));
	}
}

#[test]
fn env_mutation_lint_caps_git_grep_threads() {
	let output = std::process::Command::new("bash")
		.args(["-euo", "pipefail", "-c", super::jobs::ENV_MUTATION])
		.env("GIT_TRACE2_EVENT", "2")
		.env("GIT_TRACE2_CONFIG_PARAMS", "grep.threads")
		.output()
		.unwrap();
	let trace = String::from_utf8_lossy(&output.stderr);
	assert!(output.status.success(), "{trace}");
	assert!(
		trace.contains(r#""scope":"command","param":"grep.threads","value":"8""#),
		"{trace}"
	);
}

#[test]
fn parses_sdk_actions_and_trailing_arguments() {
	let Task::Sdk(request) = parse(&["sdk", "stage", "--lang", "python", "--", "--locked"]) else {
		panic!("expected sdk request")
	};
	assert_eq!(request.action, "stage");
	assert_eq!(request.lang.as_deref(), Some("python"));
	assert_eq!(request.args, ["--locked"]);
	assert!(parse(&["sdk", "check"]).is_sdk());
}

trait IsSdk {
	fn is_sdk(&self) -> bool;
}

impl IsSdk for Task {
	fn is_sdk(&self) -> bool {
		matches!(self, Self::Sdk(_))
	}
}
