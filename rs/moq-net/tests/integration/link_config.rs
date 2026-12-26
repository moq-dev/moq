#![cfg(feature = "async")]

//! How [`moq_net::link::Service::config`] turns origin handles into how a Kixel link runs.

use kixel_net::link::{Attach, Mount, Service};
use moq_net::{Path, origin};

use crate::mesh_withdraw::produce_origin;

/// Whatever narrows either handle reaches the link, which keeps it from exchanging routes.
#[kio::test]
async fn a_link_is_confined_as_its_handles_are() {
	type Edit = fn(Attach) -> Attach;
	let origin = produce_origin(1).with_link(origin::Link::Peer);
	let reader = origin.consume();
	let all = moq_net::Prefixes::all();
	let cases: [(_, _, Edit); 7] = [
		(reader.clone(), origin.clone(), |attach| attach),
		(reader.clone().local(), origin.clone(), |attach| {
			attach.with_view_local(true)
		}),
		(reader.exclude("x").unwrap(), origin.clone(), |attach| {
			attach.with_excluded([Path::from_static("x")])
		}),
		(origin.mount("x", "y").unwrap().consume(), origin.clone(), |attach| {
			attach.with_mount(Mount::new(Path::from_static("x"), Path::from_static("y")))
		}),
		(reader.clone(), origin.exclude("x").unwrap(), |attach| {
			attach.with_routes(false)
		}),
		(
			reader.clone(),
			origin.clone().with_link(origin::Link::Local),
			|attach| attach.with_local(true),
		),
		(
			reader.scope("a", &all).unwrap(),
			origin.scope("a", &all).unwrap(),
			|attach| attach.with_root(Path::from_static("a")),
		),
	];
	let shape = |attach: Attach| {
		let shown = (attach.root, attach.view_local, attach.excluded, attach.mounts);
		(attach.routes, attach.local, shown)
	};
	for (at, (publish, subscribe, edit)) in cases.into_iter().enumerate() {
		let service = moq_net::link::Service::new()
			.with_publisher(&publish)
			.with_subscriber(subscribe);
		let attach = service.config().unwrap().services[&Service::Moq].clone();
		let expected = edit(Attach::new(attach.node.clone()));
		assert_eq!(shape(attach), shape(expected), "case {at}");
	}
}

/// A Kixel link cannot represent an exact-path grant, so it refuses that handle.
#[kio::test]
async fn a_link_refuses_an_exact_handle() {
	let origin = produce_origin(1);
	let exact = origin.scope_exact("", &[Path::from_static("a")]).unwrap();
	let service = moq_net::link::Service::new();
	assert!(service.clone().with_subscriber(origin).config().is_ok());
	for service in [service.clone().with_publisher(&exact), service.with_subscriber(exact)] {
		assert!(matches!(service.config(), Err(moq_net::link::Error::Exact)));
	}
}
