use kla::{Disabled, Explore, Fair, Machine, Property};

use super::*;

#[test]
fn only_sent_checks_are_recorded() {
	let mut driver = Driver::<()>::new(Instant::ZERO, true);
	let dst = to_family(DST, true);
	let id = TransId::new();
	let mut data = [0; 256];
	let request = StunMessage::binding_request("local:peer", id, true, 0, 1, false);
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let len = request
		.to_bytes(Some(b"pwd"), &mut data, |k, p| hmac.sha1_hmac(k, p))
		.unwrap();
	let request = &data[..len];
	driver.transmit(request, dst, None, Poll::Ready(Err(std::io::ErrorKind::Other.into())));
	driver.transmit(request, dst, None, Poll::Pending);
	driver.complete_send(Err(std::io::ErrorKind::Other.into()));
	driver.transmit(request, dst, None, Poll::Pending);
	let Phase::Establishing {
		checks: Some(checks), ..
	} = &driver.phase
	else {
		unreachable!()
	};
	assert!(checks.recent.is_empty(), "a failed or pending send was recorded");
	driver.complete_send(Ok(()));
	let mut reply = [0; 256];
	let len = StunMessage::binding_reply(id, DST)
		.to_bytes(Some(b"pwd"), &mut reply, |k, p| hmac.sha1_hmac(k, p))
		.unwrap();
	driver.receive(&reply[..len], DST);
	for port in 1..=CHECKS as u16 + 1 {
		let src = SocketAddr::new(DST.ip(), port);
		driver.transmit(request, src, None, Poll::Ready(Ok(())));
		driver.receive(&reply[..len], src);
		driver.receive(&reply[..len], src);
	}
	let Phase::Establishing {
		checks: Some(checks), ..
	} = &driver.phase
	else {
		unreachable!()
	};
	assert_eq!(checks.recent.len(), CHECKS);
	assert_eq!(checks.recent[0].1.port(), 2);
	let confirmed = driver.ice(IceConnectionState::Connected);
	assert_eq!(confirmed.len(), CHECKS);
	assert_eq!(confirmed[0], DST);
	assert_eq!(confirmed[CHECKS - 1].port(), CHECKS as u16 - 1);
	assert!(driver.ice(IceConnectionState::Completed).is_empty());
}

/// str0m inputs, independent of the wrapper's ICE phase. ICE can connect
/// before DTLS/SRTP, and close can produce output before is_alive goes false.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RtcState {
	Checking,
	Ice,
	Ready,
	Closing,
	Dead,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
	freeze_clock: bool,
	driver: Driver<u8>,
	rtc: RtcState,
	now: Instant,
	reported: Option<Error>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	Deadline,
	Connect,
	Srtp,
	Close,
	Disconnect,
	Dead,
	DtlsError,
	RtcError,
	Output,
	Drive,
	SendError,
	Cancel,
}

#[derive(Debug)]
enum Effect {
	Timeout,
	Event(u8),
	Send(u8),
	Close,
	Error(Error),
	Wait(Instant),
}

fn dtls_error() -> str0m::RtcError {
	str0m::RtcError::Dtls(std::io::Error::other("dtls").into())
}

fn later() -> Instant {
	Instant::ZERO.saturating_add(ESTABLISH_TIMEOUT * 2)
}

impl Driver<u8> {
	fn closing(&self) -> bool {
		matches!(
			self.phase,
			Phase::Establishing { closing: true, .. } | Phase::Connected { closing: true }
		)
	}
}

impl State {
	fn new() -> Self {
		Self {
			driver: Driver::new(Instant::ZERO, false),
			freeze_clock: false,
			rtc: RtcState::Checking,
			now: Instant::ZERO,
			reported: None,
		}
	}

	fn failed(&self) -> bool {
		matches!(self.driver.phase, Phase::Failed(_))
	}
}

impl Machine for State {
	type Event = Step;
	type Output = Effect;

	fn step(&mut self, event: Step, out: &mut Vec<Effect>) -> Result<(), Disabled> {
		let d = &mut self.driver;
		match event {
			Step::Deadline if self.freeze_clock => return Err(Disabled),
			Step::Deadline => self.now = Instant::ZERO.saturating_add(ESTABLISH_TIMEOUT),
			Step::Connect => {
				self.rtc = RtcState::Ice;
				d.ice(IceConnectionState::Connected);
			}
			Step::Srtp => self.rtc = RtcState::Ready,
			Step::Close => d.close(),
			Step::Disconnect => {
				d.ice(IceConnectionState::Disconnected);
			}
			Step::Dead => self.rtc = RtcState::Dead,
			Step::DtlsError => d.fail(Error::output(dtls_error(), &d.phase)),
			Step::RtcError => d.fail(Error::output(str0m::RtcError::NoSenderSource, &d.phase)),
			Step::Output => {
				// A finite output burst, with distinguishable FIFO items. An
				// immediately due timeout still needs to packetize the final frame.
				d.events.extend([1, 2]);
				for n in [1, 2] {
					d.transmit(&[n], DST, None, Poll::Pending);
				}
				d.timeout = Instant::ZERO;
			}
			Step::Drive | Step::SendError | Step::Cancel => {
				match d.next(self.now, self.rtc != RtcState::Dead, self.rtc == RtcState::Ready) {
					Action::Event(n) => out.push(Effect::Event(n)),
					Action::Send((data, _, _)) => {
						if event != Step::Cancel {
							out.push(Effect::Send(data[0]));
							d.complete_send(if event == Step::SendError {
								Err(std::io::ErrorKind::Other.into())
							} else {
								Ok(())
							});
						}
					}
					Action::Close => {
						out.push(Effect::Close);
						self.rtc = RtcState::Closing;
						d.transmit(&[3], DST, None, Poll::Pending);
					}
					Action::Timeout => {
						out.push(Effect::Timeout);
						d.timeout = later();
					}
					Action::Wait(deadline) => out.push(Effect::Wait(deadline)),
					Action::Failed(err) => {
						self.reported = Some(err.clone());
						out.push(Effect::Error(err));
					}
				}
			}
		}
		Ok(())
	}
}

const DST: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1000));

impl Explore for State {
	fn events(&self, out: &mut Vec<Step>) {
		out.extend([Step::Drive, Step::RtcError, Step::Disconnect, Step::DtlsError]);
		if self.driver.events.is_empty() && !self.driver.outbox.is_empty() {
			out.extend([Step::Cancel, Step::SendError]);
		}
		if self.failed() {
			return;
		}
		out.extend([Step::Dead, Step::Deadline]);
		if matches!(self.rtc, RtcState::Checking | RtcState::Ice | RtcState::Ready) {
			out.push(Step::Close);
			if self.rtc == RtcState::Checking {
				out.push(Step::Connect);
			} else if self.rtc == RtcState::Ice {
				out.push(Step::Srtp);
			}
			// The caller stops writing at close. A silent peer supplies no
			// new output after the establishment clock expires.
			if !self.driver.closing() && self.now == Instant::ZERO && self.driver.outbox.is_empty() {
				out.push(Step::Output);
			}
		}
	}

	fn transition(&self, event: &Step, next: &Self, out: &[Effect]) -> Result<(), &'static str> {
		let d = &self.driver;
		let after = &next.driver;
		let establishing = matches!(d.phase, Phase::Establishing { .. });
		if let Phase::Failed(first) = &d.phase {
			if after.phase != d.phase || next.reported.as_ref().is_some_and(|e| e != first) {
				return Err("FirstError");
			}
		} else {
			match event {
				Step::Disconnect if after.phase != Phase::Failed(Error::Rtc("ICE disconnected".into())) => {
					return Err("Disconnect");
				}
				Step::DtlsError if establishing => {
					if after.phase != Phase::Failed(Error::Timeout) {
						return Err("PreIceTimeout");
					}
				}
				Step::DtlsError if after.phase != Phase::Failed(Error::rtc(dtls_error())) => return Err("DtlsError"),
				Step::RtcError if after.phase != Phase::Failed(Error::rtc(str0m::RtcError::NoSenderSource)) => {
					return Err("RtcError");
				}
				_ => {}
			}
		}
		if !matches!(event, Step::Drive | Step::SendError | Step::Cancel) {
			if next.failed() && (d.events != after.events || d.outbox != after.outbox) {
				return Err("PreservePendingOutput");
			}
			return Ok(());
		}
		if let Some(n) = d.events.front() {
			if !matches!(out, [Effect::Event(value)] if value == n)
				|| after.events.iter().ne(d.events.iter().skip(1))
				|| after.outbox != d.outbox
			{
				return Err("EventFirst");
			}
		} else if let Some((data, _, _)) = d.outbox.front() {
			if *event == Step::Cancel {
				if self != next {
					return Err("CancelSafe");
				}
			} else if !matches!(out, [Effect::Send(value)] if *value == data[0])
				|| after.outbox.iter().ne(d.outbox.iter().skip(1))
				|| after.events != d.events
				|| d.phase != after.phase
			{
				return Err("DrainSend");
			}
		} else if let Phase::Failed(first) = &d.phase {
			if !matches!(out, [Effect::Error(err)] if err == first) {
				return Err("RepeatError");
			}
		} else if self.rtc == RtcState::Dead {
			if after.phase != Phase::Failed(Error::Closed) {
				return Err("DeadRtc");
			}
		} else if establishing && self.now != Instant::ZERO {
			if after.phase != Phase::Failed(Error::Timeout) {
				return Err("EstablishTimeout");
			}
		} else if d.timeout <= self.now {
			if !matches!(out, [Effect::Timeout]) {
				return Err("DueTimeout");
			}
		} else if d.closing() && self.rtc == RtcState::Ready {
			if !matches!(out, [Effect::Close]) {
				return Err("CloseAfterPacketization");
			}
		} else {
			let expected = if establishing {
				d.timeout.min(Instant::ZERO.saturating_add(ESTABLISH_TIMEOUT))
			} else {
				d.timeout
			};
			if !matches!(out, [Effect::Wait(deadline)] if *deadline == expected) {
				return Err("WaitUntilDeadline");
			}
		}
		Ok(())
	}
}

impl Fair for State {
	type Class = Step;

	fn fairness(&self, event: &Step) -> Option<Step> {
		// Time advances, the caller keeps polling, pending UDP sends eventually
		// complete (possibly with an error), and str0m finishes a requested close.
		match event {
			Step::Drive | Step::Deadline => Some(*event),
			Step::SendError => Some(Step::Drive),
			Step::Dead if self.rtc == RtcState::Closing => Some(*event),
			_ => None,
		}
	}

	fn strong(_: &Step) -> bool {
		false
	}
}

#[test]
fn lifecycle() {
	let properties = [
		Property::eventually("EventuallyConnectsOrFails", |s: &State| {
			!matches!(s.driver.phase, Phase::Establishing { .. })
		}),
		Property::leads_to("FailedDrainsOutboxThenErrors", State::failed, |s| s.reported.is_some()),
		Property::leads_to(
			"CloseDrainsWhenConnected",
			|s: &State| s.driver.closing() && s.rtc == RtcState::Ready,
			|s| s.reported.is_some(),
		),
	];
	kla::checker(State::new()).exact().live(&properties).unwrap();
	let stalled = State {
		freeze_clock: true,
		..State::new()
	};
	let Err(kla::Error::Violation(v)) = kla::checker(stalled).live(&properties) else {
		panic!("missed a stalled clock")
	};
	assert_eq!(v.rule, "EventuallyConnectsOrFails");
	let goals: [fn(&State) -> bool; 3] = [
		|s| s.rtc == RtcState::Closing && !s.driver.outbox.is_empty(),
		|s| s.failed() && !s.driver.events.is_empty() && !s.driver.outbox.is_empty(),
		|s| s.now != Instant::ZERO && s.reported == Some(Error::Timeout),
	];
	for goal in goals {
		assert!(kla::checker(State::new()).find(|s, _| goal(s)).unwrap().is_some());
	}
}
