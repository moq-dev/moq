use super::*;

#[tokio::test]
async fn shutdown_can_begin_while_the_shared_client_opens() {
	moq_tokio::crypto::install_default();
	let dialers = Dialers::new();
	let result = dialers
		.shared_client(|| {
			assert!(
				dialers.state.try_lock().is_ok(),
				"client initialization holds the dialers lock"
			);
			assert!(futures_util::FutureExt::now_or_never(dialers.close()).is_none());
			Ok(moq_tokio::client::Config::default().init()?)
		})
		.unwrap();
	assert!(result.is_none(), "a client that lost the race was published");
	assert!(
		dialers
			.shared_client(|| panic!("opened after shutdown"))
			.unwrap()
			.is_none()
	);
	dialers.close().await;
}
