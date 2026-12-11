//! Round-trip the generated CBR clip from `test/ts/run.sh --revision` on a paused clock.

use std::io::{self, BufWriter, Read, Write};
use std::time::Duration;

use anyhow::{Context, ensure};
use moq_mux::catalog::{CatalogFormat, Config, Producer, hang::Catalog};
use moq_mux::container::ts::{Export, Ext, Import};

#[tokio::main(flavor = "current_thread", start_paused = true)]
async fn main() -> anyhow::Result<()> {
	let mut args = std::env::args().skip(1);
	let rate: u64 = args.next().context("expected the input bitrate in bits/s")?.parse()?;
	ensure!(rate > 0, "the input bitrate must be positive");
	let delay = humantime::parse_duration(&args.next().context("expected the export delay")?)?;
	ensure!(args.next().is_none(), "expected only the bitrate and export delay");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let mut catalog = Producer::new(
		&mut broadcast,
		Config::default().with_catalog(Catalog::<Ext>::default()),
	)?;
	let mut import = Import::new(broadcast, catalog.reserve());

	let publish = async {
		// A blocking read holds the paused clock while the input pipe or host stalls.
		// The generated clip is CBR, so byte position is its media time.
		let mut input = io::stdin().lock();
		let mut chunk = [0; 188 * 400];
		let start = kio::clock::now();
		let mut bits = 0u64;
		loop {
			let mut bytes = 0;
			while bytes < chunk.len() {
				let read = input.read(&mut chunk[bytes..])?;
				if read == 0 {
					break;
				}
				bytes += read;
			}
			if bytes == 0 {
				break;
			}
			ensure!(bytes % 188 == 0, "input ended inside a TS packet");
			import.decode_at(&chunk[..bytes], None)?;
			bits += bytes as u64 * 8;
			let elapsed = Duration::from_secs_f64(bits as f64 / rate as f64);
			kio::clock::sleep_until(start.saturating_add(elapsed)).await;
		}
		let finished = import.finish()?;
		catalog.finish()?;
		Ok::<_, anyhow::Error>(finished)
	};

	let capture = async {
		let stream = source.catalog::<Ext>(CatalogFormat::Hang).await?;
		let mut export = Export::new(source, stream, delay);
		let mut output = BufWriter::new(io::stdout().lock());
		while let Some(frame) = export.next().await? {
			output.write_all(&frame.payload)?;
		}
		output.flush()?;
		let release = export.stats().release;
		eprintln!(
			"TS export release clock dropped={} trimmed={} gaps={}",
			release.dropped, release.trimmed, release.gaps,
		);
		Ok::<_, anyhow::Error>(())
	};

	// Keep the finished import and catalog alive until their readers have drained.
	let (_finished, ()) = tokio::try_join!(publish, capture)?;
	Ok(())
}
