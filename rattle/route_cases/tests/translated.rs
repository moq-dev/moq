//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn route_cases() {
	cases::agree("route_cases", route_cases::route_cases);
}

#[test]
fn health_cases() {
	cases::agree("health_cases", route_cases::health_cases);
}

#[test]
fn mesh_faults() {
	cases::agree("mesh_faults", route_cases::mesh_faults);
}

#[test]
fn near_faults() {
	cases::agree("near_faults", route_cases::near_faults);
}

#[test]
fn own_faults() {
	cases::agree("own_faults", route_cases::own_faults);
}

#[test]
fn exclusion_checks() {
	assert_eq!(route_cases::exclusion_checks(), 0);
}

#[test]
fn penalty_checks() {
	assert_eq!(route_cases::penalty_checks(), 0);
}

#[test]
fn exclusion_faults() {
	cases::agree("exclusion_faults", route_cases::exclusion_faults);
}
