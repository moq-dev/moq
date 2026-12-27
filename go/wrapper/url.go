package moq

import ffi "moq.dev/moq-ffi/moq"

// RedactURL removes userinfo, query parameters, and fragments while retaining the URL path.
func RedactURL(url string) (string, error) { return ffi.MoqRedactUrl(url) }

// ExtractJWT returns the first non-empty jwt query parameter, if present.
func ExtractJWT(url string) (*string, error) { return ffi.MoqExtractJwt(url) }
