use anyhow::{Result, ensure};
use std::process::Command;
mod harness;
mod jobs;
mod ports;
mod sdk;

#[cfg(test)]
mod test;

#[derive(usage_rs::Subcommands)]
enum Task {
	/// Locate the host binary so callers can stage it before starting children.
	Path,
	Harness(harness::Args),
	Jobs(jobs::Args),
	Sdk(sdk::Request),
}

#[derive(usage_rs::Cli)]
#[usage(name = "xtask", unknown_flags = "error", args_override_self = false)]
struct Cli {
	#[usage(subcommand)]
	task: Task,
}

fn run(command: &mut Command) -> Result<()> {
	let status = command.status()?;
	ensure!(status.success(), "{command:?} failed ({status})");
	Ok(())
}

fn main() -> Result<()> {
	match Cli::parse().task {
		Task::Path => {
			println!("{}", std::env::current_exe()?.display());
			Ok(())
		}
		Task::Harness(action) => action.run(),
		Task::Jobs(pool) => pool.run(),
		Task::Sdk(request) => request.run(),
	}
}
