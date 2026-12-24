use std::sync::mpsc;

use super::super::test::{pointer, shape};
use super::*;

/// A sampler that rests until the test wakes it.
struct Script {
	samples: mpsc::Sender<Result<Option<Pointer>, Error>>,
	sampler: Sampler,
}

impl Script {
	async fn start(chan: &Arc<FrameChannel>) -> (Self, Consumer) {
		let (samples, script) = mpsc::channel();
		let mut last = None;
		let open = move || {
			Ok(move || {
				if let Ok(sample) = script.try_recv() {
					last = sample?;
				}
				Ok(last.clone())
			})
		};
		let (sampler, consumer) = Sampler::spawn_paced(chan.clone(), std::thread::park, open)
			.await
			.unwrap();
		(Self { samples, sampler }, consumer)
	}

	/// Take one more sample, and find the pointer as given.
	fn sample(&self, sample: Result<Option<Pointer>, Error>) {
		self.samples.send(sample).unwrap();
		self.wake();
	}

	fn wake(&self) {
		self.sampler.thread.as_ref().unwrap().thread().unpark();
	}
}

#[tokio::test]
async fn sampling_reports_until_the_capture_ends() {
	let chan = FrameChannel::new();
	let (script, mut consumer) = Script::start(&chan).await;
	assert_eq!(consumer.next().await.unwrap().pointer, None);
	let moved = pointer(&shape(1), 1);
	script.sample(Ok(moved.clone()));
	assert_eq!(consumer.next().await.unwrap().pointer, moved);

	// The capture ends while its stream, and so the sampler, is still held.
	chan.close();
	script.wake();
	assert!(consumer.next().await.is_none());
}

#[tokio::test]
async fn dropping_the_sampler_ends_the_report() {
	let chan = FrameChannel::new();
	let (script, mut consumer) = Script::start(&chan).await;
	assert!(consumer.next().await.is_some());
	drop(script);
	assert!(consumer.next().await.is_none());
	assert!(!chan.closed());
}

#[tokio::test]
async fn an_unsupported_cursor_fails_the_open_and_a_lost_one_the_capture() {
	let chan = FrameChannel::new();
	let refuse = || Err::<fn() -> Result<Option<Pointer>, Error>, _>(Error::Unsupported("no cursor".into()));
	assert!(matches!(
		Sampler::spawn(chan.clone(), refuse).await.map(|_| ()),
		Err(Error::Unsupported(_))
	));
	let refuse = || Ok(|| Err(Error::Unsupported("no shape".into())));
	assert!(matches!(
		Sampler::spawn(chan.clone(), refuse).await.map(|_| ()),
		Err(Error::Unsupported(_))
	));
	assert!(!chan.closed());

	let (script, mut consumer) = Script::start(&chan).await;
	assert!(consumer.next().await.is_some());
	script.sample(Err(Error::SourceUnavailable("gone".into())));
	assert!(consumer.next().await.is_none());
	assert!(matches!(chan.recv().await, Err(Error::SourceUnavailable(_))));
}
