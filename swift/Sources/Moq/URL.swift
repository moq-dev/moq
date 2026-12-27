import Foundation
import MoqFFI

/// Remove userinfo, query parameters, and fragments while retaining the URL path.
public func redactURL(_ url: String) throws -> String {
    try moqRedactUrl(url: url)
}

/// Return the first non-empty `jwt` query parameter, if present.
public func extractJWT(_ url: String) throws -> String? {
    try moqExtractJwt(url: url)
}
