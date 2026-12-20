package moq

// Links this platform's static library. The import is the only edge to a lib
// module, so a build downloads its own platform's archive and no other.
import _ "moq.dev/moq-ffi/lib/windows_amd64"
