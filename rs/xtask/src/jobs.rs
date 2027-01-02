use crate::run;
use anyhow::{Context, Result, ensure};
use std::{env, fs, process::Command, sync::Mutex, thread};

/// Fails on a call that mutates the process environment. Git starts a thread per
/// CPU, which on a large host spend more time on locks than on the search.
pub(crate) const ENV_MUTATION: &str = r#"rc=0
git -c grep.threads=8 grep --untracked -nE '(^|[^[:alnum:]_])(set_var|remove_var)[[:space:]]*\(' -- 'rs/*.rs' || rc=$?
[[ $rc == 1 ]] || { echo 'Pass environment down or use test_env::Env' >&2; exit 1; }"#;

#[derive(usage_rs::Subcommands)]
pub(crate) enum Pool {
	Test {
		#[usage(trailing_var_arg, allow_hyphen_values)]
		args: Vec<String>,
	},
	Lint {
		#[usage(trailing_var_arg, allow_hyphen_values)]
		args: Vec<String>,
	},
}

#[derive(usage_rs::Args)]
pub(crate) struct Args {
	#[usage(subcommand)]
	pub(crate) pool: Pool,
}

impl Args {
	pub(crate) fn run(self) -> Result<()> {
		self.pool.run()
	}
}

/// What sh/gh/tooling-tests.py prints for these arguments.
fn tooling_tests<'a>(args: impl Iterator<Item = &'a str>) -> Result<String> {
	let output = Command::new("python3")
		.arg("sh/gh/tooling-tests.py")
		.args(args)
		.output()?;
	ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	Ok(String::from_utf8(output.stdout)?)
}

impl Pool {
	pub(crate) fn run(self) -> Result<()> {
		let budget = worker_budget()?;
		let default = match &self {
			Self::Test { .. } => budget.min(16),
			Self::Lint { .. } => budget,
		};
		let limit = caller_limit(default)?;
		let mut jobs = Vec::new();
		match self {
			Self::Test { args } => {
				ensure!(
					matches!(args.len(), 1 | 2),
					"jobs test takes a changed-file list or --all, then an optional group"
				);
				let list = tooling_tests(["--list"].into_iter().chain(args[1..].iter().map(String::as_str)))?;
				let mut lines: Vec<_> = list.lines().collect();
				let files = lines
					.iter()
					.flat_map(|line| line.split_whitespace())
					.filter(|word| word.contains(".test."))
					.map(|word| word.trim_start_matches("./"))
					.collect::<Vec<_>>();
				let selected = tooling_tests([args[0].as_str()].into_iter().chain(files.iter().copied()))?;
				let picked = selected.lines().collect::<std::collections::HashSet<_>>();
				eprintln!("gh test: running {} of {} test files", picked.len(), files.len());
				lines.retain(|line| {
					line.split_whitespace()
						.any(|word| picked.contains(word.trim_start_matches("./")))
				});
				if lines.is_empty() {
					return Ok(());
				}
				for line in lines {
					let mut words = line.split_whitespace();
					let mut command = Command::new(words.next().context("empty job")?);
					command.args(words);
					jobs.push(command);
				}
			}
			Self::Lint { args } => {
				let strict = env::var_os("CI_STRICT").is_some_and(|value| !value.is_empty());
				let changed = env::var_os("MOQ_CHANGED_FILES").map(|path| {
					fs::read_to_string(path)
						.expect("MOQ_CHANGED_FILES must name a readable path")
						.lines()
						.map(str::to_owned)
						.collect::<Vec<_>>()
				});
				let touches = |patterns: &[&str]| {
					changed.as_ref().is_none_or(|paths| {
						paths.iter().any(|path| {
							patterns.iter().any(|pattern| {
								if matches!(*pattern, "Cargo.toml" | "Cargo.lock") {
									path == *pattern || path.ends_with(&format!("/{pattern}"))
								} else {
									path == *pattern || path.starts_with(pattern)
								}
							})
						})
					})
				};
				let mut lint = |script: &str| {
					let mut cmd = Command::new("bash");
					cmd.args(["-euo", "pipefail", "-c", script, "lint"]).args(&args);
					jobs.push(cmd);
				};
				lint("python3 sh/rs/stats-docs.py");
				lint("python3 sh/protocol-registry.py");
				lint(ENV_MUTATION);
				if strict || touches(&[".rustfmt.toml", "rust-toolchain.toml", "flake.lock"]) {
					lint("cargo fmt --all --check");
				} else if changed.is_some() {
					lint("python3 sh/rs/rustfmt-changed.py");
				} else {
					lint("cargo fmt --all --check");
				}
				if strict || touches(&["fuzz/", ".rustfmt.toml", "rust-toolchain.toml", "flake.lock"]) {
					lint("rustfmt --check --edition 2024 fuzz/fuzz_targets/*/*.rs");
				}
				if strict {
					lint(r#"python3 sh/rs/c_char.py "$@""#);
				}
				lint("cargo shear --deny-warnings");
				lint("bash sh/rs/sort.sh --check");
				if strict
					|| touches(&[
						"Cargo.toml",
						"Cargo.lock",
						".config/hakari.toml",
						"flake.nix",
						"flake.lock",
					]) {
					lint(
						"cargo hakari generate --diff || { echo 'Regenerate with cargo hakari generate' >&2; exit 1; }",
					);
				}
				if strict || touches(&["fuzz/", "Cargo.toml", "Cargo.lock"]) {
					lint(
						"cp Cargo.lock fuzz/Cargo.lock && cargo metadata --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null",
					);
				}
				for check in ["hakari", "arch", "scan"] {
					lint(&format!("python3 sh/rs/{check}.py"));
				}
				if strict || touches(&["Cargo.toml", "Cargo.lock", "deny.toml", ".cargo/"]) {
					lint("just rs bans");
				}
				if strict || touches(&["Cargo.toml", "Cargo.lock", ".cargo/", ".github/workflows/"]) {
					lint("python3 sh/rs/crypto.py");
					lint("just rs crypto-features");
				}
			}
		}
		let workers = limit.min(jobs.len());
		let queue = Mutex::new(jobs.into_iter());
		thread::scope(|scope| {
			let mut workers_list = Vec::new();
			for _ in 0..workers {
				workers_list.push(scope.spawn(|| {
					let mut passed = true;
					loop {
						let Some(mut command) = queue.lock().unwrap().next() else {
							break;
						};
						if let Err(error) = run(&mut command) {
							eprintln!("{command:?}: {error}");
							passed = false;
						}
					}
					passed
				}));
			}
			ensure!(
				workers_list.into_iter().all(|worker| worker.join().unwrap()),
				"one or more jobs failed"
			);
			Ok(())
		})
	}
}

fn worker_budget() -> Result<usize> {
	if let Some(value) = env::var("QUEST_WORKERS").ok().filter(|s| !s.is_empty()) {
		let workers = value.parse().context("QUEST_WORKERS must be a positive integer")?;
		ensure!(workers > 0, "QUEST_WORKERS must be a positive integer");
		return Ok(workers);
	}
	let cpus = thread::available_parallelism()
		.context("could not determine available parallelism")?
		.get();
	if env::var("GITHUB_ACTIONS").is_ok_and(|value| value == "true")
		|| env::var("CHECK_DEDICATED_HOST").as_deref() == Ok("1")
	{
		Ok(cpus)
	} else {
		Ok(cpus.min(8))
	}
}

fn caller_limit(default: usize) -> Result<usize> {
	let limit = env::var("CHECK_TOOLING_JOBS")
		.ok()
		.filter(|s| !s.is_empty())
		.map(|value| value.parse().context("CHECK_TOOLING_JOBS must be a positive integer"))
		.transpose()?
		.unwrap_or(default);
	ensure!(limit > 0, "CHECK_TOOLING_JOBS must be a positive integer");
	Ok(limit)
}
