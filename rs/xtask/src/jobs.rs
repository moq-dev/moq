use crate::run;
use anyhow::{Context, Result, ensure};
use std::{
	env, fs,
	path::Path,
	process::{Command, Stdio},
	sync::Mutex,
	thread,
};

#[derive(clap::Subcommand)]
pub(crate) enum Pool {
	Check,
	StandaloneLocks {
		#[arg(long)]
		check: bool,
	},
	Test {
		#[arg(allow_hyphen_values = true)]
		changed: String,
	},
	Lint {
		#[arg(allow_hyphen_values = true)]
		args: Vec<String>,
	},
}

impl Pool {
	pub(crate) fn run(self) -> Result<()> {
		let mut limit = usize::MAX;
		let mut jobs = Vec::new();
		match self {
			Self::Check | Self::Test { .. } => {
				let test = matches!(self, Self::Test { .. });
				let list = fs::read_to_string(if test { "sh/gh/test.txt" } else { "sh/gh/check.txt" })?;
				let mut lines: Vec<_> = list.lines().collect();
				if let Self::Test { changed } = self {
					limit = env::var("CHECK_TOOLING_JOBS")
						.ok()
						.filter(|s| !s.is_empty())
						.unwrap_or_else(|| "8".into())
						.parse()
						.context("CHECK_TOOLING_JOBS must be a positive integer")?;
					ensure!(limit > 0, "CHECK_TOOLING_JOBS must be a positive integer");
					let files = lines
						.iter()
						.flat_map(|line| line.split_whitespace())
						.filter(|word| word.contains(".test."))
						.map(|word| word.trim_start_matches("./"))
						.collect::<Vec<_>>();
					let selected = Command::new("python3")
						.arg("sh/gh/tooling-tests.py")
						.arg(changed)
						.args(&files)
						.output()?;
					ensure!(
						selected.status.success(),
						"{}",
						String::from_utf8_lossy(&selected.stderr)
					);
					let picked = std::str::from_utf8(&selected.stdout)?
						.lines()
						.collect::<std::collections::HashSet<_>>();
					eprintln!("gh test: running {} of {} test files", picked.len(), files.len());
					lines.retain(|line| {
						line.split_whitespace()
							.any(|word| picked.contains(word.trim_start_matches("./")))
					});
					if lines.is_empty() {
						return Ok(());
					}
					run(Command::new("uv").args(["run", "--no-project", "python", "sh/js/install.py", "frozen"]))?;
				}
				for line in lines {
					let mut words = line.split_whitespace();
					let mut command = Command::new(words.next().context("empty job")?);
					command.args(words);
					// Keep the fixture's startup deadline independent of Cargo target lock waits.
					if line == "python3 bench/relay.test.py" {
						command.env("BENCH_XTASK", env::current_exe()?);
					}
					jobs.push(command);
				}
			}
			Self::StandaloneLocks { check } => {
				let files = Command::new("git").args(["ls-files", "-z", "**/Cargo.lock"]).output()?;
				ensure!(files.status.success(), "{}", String::from_utf8_lossy(&files.stderr));
				// Standalone dependencies can be absent from the root workspace's cache.
				// Let Cargo fetch them and retain existing pins when repairing the graph.
				for lock in std::str::from_utf8(&files.stdout)?.split_terminator('\0') {
					if lock == "Cargo.lock" {
						continue;
					}
					let mut cargo = Command::new("cargo");
					cargo.args(["metadata", "--format-version", "1"]);
					if check {
						cargo.arg("--locked");
					}
					cargo
						.arg("--manifest-path")
						.arg(Path::new(lock).with_file_name("Cargo.toml"));
					cargo.stdout(Stdio::null());
					jobs.push(cargo);
				}
			}
			Self::Lint { args } => {
				let mut lint = |script: &str| {
					let mut cmd = Command::new("bash");
					cmd.args(["-euo", "pipefail", "-c", script, "lint"]).args(&args);
					jobs.push(cmd);
				};
				lint("python3 sh/rs/stats-docs.py");
				lint(
					r#"rc=0
git grep --untracked -nE '(^|[^[:alnum:]_])(set_var|remove_var)[[:space:]]*\(' -- 'rs/*.rs' || rc=$?
[[ $rc == 1 ]] || { echo 'Pass environment down or use test_env::Env' >&2; exit 1; }"#,
				);
				lint("cargo fmt --all --check");
				lint("rustfmt --check --edition 2024 fuzz/fuzz_targets/*/*.rs");
				if env::var_os("CI_STRICT").is_some_and(|value| !value.is_empty()) {
					lint(r#"python3 sh/rs/c_char.py "$@""#);
					lint(r#"RUSTDOCFLAGS="-D warnings" bash sh/local.sh cargo doc --locked --no-deps "$@""#);
				}
				// vango reads unpacked registry sources but never fetches them.
				lint("cargo fetch --locked && vango lint");
				lint(
					"cargo hakari generate --diff || { echo 'Regenerate with cargo hakari generate and just rs cargo-nix' >&2; exit 1; }",
				);
				lint(
					"cp Cargo.lock fuzz/Cargo.lock && cargo metadata --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null",
				);
				for check in ["hakari", "crypto", "arch", "spawn"] {
					lint(&format!("python3 sh/rs/{check}.py"));
				}
				lint("just rs bans");
				lint("just rs crypto-features");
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
