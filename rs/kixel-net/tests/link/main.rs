//! Two ends of a `kixel-00-wip` link, or a chain of them, over the in-memory transport.
//!
//! Every driver is polled only once woken or due, so a lost wakeup hangs the exchange it
//! belongs to and fails the test.

mod support;

mod auth;
mod claims;
mod control;
mod routing;
mod signals;
mod streams;
mod strict;
mod transport;
