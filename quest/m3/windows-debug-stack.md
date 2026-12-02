# [S] Debug moq overflows its main stack on Windows

## Goal

A debug build of `moq` runs `import capture` on Windows. Today
`moq --listen 127.0.0.1:4443 --listen-tls-generate localhost --auth-public ""
--broadcast mic.hang import capture --video off --audio on`, built with
`cargo build -p moq-cli --no-default-features --features capture`, prints
`thread 'main' has overflowed its stack` right after `cluster initialized`,
with the microphone or system audio alike. The release build runs. Windows
gives the main thread 1 MiB, where Linux gives 8 MiB, so find the oversized
future or frame on that path and shrink or box it rather than raising the
stack size.

## Hosts

- windows - only Windows' 1 MiB main stack overflows

## Related

- [FFI future size](/quest/m4/ffi-future-size.md) - the same oversized-future class of bug in the bindings
