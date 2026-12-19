//! W3C Trace Context is untrusted transport metadata. Keep it outside the
//! authorization request, including for revalidation and end reports.

#[cfg(test)]
use reqwest::header::HeaderMap;
use reqwest::header::HeaderValue;

#[cfg(test)]
mod test;

#[derive(Clone)]
pub(super) struct Trace {
	pub parent: HeaderValue,
	pub state: Option<HeaderValue>,
}

/// W3C trace context propagated to authorization requests.
#[derive(Clone, Debug)]
pub struct TraceContext {
	parent: String,
	state: Option<String>,
}

impl TraceContext {
	/// Validate and retain a trace context. Invalid or oversized values are rejected.
	pub fn new(parent: &str, state: Option<&str>) -> Option<Self> {
		(parent.len() <= 512 && valid_parent(parent)).then(|| Self {
			parent: parent.to_owned(),
			state: state.and_then(valid_state),
		})
	}
}

impl Trace {
	pub(super) fn from_context(context: TraceContext) -> Self {
		Self {
			parent: HeaderValue::from_str(&context.parent).expect("validated traceparent"),
			state: context.state.and_then(|state| HeaderValue::from_str(&state).ok()),
		}
	}

	#[cfg(test)]
	pub fn extract(headers: &HeaderMap) -> Option<Self> {
		let mut parents = headers.get_all("traceparent").iter();
		let parent = parents.next()?;
		if parents.next().is_some() || parent.len() > 512 || !valid_parent(parent.to_str().ok()?) {
			return None;
		}
		Some(Self {
			// Don't retain the entire inbound HTTP buffer for a streaming read.
			parent: HeaderValue::from_bytes(parent.as_bytes()).ok()?,
			state: state(headers),
		})
	}
}

fn valid_parent(parent: &str) -> bool {
	fn hex(value: &str, len: usize) -> bool {
		value.len() == len && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	}

	let mut fields = parent.splitn(5, '-');
	let (Some(version), Some(trace), Some(span), Some(flags)) =
		(fields.next(), fields.next(), fields.next(), fields.next())
	else {
		return false;
	};
	hex(version, 2)
		&& version != "ff"
		&& hex(trace, 32)
		&& trace != "00000000000000000000000000000000"
		&& hex(span, 16)
		&& span != "0000000000000000"
		&& hex(flags, 2)
		// A later version can append opaque fields after the known prefix.
		&& fields.next().is_none_or(|extra| {
			version != "00" && !extra.is_empty() && extra.bytes().all(|b| b.is_ascii_graphic() && b != b',')
		})
}

#[cfg(test)]
fn state(headers: &HeaderMap) -> Option<HeaderValue> {
	// Combine field lines in order. Bound the bytes carried for the lifetime of
	// the read to the W3C recommended propagation budget, including separators.
	let mut combined = String::new();
	for (i, line) in headers.get_all("tracestate").iter().enumerate() {
		if i > 0 {
			combined.push(',');
		}
		if combined.len() + line.len() > 512 {
			return None;
		}
		combined.push_str(line.to_str().ok()?);
	}

	let mut keys = Vec::new();
	for (i, member) in combined.split(',').enumerate() {
		if i >= 32 {
			return None;
		}
		let member = member.trim_matches([' ', '\t']);
		if member.is_empty() {
			continue;
		}
		let (key, value) = member.split_once('=')?;
		if !valid_key(key)
			|| keys.contains(&key)
			|| value.is_empty()
			|| value.len() > 256
			|| !value.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'=')
		{
			return None;
		}
		keys.push(key);
	}
	if keys.is_empty() {
		return None;
	}
	combined.parse().ok()
}

fn valid_state(value: &str) -> Option<String> {
	if value.len() > 512 {
		return None;
	}
	let mut keys = Vec::new();
	for (i, member) in value.split(',').enumerate() {
		if i >= 32 {
			return None;
		}
		let member = member.trim_matches([' ', '\t']);
		if member.is_empty() {
			continue;
		}
		let (key, item) = member.split_once('=')?;
		if !valid_key(key)
			|| keys.contains(&key)
			|| item.is_empty()
			|| item.len() > 256
			|| !item.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'=')
		{
			return None;
		}
		keys.push(key);
	}
	(!keys.is_empty()).then(|| value.to_owned())
}

fn valid_key(key: &str) -> bool {
	fn part(s: &str, limit: usize, tenant: bool) -> bool {
		s.len() <= limit
			&& s.as_bytes()
				.first()
				.is_some_and(|b| b.is_ascii_lowercase() || tenant && b.is_ascii_digit())
			&& s.bytes()
				.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'*' | b'/'))
	}
	match key.split_once('@') {
		Some((tenant, system)) => part(tenant, 241, true) && part(system, 14, false),
		None => part(key, 256, false),
	}
}
