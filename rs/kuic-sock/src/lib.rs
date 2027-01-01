#![expect(
	clippy::undocumented_unsafe_blocks,
	reason = "legacy backlog ratcheted by sh/rs/undocumented-unsafe.allow"
)]

//! Socket and thread-per-core listener plumbing shared by the native MoQ
//! runtimes.
//!
//! [`bind`] opens dual-stack UDP/TCP sockets with sane buffers;
//! [`shard::bind`] forms and steers an `SO_REUSEPORT` group by QUIC connection
//! id, so a worker-per-core listener keeps each connection on the socket that
//! owns it; [`cpu`] pins those workers; [`udp`] (forked from quinn-udp) sends
//! and receives with GSO, GRO, and ECN; [`demux`] splits one socket's datagrams
//! between QUIC, the WebRTC media path, and SRT. On Linux,
#![cfg_attr(target_os = "linux", doc = "[`fd`] passes open sockets to a")]
#![cfg_attr(not(target_os = "linux"), doc = "`fd` passes open sockets to a")]
//! successor process, which serves a handed-off group beside its predecessor.
//! Both `moq-tokio` and `moq-uring` build their worker groups on this crate, so
//! the group-formation invariants live here once, in the group itself rather
//! than in each caller. [`admission`] holds a listener open until the connections it
//! admitted have left.

pub mod admission;
pub mod bind;
pub mod cpu;
pub mod demux;
mod dial;
#[cfg(target_os = "linux")]
pub mod fd;
pub mod remote;
pub mod shard;
pub mod udp;

pub use dial::DialPolicy;
