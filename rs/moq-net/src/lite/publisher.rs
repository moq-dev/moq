use crate::driver::Transport;
use crate::path::Rejoin as _;
use crate::transport::open::{Admit, Cursor};
use crate::transport::poll::Session as _;

#[cfg(test)]
use crate::SessionError;
use crate::model::record::Report;
use crate::model::track::{Hole, SourceStart};
use crate::model::via::Via;
use crate::{datagram, frame, group, origin, track};
use rangemap::RangeMap;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
	ops::{Bound, ControlFlow, Range},
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use crate::{
	Error, Hop, Hops, StreamError,
	coding::{
		CancelUnacked, Closing, Decode, DecodeError, Decoder, Reader, Stream, StreamCodes as _, StreamFate, Writer,
	},
	lite,
	priority::{Priority, PriorityHandle, PriorityQueue},
	track::Order,
	transport::poll::{GroupOf, SendGroup as _, SendOptions},
	util::{Idle, SendCell},
};

use super::{Version, error::protocol_violation};
use crate::coding::{Recv as Received, ResetKind};

#[cfg(test)]
pub(super) mod accounting_model;
pub(super) mod routed;
#[cfg(feature = "_fuzz")]
pub use routed::{GrantBench, RequestBench};

mod announce;
#[cfg(any(test, feature = "_fuzz"))]
mod bench;
mod control;
mod datagrams;
mod handover;
#[cfg(feature = "_kixel")]
mod push;
mod request;
mod run;
mod serve_group;
mod slice;
mod subscribe;

use announce::*;
#[cfg(any(test, feature = "_fuzz"))]
pub use bench::{CoverageBench, UpdateBench};
use control::*;
pub(super) use control::{Publisher, PublisherConfig};
use datagrams::*;
use handover::{Claim, Handover, Handovers, Turn};
#[cfg(feature = "_kixel")]
pub(crate) use push::GroupWriter;
pub(super) use request::NoUpdate;
use request::*;
use run::*;
use serve_group::*;
use slice::SliceServe;
use subscribe::*;

/// A timed track on a default broadcast, the shape most tests here serve.
#[cfg(test)]
fn track_producer(name: impl Into<Arc<str>>) -> track::Producer {
	track::Producer::new(Arc::new(crate::broadcast::Info::default()), name, track::Info::timed())
}

#[cfg(test)]
mod test;

/// The announce loop: forwarding route announcements, metadata restarts, and
/// retractions onto the wire.
#[cfg(test)]
mod announce_test;

/// A group that fails mid-stream must reset with its own error code. The subscriber uses
/// that code to tell a truncated group (Old, Lagged, Evicted) from a routine cancel, so a
/// blanket `Error::Stream(StreamError::Cancel)` from the writer's drop fallback loses the reason.
#[cfg(test)]
mod serve_group_test;

#[cfg(all(test, feature = "_kixel"))]
mod push_test;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod caps_test;
