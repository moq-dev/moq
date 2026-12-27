//! Credential-safe URL helpers shared by the native and foreign bindings.

use url::Url;

/// A URL rendered without its credentials, for logging.
///
/// A relay URL routinely carries an auth token in its query (`?jwt=...`), and any
/// URL may carry HTTP userinfo (`https://user:pass@host/`). [`Display`] prints only
/// the scheme, host, port, and path, so use this only when the path itself is safe to log.
///
/// ```
/// # use moq_net::RedactedUrl;
/// let url = url::Url::parse("https://user:pass@relay.example.com/anon/demo?jwt=secret").unwrap();
/// assert_eq!(RedactedUrl::new(&url).to_string(), "https://relay.example.com/anon/demo");
/// ```
///
/// [`Display`]: std::fmt::Display
#[derive(Clone, Copy)]
pub struct RedactedUrl<'a>(&'a Url);

impl<'a> RedactedUrl<'a> {
	/// Borrow `url` for redacted display.
	pub fn new(url: &'a Url) -> Self {
		Self(url)
	}
}

/// Delegates to [`Display`](std::fmt::Display) so `?redacted` in a log macro can't
/// undo the redaction a derived impl would have printed straight through.
impl std::fmt::Debug for RedactedUrl<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{self}")
	}
}

impl std::fmt::Display for RedactedUrl<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.to_url().as_str())
	}
}

impl RedactedUrl<'_> {
	/// An owned copy for storing in diagnostics, safe under both Display and Debug.
	pub fn to_url(self) -> Url {
		let mut url = self.0.clone();
		// These setters fail only on URLs that cannot carry userinfo.
		let _ = url.set_username("");
		let _ = url.set_password(None);
		url.set_query(None);
		url.set_fragment(None);
		url
	}
}

/// Strip userinfo, query and fragment. Only log the result if the path is safe to disclose.
pub fn redact_url(url: &Url) -> String {
	RedactedUrl::new(url).to_url().into()
}

/// The first non-empty, form-decoded `jwt` on the request target.
/// For Unix sockets the request target is carried inside the first `path` parameter.
pub fn extract_jwt(url: &Url) -> Option<String> {
	if url.scheme() == "unix" {
		let (_, path) = url.query_pairs().find(|(key, _)| key == "path")?;
		let (_, query) = path.split_once('?')?;
		return first_jwt(query);
	}
	first_jwt(url.query()?)
}

fn first_jwt(query: &str) -> Option<String> {
	url::form_urlencoded::parse(query.as_bytes())
		.find(|(key, value)| key == "jwt" && !value.is_empty())
		.map(|(_, value)| value.into_owned())
}

#[cfg(test)]
mod test;
