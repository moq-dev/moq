//! The connection ID both ends name a connection by, in its accessor and its qlog traces

use super::*;

/// The `group_id` of every event in a qlog trace, once each
fn group_ids(trace: &SharedBuffer) -> BTreeSet<String> {
	let trace = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
	let events = trace
		.lines()
		.map(|line| line.trim_start_matches('\u{1e}'))
		.filter(|line| !line.is_empty())
		.map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
		// The header names no connection
		.filter(|record| record.get("trace").is_none());
	events
		.map(|event| {
			event["group_id"]
				.as_str()
				.expect("an event without a group_id")
				.to_owned()
		})
		.collect()
}

/// Attach a qlog trace to `transport`, returning what it writes
fn traced(transport: &mut transport::Config) -> SharedBuffer {
	let trace = SharedBuffer::default();
	transport.qlog = transport::qlog::Config {
		writer: Some(Box::new(trace.clone())),
		..Default::default()
	}
	.into_stream();
	trace
}

/// Both ends agree on the client's first destination, whether or not a Retry replaced it and
/// whether or not the client's own ID is empty, and on the many-path route
#[test]
fn both_ends_trace_the_clients_first_destination() {
	let _guard = subscribe();
	for (retry, client_cid_len, multipath) in [
		(false, 8, false),
		(true, 8, false),
		(false, 0, false),
		(true, 0, false),
		(false, 8, true),
		(true, 8, true),
	] {
		let case = format!("retry {retry}, client CID of {client_cid_len} bytes, multipath {multipath}");
		let (mut server_config, mut client_config) = match multipath {
			true => (server_config(), client_config()),
			false => (one_path_server_config(), one_path_client_config()),
		};
		if multipath {
			server_config.transport.max_paths = std::num::NonZeroU8::new(2);
			client_config.transport.max_paths = std::num::NonZeroU8::new(2);
		}
		let server_trace = traced(&mut server_config.transport);
		let client_trace = traced(&mut client_config.transport);
		let chosen = ConnectionId::new(&[0xc1; 11]);
		client_config.initial_dst_cid_provider = Arc::new(move || chosen);

		let server = endpoint::Config {
			server: Some(server_config),
			..Default::default()
		};
		let client = endpoint::Config {
			cid_generator: Some(Arc::new(move || {
				Box::new(RandomConnectionIdGenerator::new(client_cid_len))
			})),
			..Default::default()
		};
		let mut pair = Pair::new_from_endpoint(
			Endpoint::new(client, true).unwrap(),
			Endpoint::new(server, true).unwrap(),
		);
		if retry {
			pair.server.handle_incoming = Box::new(validate_incoming);
		}
		let (client_ch, server_ch) = pair.connect_with(client_config);

		assert_eq!(pair.client_conn_mut(client_ch).is_many(), multipath, "{case}");
		assert_eq!(pair.client_conn_mut(client_ch).orig_dst_cid(), chosen, "{case}");
		assert_eq!(pair.server_conn_mut(server_ch).orig_dst_cid(), chosen, "{case}");
		let expected = BTreeSet::from([chosen.to_string()]);
		assert_eq!(group_ids(&client_trace), expected, "{case}");
		assert_eq!(group_ids(&server_trace), expected, "{case}");
	}
}
