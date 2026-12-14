# [S] Restore the Opus priming browser check on macOS

## Goal

The publisher's Opus priming check measures decoded audio on macOS Firefox and
reports a codec failure directly if the probe cannot publish a catalog.

## Plan

Decided 2026-12-14 (afk, /quest-afk): Investigate the first 48 kHz mono Opus
case in `test/interop/clients/js/priming.browser.ts`. On macOS the Playwright
Firefox run timed out with `no catalog` on both the base and
[the AAC fix](https://github.com/moq-dev/moq/pull/11846). Linux Firefox passed.
Trace the encoder probe through config publication and distinguish a browser
failure from a harness failure. Keep the one-sample timing assertion.

Also check the 8 kbps Opus case before extending Opus coverage to macOS WebKit.
Its decoded impulse peaked at 0.099823, below the harness's 0.1 detection floor,
even though this case only intends to check publication.

## Hosts

- macos - native audio codecs
