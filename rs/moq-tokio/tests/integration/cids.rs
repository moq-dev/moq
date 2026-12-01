//! An embedder's connection ID generators (`listen::Config::cids`), shared by the tests that
//! serve through one.

use std::sync::{Arc, Mutex};

use moq_tokio::quic::{CidGenerator, Cids, ConnectionId, RandomConnectionIdGenerator, Shard};

/// What every generator a [`Recorder`] built was built for, and the IDs each one issued.
#[derive(Clone, Default)]
pub(crate) struct Recorder {
	built: Arc<Mutex<Vec<Built>>>,
}

/// One endpoint's generator: the worker and shard it was built for, and every ID it issued.
#[derive(Clone, Debug)]
pub(crate) struct Built {
	pub(crate) worker: u16,
	pub(crate) shard: Option<Shard>,
	pub(crate) issued: Arc<Mutex<Vec<ConnectionId>>>,
}

impl Recorder {
	/// Generators wrapping a [`RandomConnectionIdGenerator`] that names each endpoint's shard, as
	/// an embedder observing its relay's IDs would.
	pub(crate) fn cids(&self) -> Cids {
		let built = self.built.clone();
		Cids::new(move |worker, shard| {
			let mut inner = RandomConnectionIdGenerator::default();
			if let Some(shard) = shard {
				inner
					.set_shard(shard.index(), shard.count())
					.set_generations(shard.generations());
			}
			let issued = Arc::new(Mutex::new(Vec::new()));
			built.lock().unwrap().push(Built {
				worker,
				shard,
				issued: issued.clone(),
			});
			Arc::new(Recording { inner, issued })
		})
	}

	/// Every generator built so far, in order.
	pub(crate) fn built(&self) -> Vec<Built> {
		self.built.lock().unwrap().clone()
	}
}

impl Built {
	/// Every ID this generator issued so far.
	pub(crate) fn issued(&self) -> Vec<ConnectionId> {
		self.issued.lock().unwrap().clone()
	}
}

struct Recording {
	inner: RandomConnectionIdGenerator,
	issued: Arc<Mutex<Vec<ConnectionId>>>,
}

impl CidGenerator for Recording {
	fn generate_cid(&self) -> ConnectionId {
		let cid = self.inner.generate_cid();
		self.issued.lock().unwrap().push(cid);
		cid
	}

	fn validate(&self, cid: ConnectionId) -> bool {
		self.inner.validate(cid)
	}

	fn cid_len(&self) -> usize {
		self.inner.cid_len()
	}

	fn entropy_bits(&self) -> u32 {
		self.inner.entropy_bits()
	}
}
