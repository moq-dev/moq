//! What a client hears from a server that crashed and restarted

use super::*;

/// How much of its handshake the client had finished when the server crashed
#[derive(Clone, Copy, Debug)]
enum Crash {
	/// The client is connected, its Finished yet to leave
	FinishedUnsent,
	/// The client sent its Finished and all it had to send with it, and the server read none of it
	FinishedUnread,
	/// The client had the server's HANDSHAKE_DONE
	Confirmed,
}

/// What the path loses once the server is back
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
	Nothing,
	/// What the client sends first
	Request,
	/// What the server answers it with
	Reset,
}

/// How long the server is down, long past the client's probe timeout
const DOWN: Duration = Duration::from_millis(50);

/// Longer than the pacer spreads the client's first datagrams over, and well before it probes
const BURST: Duration = Duration::from_millis(1);

/// Drive the pair until `end`, losing `lost`
fn drive_losing(pair: &mut Pair, lost: Lost, end: Instant) {
	loop {
		pair.drive_client();
		if lost == Lost::Request {
			pair.server.inbound.clear();
		}
		pair.drive_server();
		if lost == Lost::Reset {
			pair.client.inbound.clear();
		}
		match min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()) {
			Some(next) if next < end => pair.time = pair.time.max(next),
			_ => break,
		}
	}
	pair.time = end;
}

/// Crash the server at `crash`, bring its successor up on reset secret `successor`, and have the
/// client write to a stream. Returns how the client's connection ended within a second, if it did.
fn restart(successor: [u8; 32], crash: Crash, lost: Lost) -> Option<ConnectionError> {
	let config = |secret| endpoint::Config {
		reset_secret: Some(secret),
		..endpoint::Config::default()
	};
	let mut pair = Pair::new(config([1; 32]), server_config());
	let client_ch = match crash {
		Crash::FinishedUnsent | Crash::FinishedUnread => connect_before_the_finished_leaves(&mut pair, client_config()),
		Crash::Confirmed => {
			let (client_ch, _) = pair.connect();
			pair.drive(); // Flush any post-handshake frames
			client_ch
		}
	};
	if let Crash::FinishedUnread = crash {
		let end = pair.time.saturating_add(BURST);
		drive_losing(&mut pair, Lost::Request, end);
	}
	let confirmed = is_confirmed(pair.client_conn_mut(client_ch));
	assert_eq!(confirmed, matches!(crash, Crash::Confirmed));

	pair.server.connections.clear();
	pair.server.timeouts.clear();
	pair.server.endpoint = Endpoint::new(config(successor).with_server(server_config()), true).unwrap();
	pair.time = pair.time.saturating_add(DOWN);

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0; 64][..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	let back = pair.time;
	drive_losing(&mut pair, lost, back.saturating_add(BURST));
	drive_losing(&mut pair, Lost::Nothing, back.saturating_add(Duration::from_secs(1)));
	pair.client_conn_mut(client_ch).error().cloned()
}

/// The client learns that its connection is gone whatever of its handshake died with the server,
/// and whatever is lost after. Before its handshake is confirmed its probes are Handshake packets,
/// so those must draw a reset too.
#[test]
fn a_restarted_server_resets_a_client_at_any_handshake_point() {
	let _guard = subscribe();
	let mut unanswered = Vec::new();
	for crash in [Crash::FinishedUnsent, Crash::FinishedUnread, Crash::Confirmed] {
		for lost in [Lost::Nothing, Lost::Request, Lost::Reset] {
			let error = restart([1; 32], crash, lost);
			if !matches!(error, Some(ConnectionError::Reset)) {
				unanswered.push((crash, lost, error));
			}
		}
	}
	assert!(unanswered.is_empty(), "{unanswered:?}");
}

/// A successor on another secret cannot answer for its predecessor's connection IDs
#[test]
fn a_server_restarted_on_another_secret_resets_nothing() {
	let _guard = subscribe();
	for crash in [Crash::FinishedUnsent, Crash::FinishedUnread, Crash::Confirmed] {
		let error = restart([2; 32], crash, Lost::Nothing);
		assert!(error.is_none(), "{crash:?}: {error:?}");
	}
}
