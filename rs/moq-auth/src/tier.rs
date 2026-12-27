//! The stats tier a grant or refusal names.

/// Budget for a billing class or region used as a metrics label.
pub(crate) const MAX_TIER_BYTES: usize = 64;

/// Require at most 64 bytes of `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`.
///
/// A relay renders the tier as a metrics label, so this keeps an auth server from
/// forging or breaking a series. The empty tier is the default one.
pub fn validate(tier: &str) -> crate::Result<()> {
	let segment = |segment: &str| {
		!segment.is_empty()
			&& segment
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
	};
	match tier.is_empty() || (tier.len() <= MAX_TIER_BYTES && tier.split('/').all(segment)) {
		true => Ok(()),
		false => Err(crate::Error::InvalidTier(tier.to_owned())),
	}
}

#[cfg(test)]
mod test;
