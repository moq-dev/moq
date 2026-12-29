use super::*;

fn color() -> Color {
	Color::infer(moq_video::Size::new(160, 120))
}

fn encoder() -> Encoder {
	let framerate = moq_video::FrameRate::new(30, 1).unwrap();
	let mut config = encode::Config::new(160, 120, framerate);
	config.backend = encode::Backend::Software;
	Encoder { config, color: color() }
}

/// A warmer whose jobs the test takes itself.
fn idle_warmer() -> Warmer {
	Warmer(Arc::new(watch::Sender::new(Work::default())))
}

fn next(warmer: &Warmer) -> Option<Job> {
	let mut job = None;
	warmer.0.send_if_modified(|work| {
		job = work.next();
		false
	});
	job
}

/// A source that replaces its ladder over and over while one encoder opens leaves only the last
/// ladder's to open, however many it went through, and the open it overtook keeps nothing.
#[tokio::test]
async fn a_churning_ladder_leaves_only_its_last_encoders_to_open() {
	let warmer = idle_warmer();
	let publish = || {
		let ladder: Vec<_> = (0..3).map(|_| Slot::new()).collect();
		warmer.encoders(ladder.iter().map(|slot| (slot.clone(), encoder())));
		ladder
	};
	let mut ladder = publish();
	let Some(Job::Encoder(overtaken, opening)) = next(&warmer) else {
		panic!("the first rung opens");
	};
	for _ in 0..100 {
		for slot in &ladder {
			warmer.retire(slot);
		}
		ladder = publish();
	}
	assert_eq!(warmer.0.borrow().encoders.len(), 3, "the backlog grew with the churn");

	let sink = Sink::open(&opening.config).await.unwrap();
	assert!(
		overtaken.opened(sink, opening.color).is_some(),
		"a retired rung kept an encoder"
	);
	for slot in &ladder {
		let Some(Job::Encoder(opening, _)) = next(&warmer) else {
			panic!("a published rung has no open");
		};
		assert!(Arc::ptr_eq(&opening.0, &slot.0));
	}
	assert!(next(&warmer).is_none(), "a retired rung is still to open");
}

/// Retired encoders close before anything opens, so a ladder change never holds two ladders'
/// sessions, and a dropped ladder closes its encoders and opens nothing more.
#[tokio::test]
async fn retired_encoders_close_before_others_open() {
	let warmer = idle_warmer();
	let (old, new) = (Slot::new(), Slot::new());
	assert!(old.begin());
	let sink = Sink::open(&encoder().config).await.unwrap();
	assert!(old.opened(sink, color()).is_none());

	warmer.encoders([(new.clone(), encoder())]);
	warmer.retire(&old);
	assert!(matches!(next(&warmer), Some(Job::Close(sinks)) if sinks.len() == 1));

	let work = warmer.0.clone();
	drop(warmer);
	assert!(matches!(next(&Warmer(work)), Some(Job::End)));
}

/// A session never waits behind the opens of other rungs, and the warmer opens none for a rung
/// whose session opened its own.
#[tokio::test]
async fn a_session_ahead_of_the_warmer_opens_its_own() {
	let warmer = idle_warmer();
	let slot = Slot::new();
	warmer.encoders([(slot.clone(), encoder())]);
	assert!(slot.claim().await.is_none());
	assert!(next(&warmer).is_none(), "opened a second encoder beside the session's");

	// What the session leaves is there for the next one, until the rung retires.
	let sink = Sink::open(&encoder().config).await.unwrap();
	assert!(slot.park(sink, color()).is_none());
	let (sink, _) = slot.claim().await.expect("the parked encoder");
	warmer.retire(&slot);
	assert!(slot.park(sink, color()).is_some(), "a retired rung kept an encoder");
	assert!(slot.claim().await.is_none());
}

/// A failed open leaves a waiting session to open its own encoder, and report why it cannot.
#[tokio::test]
async fn a_failed_open_releases_the_waiting_session() {
	let slot = Slot::new();
	assert!(slot.begin());
	let mut claim = std::pin::pin!(slot.claim());
	assert!(futures_util::poll!(&mut claim).is_pending());
	slot.failed();
	assert!(claim.await.is_none());
}
