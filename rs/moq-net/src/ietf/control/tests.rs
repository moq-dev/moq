use super::*;

#[test]
fn goaway_freezes_request_admission_at_current_progress() {
	for client in [false, true] {
		let control = Control::new(client);
		let first = u64::from(client);
		assert_eq!(control.goaway().unwrap(), RequestId(first));
		assert!(matches!(control.accept(RequestId(first)), Err(Error::GoingAway)));

		let control = Control::new(client);
		control.accept(RequestId(first)).unwrap();
		control.accept(RequestId(first + 2)).unwrap();
		assert_eq!(control.goaway().unwrap(), RequestId(first + 4));

		// A reordered stream skipped first + 2, which the cutoff still covers.
		let control = Control::new(client);
		control.accept(RequestId(first)).unwrap();
		control.accept(RequestId(first + 4)).unwrap();
		assert_eq!(control.goaway().unwrap(), RequestId(first + 6));
		control.accept(RequestId(first + 2)).unwrap();
		for id in [first + 6, first + 8] {
			assert!(matches!(control.accept(RequestId(id)), Err(Error::GoingAway)));
		}
		assert_eq!(control.goaway().unwrap(), RequestId(first + 6));
	}
}

#[test]
fn requests_need_the_peers_parity() {
	for client in [false, true] {
		let control = Control::new(client);
		let first = u64::from(client);
		for id in [first + 4, first, first + 2, first + 4] {
			control.accept(RequestId(id)).unwrap();
		}
		for id in [first ^ 1, (first + 4) ^ 1] {
			assert!(
				matches!(
					control.accept(RequestId(id)),
					Err(Error::Session(crate::ietf::error::session::INVALID_REQUEST_ID))
				),
				"accepted wrong-parity ID {id}"
			);
		}
	}
}

#[test]
fn ids_past_2_62_are_refused() {
	let control = Control::new(false);
	let top = (1 << 62) - 2;
	control.accept(RequestId(top)).unwrap();
	control.accept(RequestId(0)).unwrap();
	for id in [1 << 62, u64::MAX - 1] {
		assert!(matches!(
			control.accept(RequestId(id)),
			Err(Error::Session(crate::ietf::error::session::INVALID_REQUEST_ID))
		));
	}
	assert!(matches!(control.goaway(), Err(Error::Session(SessionError::Internal))));
}
