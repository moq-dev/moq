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

#[test]
fn queue_rejects_the_update_past_its_bound() {
	let mut renewal = Renewal::default();
	for update in 0..(MAX_REQUEST_UPDATES - 1) {
		assert!(renewal.queue(update).is_ok(), "update {update} fits the bound");
	}
	assert!(renewal.queue(MAX_REQUEST_UPDATES).is_err());
}
