use super::*;

/// The option rides SETUP only on the drafts that define it; an older peer sees nothing,
/// which is what keeps the bound a negotiated contract rather than a surprise.
#[test]
fn advertised_only_on_draft_22() {
	let mut params = super::super::Parameters::default();
	into_setup(&mut params, Version::Draft22);
	assert_eq!(
		params.get_varint(super::super::ParameterVarInt::MaxRequestUpdates),
		Some(MAX_REQUEST_UPDATES)
	);

	let version = Version::Draft18;
	let mut params = super::super::Parameters::default();
	into_setup(&mut params, version);
	assert_eq!(
		params.get_varint(super::super::ParameterVarInt::MaxRequestUpdates),
		None,
		"{version} has no MAX_REQUEST_UPDATES option to advertise"
	);
}
