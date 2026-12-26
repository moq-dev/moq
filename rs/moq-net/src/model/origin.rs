#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
#[path = "origin/limited.rs"]
mod limited;
#[cfg(feature = "async")]
pub(crate) use limited::{Affected, Hold, Limited};

#[path = "origin/announce.rs"]
mod announce;
#[cfg(any(test, feature = "_fuzz"))]
#[path = "origin/bench.rs"]
mod bench;
#[path = "origin/consumer.rs"]
mod consumer;
#[path = "origin/driver.rs"]
mod driver;
#[cfg(feature = "async")]
#[path = "origin/feed.rs"]
mod feed;
#[path = "origin/front.rs"]
mod front;
#[path = "origin/judge.rs"]
mod judge;
#[path = "origin/producer.rs"]
mod producer;
#[path = "origin/request.rs"]
mod request;
#[path = "origin/route_info.rs"]
mod route_info;
#[path = "origin/routes.rs"]
mod routes;
#[path = "origin/scope.rs"]
mod scope;
#[path = "origin/state.rs"]
mod state;
#[path = "origin/table.rs"]
mod table;

use crate::path::Rejoin as _;
use crate::{broadcast, cache, stats, track};
use kio::Task;
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
	fmt,
	num::{NonZeroU64, NonZeroUsize},
	panic::RefUnwindSafe,
	sync::Arc,
	sync::atomic::{AtomicU64, AtomicUsize, Ordering},
	task::{Context, Poll, Wake, Waker, ready},
	time::Duration,
};

use super::{
	RequestQueue, WeakCache, WeakEntry,
	announced::AnnounceConsumer,
	follow::{Follow, Following},
	front::{Action, Candidate, Event, Front, Refusal, Upstream},
};
use crate::{
	Error, Identity, Path, Prefixes,
	clock::{Deadlines, Instant},
	coding::{BoundsExceeded, Decode, DecodeError, Decoder, Encode, EncodeError, Encoder, Form, varint},
	path,
	util::{Keepalive, SendCell, TaskSet, Tasks, TasksWeak},
};

// Re-export every public, crate-internal, and model-internal item at its original path.
#[cfg(all(test, feature = "async"))]
pub(crate) use announce::AnnounceProducer;
pub use announce::{Claim, Route};

#[cfg(test)]
pub(crate) use bench::ProduceTest;
#[cfg(all(test, feature = "async"))]
pub(crate) use bench::TestSelection;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use bench::{RivalBench, VerdictBench};

#[cfg(feature = "async")]
pub(crate) use consumer::Admission;
pub use consumer::Consumer;
pub(crate) use consumer::{Binding, Bindings};

pub use driver::Driver;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use driver::Footprint;
#[cfg(feature = "_relay")]
pub use driver::{Inspection, Provenance};
#[cfg(feature = "async")]
pub(crate) use feed::{Feed, FeedKey, Feeds};

pub use producer::{Announce, Producer, RouteEvent, RouteKind};

#[cfg(feature = "async")]
pub(crate) use request::Lookup;
pub(super) use request::Moved;
pub use request::{Consume, ListedClaim, Request, Requester, Requesting, Unlisted, UnlistedClaim};

pub use route_info::{Config, Cost, Incarnation, Priority, RouteInfo, RouteOptions};
pub(crate) use route_info::{Hop, Hops, InvalidHop, Lane};

pub use routes::Routes;

pub use scope::Link;
#[cfg(all(feature = "async", test))]
pub(crate) use scope::filed;
#[cfg(feature = "async")]
pub(crate) use scope::{DirectParams, Mounted, NodeFilter, validate_direct_path};

pub(crate) use table::Selection;
#[cfg(feature = "async")]
pub(crate) use table::{InterestChange, Interests, Landing, Owed, Snapshot};

// Private sibling items shared across submodules and `origin/tests.rs`.
use announce::*;
use driver::*;
use front::*;
use judge::*;
use request::*;
use route_info::*;
use routes::*;
use scope::*;
use state::*;
use table::*;

#[cfg(test)]
#[path = "origin/tests.rs"]
mod tests;
