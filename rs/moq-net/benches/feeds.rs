//! What a session's announcement streams for one prefix cost the origin together.
//!
//! A peer on a version before moq-lite-07 or on moq-transport opens a stream per watch, repeats
//! included, and they share one origin cursor. Both shapes are swept over the streams and the
//! routes they watch.
//!
//! - open: every stream opens and hears each route, so the cost follows streams times routes.
//! - churn: one route comes and goes, which each stream hears, so the cost follows the streams
//!   and not the routes.
//!
//! The streams' side is crate-private, so this reaches it through the `fuzz` module.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench feeds`.

use std::fmt;

use moq_net::{fuzz, origin};
use swole::bench;

/// Streams open and routes announced, named `<streams>s_<routes>r`.
#[derive(Clone, Copy)]
struct Shape {
	streams: usize,
	routes: usize,
}

impl fmt::Display for Shape {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}s_{}r", self.streams, self.routes)
	}
}

fn shapes() -> Vec<Shape> {
	[(1, 10), (1_000, 10), (1, 1_000), (1_000, 1_000)]
		.into_iter()
		.map(|(streams, routes)| Shape { streams, routes })
		.collect()
}

/// An origin announcing `routes` routes, held for the whole run.
struct Table {
	shape: Shape,
	producer: origin::Producer,
	_driver: origin::Driver,
	_routes: Vec<origin::Route>,
}

fn announce(producer: &origin::Producer, path: &str) -> origin::Route {
	let route = producer.route(path, origin::RouteOptions::default()).unwrap();
	route.announce().unwrap();
	route
}

fn table(shape: Shape) -> Table {
	let config = origin::Config::new(std::num::NonZeroU64::new(1).unwrap());
	let (producer, driver) = origin::Producer::new(config);
	let routes = (0..shape.routes)
		.map(|i| announce(&producer, &format!("room/{i}")))
		.collect();
	Table {
		shape,
		producer,
		_driver: driver,
		_routes: routes,
	}
}

#[bench(args = shapes(), setup = table)]
fn open(table: &Table) {
	let mut streams = fuzz::feeds(&table.producer.consume(), table.shape.streams);
	assert_eq!(streams.drain(), table.shape.streams * table.shape.routes);
}

struct Watched {
	table: Table,
	streams: fuzz::Feeds,
}

fn watched(shape: Shape) -> Watched {
	let table = table(shape);
	let mut streams = fuzz::feeds(&table.producer.consume(), shape.streams);
	streams.drain();
	Watched { table, streams }
}

#[bench(args = shapes(), setup = watched)]
fn churn(watched: &mut Watched) {
	let Watched { table, streams } = watched;
	let route = announce(&table.producer, "incoming");
	assert_eq!(streams.drain(), table.shape.streams);
	drop(route);
	assert_eq!(streams.drain(), table.shape.streams);
}

fn main() {
	swole::main();
}
