/// Capture a frozen timeline for local media without changing the pipeline's runtime.
pub(crate) fn catalog(broadcast: &mut moq_net::broadcast::Producer) -> moq_mux::catalog::Producer {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	moq_mux::catalog::Producer::new(broadcast, Default::default()).unwrap()
}
