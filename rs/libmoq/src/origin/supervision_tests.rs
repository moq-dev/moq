use super::*;
use moq_net::origin::RouteOptions;

#[tokio::test(start_paused = true)]
async fn a_route_keeps_the_origin_failure_after_its_origin_handle_is_released() {
	let (producer, completion, trigger) = crate::ffi::panicking_origin();
	let mut state = State::new();
	let origin = state
		.origin
		.active
		.insert(Producer {
			producer,
			driver: completion.clone(),
		})
		.unwrap();
	let retained = state.origin.route(origin, "retained", RouteOptions::hidden()).unwrap();
	let route = state.exact_route(retained, false).unwrap();
	state.origin.close(origin).unwrap();
	*trigger
		.write()
		.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
	assert!(matches!(completion.finished().await, Err(Error::Panic)));
	drop(completion);
	assert!(matches!(
		state.origin.route_with(route, |route| route.announce()),
		Err(Error::Panic)
	));
	let healthy = state.origin.create(Default::default()).unwrap();
	let healthy = state.origin.route(healthy, "healthy", RouteOptions::hidden()).unwrap();
	let route = state.exact_route(healthy, false).unwrap();
	state.origin.route_with(route, |route| route.announce()).unwrap();
}
