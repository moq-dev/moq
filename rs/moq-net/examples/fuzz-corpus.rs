//! Emit one JSON line per file in a minimized wire corpus.
use std::{
	env, fs,
	io::{self, Write},
};

fn main() -> io::Result<()> {
	let mut args = env::args().skip(1);
	let target = args.next().expect("usage: fuzz-corpus <target> <dir>");
	let dir = args.next().expect("missing corpus directory");
	let mut out = io::BufWriter::new(io::stdout().lock());
	for entry in fs::read_dir(dir)? {
		let path = entry?.path();
		let data = fs::read(path)?;
		serde_json::to_writer(&mut out, &moq_net::fuzz::record(&target, &data))?;
		writeln!(out)?;
	}
	out.flush()
}
