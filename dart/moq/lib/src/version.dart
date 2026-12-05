/// This package's version, which its sessions advertise in SETUP ahead of moq-ffi's.
///
/// `sh/dart/package.sh` stamps the released version; a source checkout reports `dev`.
const packageVersion = 'dev';

/// The caller's product tokens, if any, then this package's, which moq-ffi
/// advertises ahead of its own.
String implementation(String? prefix) =>
    [?prefix, 'moq-dart/$packageVersion'].join(' ');
