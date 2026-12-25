use super::*;

async fn check_publish_fin(responses: Vec<u8>, clean: bool) {
	use crate::lite::test_transport::ScriptedSession;
	use crate::transport::poll::Session as _;
	let session = ScriptedSession::eof(responses);
	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), Version::Draft18);
	let mut messages = crate::ietf::request_stream::Messages::new(crate::driver::Transport::new(session.clone()));
	let mut done = ReadPublishDone::default();
	let result =
		kio::wait(|waiter| done.poll(waiter, &mut reader, Version::Draft18, &mut 0, &mut messages, |_| {})).await;
	if clean {
		assert_eq!(result.unwrap().stream_count, 0);
	} else {
		assert!(matches!(result, Err(Error::ProtocolViolation)));
	}
}

fn fin_responses(clean: bool) -> Vec<u8> {
	use crate::coding::Encode;
	let mut responses = Vec::new();
	if clean {
		crate::coding::Encoder::new(&mut responses, Version::Draft18.into())
			.varint(ietf::PublishDone::ID)
			.unwrap();
		ietf::PublishDone {
			status_code: ietf::PublishDoneStatus::TrackEnded.code(),
			stream_count: 0,
			reason_phrase: "done".into(),
		}
		.encode(
			&mut crate::coding::Encoder::new(&mut responses, Version::Draft18.into()),
			Version::Draft18,
		)
		.unwrap();
	}
	responses
}

#[kio::test]
async fn bare_fin_requires_publish_done() {
	for clean in [false, true] {
		check_publish_fin(fin_responses(clean), clean).await;
	}
}

#[kio::test]
#[ignore = "requires Bun; run by just test bare-fin in interop CI"]
async fn bare_fin_interop() {
	for clean in [false, true] {
		let responses = crate::test_interop::fin("moqt-18", false, clean, fin_responses(clean));
		check_publish_fin(responses, clean).await;
	}
}
