use std::time::Duration;

use super::{Error, redact};

#[test]
fn session_failure_finality() {
	assert!(Error::InvalidUrl("expected the rtsp scheme".into()).is_final());
	assert!(Error::Unauthorized("401".into()).is_final());
	assert!(Error::NoSupportedStream("audio/pcmu".into()).is_final());
	assert!(!Error::Rtsp("connection reset".into()).is_final());
	assert!(!Error::Stalled(Duration::from_secs(10)).is_final());
}

#[test]
fn redaction_keeps_only_camera_endpoints_and_error_context() {
	for (text, redacted) in [
		(
			"DESCRIBE response at rtsp://cam/live?token=s3cret has unexpected content type text/html",
			"DESCRIBE response at rtsp://cam has unexpected content type text/html",
		),
		// The camera's own spelling, quoted and without a scheme.
		(
			"bad Content-Base \"cam:x/live?a=1&token=s3cret/\": invalid port number",
			"bad Content-Base \"cam:x/live\": invalid port number",
		),
		(
			"unable to join base url rtsp://cam/?token=s3cret with control url \"t?token=s3cret?x\": bad\n\nconn: a",
			"unable to join base url rtsp://cam with control url \"t\": bad\n\nconn: a",
		),
		("ends in rtsp://cam/?s3cret", "ends in rtsp://cam"),
		(
			"buffered:\nLength: 20 (0x14) bytes\n0000:   3f 73 33 63   ?s3c\n0010:   72 65 74 0a   ret.\n\nconn: a",
			"buffered:\nLength: 20 (0x14) bytes\n\nconn: a",
		),
		(
			"Unable to parse SDP: Invalid version at line 1: s3cret\n\n\"v=s3cret\\r\n\n\nconn: s3cret\n\"\n\nconn: a\nmsg: b",
			"Unable to parse SDP: Invalid version at line 1\n\nconn: a\nmsg: b",
		),
		("Timeout", "Timeout"),
		("url=rtsp://u:pw@[::1]:8554/live#private", "url=rtsp://[::1]:8554"),
		("invalid rtsp://u:pw@host:bad/live?x", "invalid [invalid URL]"),
		(
			"α　rtsp://u:pw@cam/live rtsp://cam/b?secret",
			"α　rtsp://cam rtsp://cam",
		),
		("rtsp://cam/a,rtsp://u:pw@cam/b", "rtsp://cam"),
		("rtsp://cam/live?token=abc,s3cret", "rtsp://cam"),
		("rtsp://u:pw@cam/live", "rtsp://cam"),
		("rtsp://cam/live?token=a,https://secret.example/k", "rtsp://cam"),
		("rtsp://cam/live#a;rtsp://secret.example/k", "rtsp://cam"),
		("rtsp://cam/a,foo,rtsp://u:pw@cam/b", "rtsp://cam"),
		("rtsp://cam/a;rtsp://u:pw@cam/b", "rtsp://cam"),
		("rtsp://cam/proxy/rtsp://u:pw@cam/b", "rtsp://cam"),
		("rtsp://proxy/user:pass@cam/stream", "rtsp://proxy"),
		("rtsp://cam/user=admin&password=secret&channel=1", "rtsp://cam"),
		("rtsp://cam/proxy/rtsp%3A%2F%2Fuser%3Apass%40cam%2Fb", "rtsp://cam"),
		(
			"(rtsp://u:pw@cam:554,'rtsp://u:pw@cam:554': bad)",
			"(rtsp://cam:554,'rtsp://cam:554': bad)",
		),
	] {
		assert_eq!(redact(text), redacted);
	}
}
