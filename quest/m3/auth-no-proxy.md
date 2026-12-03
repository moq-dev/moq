# [XS] moq-auth's HTTP client never sends credentials through an environment proxy

## Goal

`moq_auth::Client` sends its credential-bearing POST straight to the configured auth URL, whatever `HTTP_PROXY`, `HTTPS_PROXY`, or `ALL_PROXY` say. Today the `reqwest::Client` (`rs/moq-auth/src/client.rs`, `Client::new`) is built without `.no_proxy()`, so a loopback `http://` URL, accepted only because it stays on the host, can be sent in plaintext to a proxy, and the client then takes the proxy's verdict.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close, since the operator sets the environment).

Call `.no_proxy()` on the builder for every auth URL, not only loopback: an auth server is configured explicitly, and one rule is simpler than a per-scheme branch. Test: with `HTTP_PROXY` pointing at a listener that fails the test when it is reached, a loopback auth server still answers. The environment is process-global (and `set_var` is `unsafe` in edition 2024), so run that test in its own process (nextest does) and touch no other test's environment. Mention the change in the crate's CHANGELOG.

Public API: none (a behavior change). Wire: none.

## Closes

- [#10461](https://github.com/moq-dev/moq/issues/10461)
