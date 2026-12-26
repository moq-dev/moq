import MoqFFI

/// Set the native log level: "error", "warn", "info", "debug", "trace", or ""
/// (defaults to info). Errors are logged to stderr until it is called. Throws if
/// called more than once.
public func logLevel(_ level: String) throws {
    try moqLogLevel(level: level)
}
