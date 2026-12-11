use super::*;

/// `require` alone is a policy, so a shared [`Serve`] beside it is refused rather than
/// serving without the requirement.
#[test]
fn require_alone_is_configured() {
	let mut listen = Listen::default();
	assert!(!configured(&listen));
	listen.require = true;
	assert!(configured(&listen), "require alone reads as unconfigured");
}

/// An `http://` pin bootstrap never overrides explicit trust settings.
#[test]
fn http_bootstrap_yields_to_explicit_trust() {
	assert!(allows_http_bootstrap(&Connect::default()));
	let mut pinned = Connect::default();
	pinned.fingerprint = vec!["ab".repeat(32)];
	assert!(!allows_http_bootstrap(&pinned));
	let mut insecure = Connect::default();
	insecure.insecure = Some(true);
	assert!(!allows_http_bootstrap(&insecure));
}
