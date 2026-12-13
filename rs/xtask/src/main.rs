use anyhow::{Result, ensure};
use clap::Parser;
use std::process::Command;
mod harness;
mod jobs;
mod ports;
mod sdk;

#[derive(Parser)]
enum Task {
	#[command(subcommand)]
	Harness(harness::Action),
	#[command(subcommand)]
	Jobs(jobs::Pool),
	Sdk(sdk::Request),
}

fn run(command: &mut Command) -> Result<()> {
	let status = command.status()?;
	ensure!(status.success(), "{command:?} failed ({status})");
	Ok(())
}

fn main() -> Result<()> {
	match Task::parse() {
		Task::Harness(action) => action.run(),
		Task::Jobs(pool) => pool.run(),
		Task::Sdk(request) => request.run(),
	}
}
