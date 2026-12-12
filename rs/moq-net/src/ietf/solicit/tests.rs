use super::*;

const VERSION: Version = Version::Draft18;

/// What we declare is what a peer reads back, on every draft that carries Setup
/// Options: an old peer can opt out too.
#[test]
fn every_version_round_trips() {
	let version = Version::Draft22;
	let mut params = super::super::Parameters::default();
	into_setup(&mut params, version);
	assert_eq!(from_setup(&params, version).unwrap(), Some(true));
}

/// A peer that declared nothing wants to be told unasked, which is what keeps this
/// backward compatible with every implementation that has never heard of it.
#[test]
fn absent_declares_nothing() {
	let params = super::super::Parameters::default();
	assert_eq!(from_setup(&params, VERSION).unwrap(), None);
}

/// An explicit 0 permits unsolicited advertisements as an absent option does, but it is
/// not the same statement: writing the option proves the peer implements this.
#[test]
fn zero_is_a_declaration_not_an_absence() {
	let mut params = super::super::Parameters::default();
	params.set_varint(super::super::ParameterVarInt::Solicit, 0);

	assert_eq!(from_setup(&params, VERSION).unwrap(), Some(false));
}

/// A value this draft doesn't define still means "ask me first", so a later revision
/// that says more can't be read as saying nothing.
#[test]
fn any_non_zero_requires_solicitation() {
	for value in [1, 2, 0x8000] {
		let mut params = super::super::Parameters::default();
		params.set_varint(super::super::ParameterVarInt::Solicit, value);

		assert_eq!(from_setup(&params, VERSION).unwrap(), Some(true), "value {value}");
	}
}
