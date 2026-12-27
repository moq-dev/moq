#![expect(
	clippy::large_enum_variant,
	reason = "stream state machines keep working state inline and variant sizes vary by build"
)]

use crate::driver::Transport;
use crate::transport::poll::Session as _;
use crate::{datagram, frame, group, model::via::Told, origin, track};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
	sync::{Arc, atomic},
	task::{Poll, ready},
	time::Duration,
};

use crate::{
	Error, Path, Timescale, Timestamp, bandwidth,
	coding::{Decode as _, Encode as _, Reader, Recv, Stream, Writer},
	lite,
	track::{Position, Subscription},
	util::SendCell,
};

use super::{Version, error::protocol_violation, publisher::NoUpdate};
use crate::tail::{self, Reading, Settle, Tail};

use kio::Lock;

mod fills;
use fills::{FillAsk, RangeFills, Recovery, Refusal};
mod fit;
mod linked;
pub(super) mod route_stream;
mod routed;
mod served;
#[cfg(feature = "_fuzz")]
pub use routed::{ClaimBench, ClaimShape};

mod announce;
mod datagrams;
mod driver;
mod handover;
mod ingest;
mod serve;
mod state;
mod sub_fill;
mod subscribe;

use announce::*;
use datagrams::*;
#[cfg(test)]
use driver::UniAccept;
pub(super) use driver::{Routes, SubscriberDriver};
use handover::{Handovers, Pump};
#[cfg(any(test, feature = "_fuzz", feature = "_kixel"))]
pub(crate) use ingest::FrameIngest;
use ingest::*;
use serve::*;
use state::*;
pub(super) use state::{Subscriber, SubscriberConfig};
use sub_fill::*;
use subscribe::*;

#[cfg(test)]
mod tests;
