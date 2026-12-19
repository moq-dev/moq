//go:build windows && amd64

// Package lib links moq.dev/moq-ffi's prebuilt windows/amd64 static library. It is a
// module of its own so that a build downloads only its platform's archive;
// moq.dev/moq-ffi/moq imports it on windows/amd64 alone.
package lib

// A Rust staticlib does not carry the link options its dependencies declare, so
// every system library has to be named after the archive. The same list, for
// the same reason, lives in rs/libmoq/native-libs/ for C consumers of libmoq;
// keep the two in step when moq-ffi gains a dependency.

/*
#cgo LDFLAGS: -L${SRCDIR} -lmoq_ffi -static-libgcc -static-libstdc++ -Wl,-Bstatic -lstdc++ -lwinpthread -Wl,-Bdynamic -lws2_32 -luserenv -lbcrypt -lntdll
*/
import "C"
