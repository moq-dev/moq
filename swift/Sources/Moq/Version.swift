/// This package's version, which its sessions advertise in SETUP ahead of moq-ffi's.
///
/// `sh/swift/package.sh` stamps the released version; a source checkout reports `dev`.
let packageVersion = "dev"

/// The caller's product tokens, if any, then this package's, which moq-ffi advertises ahead of its own.
func implementationTokens(_ prefix: String?) -> String {
    [prefix, "moq-swift/\(packageVersion)"].compactMap { $0 }.joined(separator: " ")
}
