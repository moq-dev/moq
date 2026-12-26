//! Helpers shared by the `history` tests here and the private ones in `src/catalog/history/test.rs`.

use moq_mux::catalog::{CatalogFormat, Producer, *};
use moq_net::Timestamp;
use std::ops::Range;

pub(crate) fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

pub(crate) fn update(producer: &mut Producer, at: u64) {
	let config = ::hang::catalog::AudioConfig::new(::hang::catalog::AudioCodec::Opus, 48_000, 2);
	producer
		.mutate(
			|catalog| {
				catalog.audio.renditions.clear();
				catalog.audio.renditions.insert(at.to_string(), config);
			},
			ms(at),
		)
		.unwrap();
}

/// Every update read over `span`, by its timestamp in milliseconds.
pub(crate) async fn read(
	broadcast: &moq_net::broadcast::Producer,
	format: CatalogFormat,
	span: Range<Option<u64>>,
) -> Vec<u64> {
	let span = span.start.map(ms)..span.end.map(ms);
	let mut history = History::<()>::new(&broadcast.consume(), format, span);
	let mut read = Vec::new();
	while let Some(update) = history.next().await.unwrap() {
		let at = update.at.as_millis().unwrap() as u64;
		assert!(
			update.value.audio.renditions.is_empty() || update.value.audio.renditions.contains_key(&at.to_string()),
			"each update keeps its own timestamp"
		);
		read.push(at);
	}
	read
}
