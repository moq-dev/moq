# Publisher max age interop

Real WebSocket/QMux sessions run through a Rust origin relay. Rust-to-Rust (normal Rust CI)
and Rust-to-JavaScript and JavaScript-to-Rust (`just test js-peers`) check unlimited (an explicit
`None`/`null`, sent as an omitted wire value), zero, and 30-second publisher max ages on lite-07, IETF draft 18, and IETF draft 22. The relay
has a one-second local cache ceiling; the max age survives lite-07 unchanged and is
dropped across IETF, whose `MAX_CACHE_DURATION` would also expire the newest group.

The JavaScript client uses Bun and the source checkout. Every listener binds an
OS-assigned port. The interop workflow runs the JavaScript test; normal Rust CI runs
the Rust-only test. Codec regressions separately cover the published lite layouts.
