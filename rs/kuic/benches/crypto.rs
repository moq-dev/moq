//! Packet protection on real crypto: sealing and opening a 1-RTT packet, payload AEAD and header
//! protection together, with each TLS 1.3 suite of rind's rustls provider. The other benches run
//! on `fuzz::Plaintext`, which protects nothing, so this is the cost they leave out.

use std::fmt;

use bytes::BytesMut;
use kuic::fuzz::Protection;
use swole::bench;

/// Payload sizes: an ACK-only packet and a full one.
const SIZES: [usize; 2] = [64, 1200];

/// One suite, by its index in [`Protection::all`], and payload size, named `<suite>/<size>`.
#[derive(Clone)]
struct Case {
	suite: usize,
	name: String,
	size: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.name, self.size)
	}
}

fn cases() -> Vec<Case> {
	Protection::all()
		.iter()
		.enumerate()
		.flat_map(|(suite, protection)| {
			SIZES.map(|size| Case {
				suite,
				name: protection.name().to_owned(),
				size,
			})
		})
		.collect()
}

/// A suite's protection and a packet of the case's size.
struct Packet {
	protection: Protection,
	/// What [`crypto_seal`] seals, or [`crypto_open`] opens, in place.
	packet: BytesMut,
	/// The packet number [`crypto_seal`] sealed last.
	number: u64,
	/// The packet sealed as number 1, which [`reseal`] restores before each [`crypto_open`].
	sealed: BytesMut,
}

fn packet(case: Case) -> Packet {
	let protection = Protection::all().swap_remove(case.suite);
	let packet = protection.packet(case.size);
	let mut sealed = packet.clone();
	protection.seal(1, &mut sealed);
	Packet {
		protection,
		packet,
		number: 0,
		sealed,
	}
}

#[bench(args = cases(), setup = packet, bytes = |case: Case| case.size)]
fn crypto_seal(state: &mut Packet) {
	// Sealing in place over the last call's ciphertext costs the same.
	state.number += 1;
	state.protection.seal(state.number, &mut state.packet);
}

/// Restores the sealed packet the last [`crypto_open`] decrypted in place.
fn reseal(state: &mut Packet) {
	state.packet.clone_from(&state.sealed);
}

#[bench(args = cases(), setup = packet, before = reseal, bytes = |case: Case| case.size)]
fn crypto_open(state: &mut Packet) -> BytesMut {
	state.protection.open(1, &mut state.packet).expect("the packet opens")
}

fn main() {
	swole::main();
}
