# [S] Reject negative frame rates before publishing an MSF catalog

## Goal

Prevent a Rust publisher from emitting a negative frame rate that causes MSF consumers to reject the whole catalog. Keep zero as an absent hint and allow positive fractional rates.

## Plan

[Review of the consumer fix](https://github.com/moq-dev/moq/pull/11702) found that `VideoConfig::check` only checks finiteness and `rs/moq-mux/src/catalog/producer.rs` copies the hint into MSF. Reject negative hints before publishing either catalog and test that a rejected update leaves the previous catalog intact.
