use super::*;
use crate::Rate;

// Give the new operations their own corpus without reinterpreting checked-in regressions.
pub(in crate::fuzz) const PREFIX: &[u8] = b"kuic-extensions";

#[derive(Arbitrary, Debug)]
pub(super) enum Op {
	OpenGroup {
		who: Who,
		priority: i8,
	},
	CloseGroup {
		who: Who,
		group: u8,
	},
	GroupPriority {
		who: Who,
		group: u8,
		priority: i8,
	},
	JoinGroup {
		who: Who,
		stream: u8,
		group: Option<u8>,
	},
	GroupDatagram {
		who: Who,
		group: u8,
		len: u16,
		priority: i8,
	},
	Lease {
		who: Who,
		stream: u8,
		want: u16,
		max: u16,
		window: Option<u16>,
		restore: bool,
	},
	Rate {
		who: Who,
		send: bool,
		rate: u32,
	},
	Probe {
		who: Who,
		target: u32,
	},
	Quiesce {
		who: Who,
		abandon: bool,
	},
	Ecn {
		to: Who,
		bits: u8,
	},
	RebindClient,
}

pub(super) fn perturb_handshake(pair: &mut Pair, mode: u8) {
	pair.poll(Side::Client);
	let to = if mode & 2 == 0 {
		Who::Server
	} else {
		pair.deliver(Side::Server, 1);
		Who::Client
	};
	let first = pair.peer(to).inbound.pop_front();
	if mode & 1 != 0
		&& let Some(first) = first
	{
		// Hold the original flight until a later datagram can overtake it.
		for _ in 0..ROUNDS {
			if !pair.peer(to).inbound.is_empty() {
				break;
			}
			pair.tick();
		}
		pair.peer(to).inbound.push_back(first);
	}
}

pub(super) fn apply(pair: &mut Pair, input: &mut Unstructured<'_>) -> arbitrary::Result<()> {
	perform(pair, Op::arbitrary(input)?);
	Ok(())
}

/// Apply one op, then let both sides react
pub(super) fn perform(pair: &mut Pair, op: Op) {
	match op {
		Op::OpenGroup { who, priority } => {
			let peer = pair.peer(who);
			if let Some(conn) = peer.conn() {
				let group = conn.send_groups().open(priority.into());
				peer.groups.push(group);
			}
		}
		Op::CloseGroup { who, group } => {
			let peer = pair.peer(who);
			if !peer.groups.is_empty() {
				let index = usize::from(group) % peer.groups.len();
				let group = peer.groups.swap_remove(index);
				peer.conn().unwrap().send_groups().close(group);
			}
		}
		Op::GroupPriority { who, group, priority } => {
			let peer = pair.peer(who);
			if let Some(group) = select(&peer.groups, group) {
				let conn = &mut peer.conn.as_mut().unwrap().1;
				conn.send_groups().set_priority(group, priority.into());
				assert_eq!(conn.send_groups().priority(group), i64::from(priority));
			}
		}
		Op::JoinGroup { who, stream, group } => {
			let peer = pair.peer(who);
			if let Some(id) = pick(&peer.send, stream)
				&& let Some((_, conn)) = &mut peer.conn
			{
				let group = group.and_then(|group| select(&peer.groups, group));
				let _ = conn.send_stream(id).set_group(group);
			}
		}
		Op::GroupDatagram {
			who,
			group,
			len,
			priority,
		} => pair.datagram(who, len, priority, Some(group)),
		Op::Lease {
			who,
			stream,
			want,
			max,
			window,
			restore,
		} => {
			let (peer, sent) = pair.writer(who);
			if let Some(id) = pick(&peer.recv, stream) {
				lease(
					peer,
					sent,
					id,
					LeaseRead {
						want: usize::from(want).max(1),
						max: max.into(),
						window,
						restore,
					},
				);
			}
		}
		Op::Rate { who, send, rate } => {
			if let Some(conn) = pair.peer(who).conn() {
				let rate = Some(NonZeroU64::new(rate.into()).map_or(Rate::Unlimited, Rate::BytesPerSecond));
				let limits = if send {
					Limits {
						send_rate: rate,
						..Limits::default()
					}
				} else {
					Limits {
						receive_rate: rate,
						..Limits::default()
					}
				};
				conn.set_limits(limits).unwrap();
			}
		}
		Op::Probe { who, target } => {
			if let Some(conn) = pair.peer(who).conn() {
				conn.set_probe_target(target.into());
			}
		}
		Op::Quiesce { who, abandon } => {
			if let Some(conn) = pair.peer(who).conn() {
				let code = 0u32.into();
				if conn.poll_quiesce(&kio::Waiter::noop(), code, &[]).is_pending() && abandon {
					conn.abandon_quiesce(code, &[]);
				}
			}
		}
		Op::Ecn { to, bits } => {
			if let Some(datagram) = pair.peer(to).inbound.front_mut() {
				datagram.ecn = [
					None,
					Some(EcnCodepoint::Ect0),
					Some(EcnCodepoint::Ect1),
					Some(EcnCodepoint::Ce),
				][usize::from(bits & 3)];
			}
		}
		Op::RebindClient => {
			let client = &mut pair.client;
			client.addr.set_port(client.addr.port().wrapping_add(2).max(1025));
			client.inbound.clear();
			if let Some(conn) = client.conn() {
				conn.local_address_changed();
				conn.ping();
			}
		}
	}
	pair.poll(Side::Client);
	pair.poll(Side::Server);
}
