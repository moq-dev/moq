use super::*;

/// Equivalent `broadcast` references name one track, so a snapshot that only
/// respells the reference does not make a finished track look new.
#[tokio::test(start_paused = true)]
async fn equivalent_references_name_one_track() {
	let origin = moq_tokio::origin::spawn();
	let (broadcast, _catalog, _audio) = publish(&origin);
	let source = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
	let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
	let absent = Track::of(&source, &config, "audio");
	config.broadcast = Some(moq_net::path::Relative::new("").unwrap());
	assert_eq!(Track::of(&source, &config, "audio"), absent);
}
