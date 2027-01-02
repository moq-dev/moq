//! What logging costs the relay's tasks, and what a level that changes at runtime adds.
//!
//! `moq_tokio::Log::init` returns a handle that changes the level. `tracing_subscriber::reload`
//! does that by keeping the filter behind a read lock, which it takes for each line and each time
//! a task polls inside its connection span, on every worker. `Log` keeps the lock off both paths,
//! so `init` should match `fixed`. Each case runs on 1, 4, or 16 threads at once: a flat time
//! across threads means no contention. The filters:
//!
//! - `fixed`: the filter alone
//! - `reload`: the same filter behind `tracing_subscriber::reload`, so the difference is its lock
//! - `init`: what `Log::init` installs, with its caps on noisy dependencies
//!
//! The events:
//!
//! - `log_poll`: enter and leave the connection span, as each poll of a session does
//! - `log_line`: format one line in that span, into a sink
//! - `log_refused`: a `debug!` the level rules out, which never reaches the filter
//!
//! Run with `just bench -- -p moq-relay --bench log`.
#![expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "times real threads contending for a lock"
)]

use std::fmt;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use swole::{Iterations, bench};
use tracing::Dispatch;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{EnvFilter, Registry, fmt as format, reload};

#[derive(Clone, Copy)]
enum Filter {
	Fixed,
	Reload,
	Init,
}

#[derive(Clone, Copy)]
struct Case {
	filter: Filter,
	threads: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let filter = match self.filter {
			Filter::Fixed => "fixed",
			Filter::Reload => "reload",
			Filter::Init => "init",
		};
		write!(f, "{filter}/{}", self.threads)
	}
}

fn cases() -> impl Iterator<Item = Case> {
	[1, 4, 16]
		.into_iter()
		.flat_map(|threads| [Filter::Fixed, Filter::Reload, Filter::Init].map(|filter| Case { filter, threads }))
}

struct Logging {
	dispatch: Dispatch,
	threads: usize,
}

fn logging(case: Case) -> Logging {
	let output = format::layer().with_ansi(false).with_writer(std::io::sink);
	let registry = tracing_subscriber::registry();
	let dispatch = match case.filter {
		Filter::Fixed => registry.with(output).with(EnvFilter::new("info")).into(),
		Filter::Reload => {
			let (filter, _) = reload::Layer::new(EnvFilter::new("info"));
			registry.with(output).with(filter).into()
		}
		Filter::Init => {
			let output: Box<dyn tracing_subscriber::Layer<Registry> + Send + Sync> = Box::new(output);
			moq_tokio::Log::default().subscriber(output).unwrap().0.into()
		}
	};
	Logging {
		dispatch,
		threads: case.threads,
	}
}

impl Logging {
	/// Time `work` on every thread at once, each in a connection span of its own.
	fn time(&self, iterations: Iterations, work: impl Fn(&tracing::Span) + Sync) -> Duration {
		let count = iterations.remaining();
		let mut iterations = Some(iterations);
		let start = Barrier::new(self.threads + 1);
		thread::scope(|scope| {
			let threads: Vec<_> = (0..self.threads)
				.map(|id| {
					let (start, work) = (&start, &work);
					let owned = iterations.take();
					scope.spawn(move || {
						let _guard = tracing::dispatcher::set_default(&self.dispatch);
						let span = tracing::info_span!("conn", id, remote = "192.0.2.1:4443", path = "demo");
						start.wait();
						if let Some(iterations) = owned {
							for _ in iterations {
								work(&span);
							}
						} else {
							for _ in 0..count {
								work(&span);
							}
						}
					})
				})
				.collect();
			start.wait();
			let start = Instant::now();
			for thread in threads {
				thread.join().unwrap();
			}
			start.elapsed()
		})
	}
}

#[bench(self_timed, args = cases(), setup = logging)]
fn log_poll(logging: &Logging, iterations: Iterations) -> Duration {
	logging.time(iterations, |span| drop(std::hint::black_box(span.enter())))
}

#[bench(self_timed, args = cases(), setup = logging)]
fn log_line(logging: &Logging, iterations: Iterations) -> Duration {
	logging.time(iterations, |span| {
		span.in_scope(|| tracing::info!(version = "moq-lite-07", transport = "quic", "negotiated"));
	})
}

#[bench(self_timed, args = cases(), setup = logging)]
fn log_refused(logging: &Logging, iterations: Iterations) -> Duration {
	logging.time(iterations, |_| tracing::debug!(version = "moq-lite-07", "refused"))
}

fn main() {
	swole::main();
}
