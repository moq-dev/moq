use super::*;

#[tokio::test(start_paused = true)]
async fn a_container_importer_keeps_the_origin_failure_after_other_owners_are_released() {
	let (origin, completion, trigger) = crate::ffi::panicking_origin();
	let mut publish = Publish::default();
	let route = origin
		.route("retained", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let broadcast = publish.create((route.broadcast().clone(), completion.clone())).unwrap();
	let container = publish
		.container(
			broadcast,
			import::ContainerInit::new(import::ContainerFormat::Ts, bytes::Bytes::new()),
			None,
		)
		.unwrap();
	publish.broadcasts.remove(broadcast).unwrap();
	drop(origin);
	*trigger
		.write()
		.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
	assert!(matches!(completion.finished().await, Err(Error::Panic)));
	drop(completion);
	assert!(matches!(publish.container_cut(container), Err(Error::Panic)));
	assert!(matches!(publish.container_finish(container), Err(Error::Panic)));
}

#[tokio::test(start_paused = true)]
async fn a_finish_after_a_driver_panic_reports_it_until_the_close() {
	let (origin, completion, trigger) = crate::ffi::panicking_origin();
	let mut state = State::new();
	let route = origin
		.route("retained", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let broadcast = state
		.publish
		.create((route.broadcast().clone(), completion.clone()))
		.unwrap();
	let producer = &state.publish.broadcast(broadcast).unwrap().producer;
	// A dynamic handle outlives the consumed broadcast, so only an explicit close ends it.
	let _dynamic = producer.requests();
	let consumer = producer.consume();
	*trigger
		.write()
		.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
	assert!(matches!(completion.finished().await, Err(Error::Panic)));
	assert!(matches!(state.publish.catalog_finish(broadcast), Err(Error::Panic)));
	// The handle stays the caller's to close, and the close still ends the broadcast.
	assert!(!consumer.is_closed());
	assert!(matches!(
		state.publish_close(broadcast).unwrap().run(),
		Err(Error::Panic)
	));
	assert!(consumer.is_closed());
}
