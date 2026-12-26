package dev.moq

/**
 * Set the native log level, such as `info`, `debug`, or `trace`, once per process.
 *
 * Errors are logged until it is called, to logcat on Android and stderr elsewhere.
 */
fun logLevel(level: String = "info") {
    uniffi.moq.moqLogLevel(level)
}
