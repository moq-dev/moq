//! Deterministic bufferbloat congestion-control comparison across QUIC stacks; see README.md
//!
//! `cc-sim` prints the scorecard as markdown. `cc-sim --readme PATH` also replaces the section
//! between PATH's result markers with it.

// quinn-proto and moq-noq-proto take `std::time::Instant`, so the virtual clock is one: an epoch
// read once, offset by virtual time, and mapped onto kio's for kuic.
#![allow(clippy::disallowed_types, clippy::disallowed_methods)]

mod observe;
mod report;
mod sim;
mod stack;
mod vendor;
mod workload;

fn main() {
	let mut args = std::env::args().skip(1);
	let readme = match (args.next().as_deref(), args.next()) {
		(None, _) => None,
		(Some("--readme"), Some(path)) => Some(path),
		_ => {
			eprintln!("usage: cc-sim [--readme PATH]");
			std::process::exit(2);
		}
	};

	let started = std::time::Instant::now();
	report::replay();
	let scorecard = report::scorecard();
	eprintln!("ran in {:.1?}", started.elapsed());
	print!("{scorecard}");

	if let Some(path) = readme {
		let text = std::fs::read_to_string(&path).expect("read README");
		let (head, rest) = text.split_once(report::BEGIN).expect("README lacks the begin marker");
		let (_, tail) = rest.split_once(report::END).expect("README lacks the end marker");
		let text = format!("{head}{}\n\n{scorecard}{}{tail}", report::BEGIN, report::END);
		std::fs::write(&path, text).expect("write README");
	}
}
