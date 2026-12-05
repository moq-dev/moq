use crate::driver::Transport;
use crate::transport::poll::Session as _;
use std::task::{Poll, ready};

use super::{Message, Version};
use crate::{
	Error,
	coding::{Decode, DecodeError, Decoder, Stream, Writer},
};

/// Whether the requester finishing its messages withdraws a request on `version`.
///
/// Draft 18 asks for a reset or STOP_SENDING (section 3.3.2) and names a FIN as a cancel only for
/// SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS (section 6.1), but our own draft-18 requesters cancel
/// by FIN, so we read one that way. TRACK_STATUS passes `false` instead: nothing can follow it, so
/// a requester may FIN right after it (moxygen does). FETCH passes `false` too: its cancel is a
/// STOP_SENDING on the request stream (section 5.2), and a relay that proxies a FETCH may FIN
/// right after sending it (cloudflare/moq-rs does).
pub(super) fn fin_cancels(version: Version) -> bool {
	matches!(version, Version::Draft18)
}

/// Watch abrupt cancellation after the requester has finished sending messages, and its FIN
/// where `fin_cancels`.
pub(super) fn poll_cancel(
	stream: &mut Stream<Transport, Version>,
	finished: &mut bool,
	messages: &mut Messages,
	fin_cancels: bool,
	waiter: &kio::Waiter,
) -> Poll<Result<(), Error>> {
	if !*finished {
		match messages.poll_end(&mut stream.reader, waiter) {
			Poll::Ready(Ok(())) if !fin_cancels => *finished = true,
			Poll::Ready(result) => return Poll::Ready(result),
			Poll::Pending => {}
		}
	}
	stream.writer.poll_closed(waiter)
}

/// Watch for the requester ending a request it has not been answered on yet, without consuming
/// what it sent meanwhile: a waiting message (an update, say) ends the watch on the reader and
/// is read once the request is answered. A withdrawal queued behind an update is therefore seen
/// only then; until the verifier answers, the requester holds nothing but its own slot. A FIN
/// withdraws it only where `fin_cancels`.
pub(super) fn poll_withdrawn(
	stream: &mut Stream<Transport, Version>,
	fin_cancels: bool,
	waiter: &kio::Waiter,
) -> Poll<()> {
	if stream.writer.poll_closed(waiter).is_ready() {
		return Poll::Ready(());
	}
	match stream.reader.poll_has_more(waiter) {
		Poll::Ready(Ok(false)) if fin_cancels => Poll::Ready(()),
		Poll::Ready(Err(_)) => Poll::Ready(()),
		_ => Poll::Pending,
	}
}

/// One whole `[type][length][body]` message off a request stream, decoded at once so a read
/// dropped part-way consumes nothing.
#[derive(Debug)]
pub(crate) struct Framed(pub(crate) u64, pub(crate) super::Body);

impl<'a> Decode<'a, Version> for Framed {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let id = r.varint()?;
		let start = r.position();
		let body = super::Body::decode(r, version)?;
		r.control = Some(super::message::control(id));
		r.uncounted = start;
		Ok(Self(id, body))
	}
}

/// A message following the request on a request stream: `T`, or a GOAWAY migrating this
/// one request (draft-22 section 9.2).
#[derive(Debug)]
pub(crate) enum Next<T> {
	Message(T),
	/// `redirect` is whether it names a new session, which only a server may do.
	GoAway {
		redirect: bool,
	},
}

impl<'a, T: Decode<'a, Version>> Decode<'a, Version> for Next<T> {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let mut peek = r.clone();
		// A type cut short falls through to `T`, whose own read of it records what it
		// needed on `r`, where the reader looks for it.
		if peek.varint().is_ok_and(|id| id == super::GoAway::ID) {
			*r = peek;
			r.uncounted = r.position();
			let msg = super::GoAway::decode(r, version)?;
			// Draft-18's Request ID belongs on the control stream only.
			if msg.request_id.is_some() {
				return Err(DecodeError::InvalidValue);
			}
			return Ok(Self::GoAway {
				redirect: !msg.new_session_uri.is_empty(),
			});
		}
		T::decode(r, version).map(Self::Message)
	}
}

/// The GOAWAYs the peer sent on one request stream (draft-22 section 9.2).
pub(super) struct GoAways {
	/// Our own role: a client's peer is a server, which may name a new session.
	client: bool,
	seen: bool,
}

impl GoAways {
	pub fn new(client: bool) -> Self {
		Self { client, seen: false }
	}

	/// Note a GOAWAY: the first is legal, but a second one, or a client naming a new
	/// session, closes the session.
	pub fn receive(&mut self, redirect: bool) -> Result<(), Error> {
		if std::mem::replace(&mut self.seen, true) || (redirect && !self.client) {
			return Err(Error::Session(crate::SessionError::ProtocolViolation));
		}
		Ok(())
	}

	/// Read the next `T`, consuming at most one GOAWAY before it.
	pub fn poll_next<T: for<'a> Decode<'a, Version> + std::fmt::Debug, R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut crate::coding::Reader<R, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<T>, Error>> {
		loop {
			match ready!(reader.poll_decode_maybe::<Next<T>>(waiter))? {
				Some(Next::GoAway { redirect }) => self.receive(redirect)?,
				Some(Next::Message(message)) => return Poll::Ready(Ok(Some(message))),
				None => return Poll::Ready(Ok(None)),
			}
		}
	}
}

/// The messages on one request stream, keeping GOAWAY validation across response phases.
pub(super) struct Messages {
	session: Transport,
	goaways: GoAways,
}

impl Messages {
	pub fn new(session: Transport, client: bool) -> Self {
		Self {
			session,
			goaways: GoAways::new(client),
		}
	}

	pub fn failed(&mut self, err: Error) -> Error {
		if super::subscriber::is_protocol_violation(&err) {
			self.session.close(
				super::error::to_session_code(&crate::SessionError::from(&err)),
				&err.to_string(),
			);
		}
		err
	}

	pub fn receive(&mut self, redirect: bool) -> Result<(), Error> {
		self.goaways.receive(redirect).map_err(|err| self.failed(err))
	}

	/// The next complete frame, consuming at most one GOAWAY without ending the request.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next<R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut crate::coding::Reader<R, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<Framed>, Error>> {
		self.goaways.poll_next(reader, waiter).map_err(|err| self.failed(err))
	}

	/// The next complete frame, where the request stream ending first breaks the protocol.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_message<R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut crate::coding::Reader<R, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Framed, Error>> {
		match ready!(self.poll_next(reader, waiter))? {
			Some(framed) => Poll::Ready(Ok(framed)),
			None => Poll::Ready(Err(self.failed(Error::Session(crate::SessionError::ProtocolViolation)))),
		}
	}

	pub fn poll_end<R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut crate::coding::Reader<R, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		match ready!(self.poll_next(reader, waiter))? {
			None => Poll::Ready(Ok(())),
			Some(_) => Poll::Ready(Err(self.failed(Error::UnexpectedMessage))),
		}
	}
}

/// End a request stream with the refusal buffered on it: [`Deliver`] owning the stream.
pub(super) struct Reject {
	stream: Stream<Transport, Version>,
	/// Why the refusal could not be buffered, which the first poll reports.
	failed: Option<Error>,
	deliver: Deliver,
}

impl Reject {
	/// Refuse a request with its complete REQUEST_ERROR.
	pub(super) fn new(mut stream: Stream<Transport, Version>, error: super::RequestError<'_>) -> Self {
		let buffered = stream.writer.buffer_message(super::RequestError::ID, &error);
		Self::buffered(stream, buffered)
	}

	/// Deliver the refusal `buffered` put on `stream`, or fail with why it could not.
	pub(super) fn buffered(stream: Stream<Transport, Version>, buffered: Result<(), Error>) -> Self {
		Self {
			stream,
			failed: buffered.err(),
			deliver: Deliver::new(),
		}
	}

	/// Ready once the refusal is delivered; see [`Deliver`].
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(err) = self.failed.take() {
			return Poll::Ready(Err(err));
		}
		self.deliver.poll(waiter, &mut self.stream.writer)
	}
}

/// Abandon a request we sent: STOP_SENDING, then our FIN and its acknowledgement.
///
/// There is no message for it, only the stream itself: a FIN is explicitly not a
/// cancellation (draft-22 section 6.4.2.2), so section 6.4.2.3's pair applies, an endpoint
/// that has already FINed its sending direction cancels with STOP_SENDING on the receiving
/// one. Finishing alone would leave the writer's Drop free to RESET_STREAM, discarding what
/// was already written, so the writer is closed instead; a request the peer's send window
/// held back resets.
pub(super) struct Cancel {
	/// Held until the close settles, as the request stream it belongs to.
	_reader: crate::coding::Reader<crate::transport::boxed::RecvStream, Version>,
	closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
}

impl Cancel {
	pub(super) fn new(stream: Stream<Transport, Version>) -> Self {
		let Stream { writer, mut reader } = stream;
		// STOP_SENDING needs no acknowledgement, so it goes first and the wait covers only
		// what we still have to deliver.
		reader.abort(&Error::Stream(crate::StreamError::Cancel));
		let closing = match writer.closing() {
			Ok(closing) => Some(closing),
			Err(err) => {
				tracing::debug!(%err, "failed to close the subscribe stream");
				None
			}
		};
		Self {
			_reader: reader,
			closing,
		}
	}

	/// Ready once the peer acknowledges our FIN, or the stream dies.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Some(closing) = &mut self.closing {
			if let Err(err) = ready!(closing.poll(waiter)) {
				tracing::debug!(%err, "failed to close the subscribe stream");
			}
			self.closing = None;
		}
		Poll::Ready(())
	}
}

/// Deliver the last message buffered on a response: flush it, then finish the stream and
/// wait for the peer's acknowledgement.
///
/// Only the flush can fail: a peer dropping the response once it has read it is a normal
/// end. The acknowledgement releases the stream, so dropping the writer resets nothing.
pub(super) struct Deliver {
	state: DeliverState,
}

#[kio::machine(self.state: DeliverState)]
impl Deliver {
	pub(super) fn new() -> Self {
		Self {
			state: DeliverState::Start,
		}
	}

	pub(super) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Poll<Result<(), Error>> {
		wait!(Flush => writer.poll_flush(waiter))?;
		let finished: bool = writer.finish().is_ok();
		let _ = wait!(Close => match *finished {
			true => writer.poll_close(waiter),
			false => Poll::Ready(Ok(())),
		});
		Poll::Ready(Ok(()))
	}
}

/// Buffer the REQUEST_ERROR refusing a `kind` request with `err`.
pub(super) fn buffer_error<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	kind: super::error::request::Kind,
	err: &Error,
	reason: &str,
	version: Version,
) -> Result<(), Error> {
	let error = super::RequestError::refuse(err, kind, reason, version);
	writer.buffer_message(super::RequestError::ID, &error)
}

/// A framed subscription update, preserving omitted preferences.
#[derive(Debug)]
pub(crate) struct Update {
	/// The update's own Request ID.
	pub(super) request_id: super::RequestId,
	pub(super) priority: Option<u8>,
	/// Why the update is refused, which fails the subscription: [`StreamError::GoingAway`],
	/// [`StreamError::NotSupported`], a
	/// [`DecodeError::MalformedAuthToken`] for tokens that repeat, or a
	/// [`DecodeError::MultipleAuthTokens`] for more than one token.
	pub(super) refused: Option<Error>,
	/// The AUTHORIZATION TOKEN renewing the request's credential.
	pub(super) authorization_token: Option<super::token::RequestToken>,
	/// NEW_GROUP_REQUEST, which only a track advertising DYNAMIC_GROUPS takes.
	pub(super) new_group: Option<u64>,
	/// FORWARD, `None` when unchanged.
	pub(super) forward: Option<bool>,
	/// The new Location Filter replacing the subscription's requested range.
	pub(super) filter: Option<super::Filter>,
	/// FILL_PARAMETERS (draft-22): the backfill requested with this update.
	pub(super) fill: Option<super::Fill>,
}

impl Update {
	/// Decode the message body, after its type and length.
	fn decode_body(data: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		use super::{Fill, Filter, Opaque, RequestId};
		let request_id = RequestId::decode(data, version)?;
		decode_params!(data, version,
			0x02 => object_timeout: Option<u64>,
			0x03 => token: Vec<super::token::RequestToken>,
			0x06 => subgroup_timeout: Option<u64>,
			0x10 => forward: Option<bool> where !version.paused(),
			0x11 => paused: Option<bool> where version.paused(),
			0x20 => priority: Option<u8>,
			0x21 => filter: Option<Filter>,
			0x23 => fill: Option<Fill> where Filter::is_draft20(version),
			0x25 => subgroup_filter: Vec<Opaque> where super::subscribe::has_range_filters(version),
			0x26 => object_filter: Vec<Opaque> where super::subscribe::has_range_filters(version),
			0x27 => priority_filter: Vec<Opaque> where super::subscribe::has_range_filters(version),
			0x28 => property_filter: Vec<Opaque> where super::subscribe::has_range_filters(version),
			0x29 => track_filter: Vec<Opaque> where super::subscribe::has_range_filters(version),
			0x32 => new_group: Option<u64>,
		);
		if !data.is_empty() {
			return Err(DecodeError::InvalidValue);
		}
		// TRACK_PROPERTY_FILTER belongs only to SUBSCRIBE_TRACKS and its updates.
		if !track_filter.is_empty() {
			return Err(DecodeError::InvalidValue);
		}
		let unsupported = !subgroup_filter.is_empty()
			|| !object_filter.is_empty()
			|| !priority_filter.is_empty()
			|| !property_filter.is_empty();
		let (refused, authorization_token) = Self::refused(token, unsupported);
		Ok(Self {
			request_id,
			priority,
			refused,
			authorization_token,
			new_group,
			forward: Version::forward_state(forward, paused),
			filter,
			fill,
		})
	}

	/// Why an update is refused, if it is, and the token it carries. A token refusal comes
	/// first: section 8.9 rejects an update whose tokens repeat, which says more than that we
	/// do not support it.
	fn refused(
		tokens: Vec<super::token::RequestToken>,
		unsupported: bool,
	) -> (Option<Error>, Option<super::token::RequestToken>) {
		match super::token::single(tokens) {
			Err(err) => (Some(err.into()), None),
			Ok(token) => (
				unsupported.then_some(Error::Stream(crate::StreamError::NotSupported)),
				token,
			),
		}
	}
}

impl<'a> Decode<'a, Version> for Update {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if r.varint()? != super::SubscribeUpdate::ID {
			return Err(DecodeError::InvalidValue);
		}
		let start = r.position();
		let size = super::message::decode_length(r, version)?;
		let mut data = r.sub(size)?;
		// The complete frame is present; a short field inside it is malformed.
		let update = Self::decode_body(&mut data, version).map_err(DecodeError::complete)?;
		r.control = Some(super::message::control(super::SubscribeUpdate::ID));
		r.uncounted = start;
		Ok(update)
	}
}

/// The namespace-only parameters of a REQUEST_UPDATE.
#[derive(Debug)]
pub(crate) struct NamespaceUpdate {
	pub(super) authorization_token: Option<super::token::RequestToken>,
	pub(super) request_id: super::RequestId,
	pub(super) prefix: Option<crate::Path>,
	pub(super) refused: Option<Error>,
}

#[derive(Debug)]
struct NamespacePrefix(crate::Path);

impl super::parameters::Param for NamespacePrefix {
	fn param_encode(&self, w: &mut crate::coding::Encoder<'_>, _: Version) -> Result<(), crate::coding::EncodeError> {
		super::namespace::encode_namespace(w, &self.0)
	}
	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		Ok(Self(super::namespace::decode_namespace(r)?))
	}
}

impl<'a> Decode<'a, Version> for NamespaceUpdate {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if r.varint()? != super::SubscribeUpdate::ID {
			return Err(DecodeError::InvalidValue);
		}
		let start = r.position();
		let size = super::message::decode_length(r, version)?;
		let mut data = r.sub(size)?;
		let mut decode = || {
			let request_id = super::RequestId::decode(&mut data, version)?;
			decode_params!(&mut data, version,
				0x03 => token: Vec<super::token::RequestToken>,
				0x34 => prefix: Option<NamespacePrefix>,
			);
			if !data.is_empty() {
				return Err(DecodeError::InvalidValue);
			}
			let (authorization_token, refused) = match super::token::single(token) {
				Ok(token) => (token, None),
				Err(err) => (None, Some(err.into())),
			};
			Ok(Self {
				request_id,
				prefix: prefix.map(|p| p.0),
				authorization_token,
				refused,
			})
		};
		let update = decode().map_err(DecodeError::complete)?;
		r.control = Some(super::message::control(super::SubscribeUpdate::ID));
		r.uncounted = start;
		Ok(update)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A message of type `id` with `version`'s Message Length, as it sits on a request stream.
	fn framed(version: Version, id: u8, body: &[u8]) -> Vec<u8> {
		let mut frame = vec![id];
		frame.extend(super::super::message::length_bytes(body.len(), version));
		frame.extend_from_slice(body);
		frame
	}

	#[kio::test]
	async fn request_messages_keep_goaway_state_across_response_phases() {
		use crate::lite::test_transport::ScriptedSession;
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			// GOAWAY, REQUEST_OK, then another GOAWAY on the same stream.
			let goaway = framed(version, 0x10, &[0, 0]);
			let script = [goaway.clone(), framed(version, 0x07, &[]), goaway].concat();
			let session = ScriptedSession::eof(script);
			let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let mut messages = Messages::new(crate::driver::Transport::new(session.clone()), true);
			assert_eq!(messages.message(&mut stream.reader).await.unwrap().0, 0x07);
			assert!(matches!(
				messages.message(&mut stream.reader).await,
				Err(Error::Session(crate::SessionError::ProtocolViolation))
			));
			assert_eq!(session.log.closes()[0].0, 0x03, "{version}");
		}
	}

	/// A request-stream message counts as its sender counts it: the length and body, not the
	/// type that selects it, including a GOAWAY read ahead of the response.
	#[kio::test]
	async fn request_stream_messages_count_without_their_type() {
		use crate::lite::test_transport::ScriptedSession;
		use crate::stats::{Message, Registry, Tier};
		let registry = Registry::new(Default::default());
		let stats = registry
			.tier(Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
		let version = Version::Draft22;
		let session = ScriptedSession::new(vec![0x10, 0, 2, 0, 0, 0x07, 0, 0]);
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap()
			.with_stats(&stats);
		let mut messages = Messages::new(crate::driver::Transport::new(session.clone()), true);
		assert_eq!(messages.message(&mut stream.reader).await.unwrap().0, 0x07);
		let rx = |class| {
			let rows = registry.snapshot().control();
			rows.into_iter().find(|row| row.1 == class).map(|row| row.2.rx)
		};
		assert_eq!(rx(Message::Goaway), Some(4));
		assert_eq!(rx(Message::Other), Some(2));
	}

	#[kio::test]
	async fn a_goaway_does_not_cancel_a_pending_request() {
		use crate::lite::test_transport::ScriptedSession;
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			let session = ScriptedSession::new(framed(version, 0x10, &[0, 0]));
			let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let mut messages = Messages::new(crate::driver::Transport::new(session.clone()), false);
			let mut finished = false;
			assert!(
				futures::poll!(kio::wait(|waiter| poll_cancel(
					&mut stream,
					&mut finished,
					&mut messages,
					fin_cancels(version),
					waiter,
				)))
				.is_pending(),
				"{version}"
			);
			assert!(session.log.closes().is_empty());
			// A second GOAWAY is still session-fatal while the response is pending.
			session.push(&framed(version, 0x10, &[0, 0]));
			assert!(matches!(
				futures::poll!(kio::wait(|waiter| poll_cancel(
					&mut stream,
					&mut finished,
					&mut messages,
					fin_cancels(version),
					waiter,
				))),
				Poll::Ready(Err(Error::Session(crate::SessionError::ProtocolViolation)))
			));
			assert_eq!(session.log.closes()[0].0, 0x03);
		}
	}

	#[test]
	fn delivery_timeouts_on_subscription_updates_are_accepted() {
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			// Request ID 2; OBJECT_DELIVERY_TIMEOUT=7, SUBGROUP_DELIVERY_TIMEOUT=9.
			let mut buf = bytes::Bytes::from_static(&[2, 2, 0x02, 7, 0x04, 9]);
			let update = crate::coding::decode_buf(&mut buf, version, Update::decode_body).unwrap();
			assert!(update.refused.is_none(), "{version}: {:?}", update.refused);
		}
	}

	#[test]
	fn track_property_filter_on_subscription_update_is_a_protocol_violation() {
		let version = Version::Draft22;
		let mut buf = bytes::Bytes::from_static(&[2, 1, 0x29, 2, 0, 0]);
		let error = crate::coding::decode_buf(&mut buf, version, Update::decode_body).unwrap_err();
		assert_eq!(
			super::super::error::to_session_code(&crate::SessionError::from(&Error::from(error))),
			0x03
		);
	}

	/// TRACK_PROPERTY_FILTER (0x29) belongs only to SUBSCRIBE_TRACKS updates, so on a
	/// SUBSCRIBE_NAMESPACE's it closes the session.
	#[test]
	fn track_property_filter_on_namespace_update_closes() {
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			// REQUEST_UPDATE: Request ID 2 and no parameters is a valid update, so the
			// refusal below is the parameter's and not the framing's.
			let mut buf = bytes::Bytes::from(framed(version, 0x02, &[2, 0]));
			let decoded = crate::coding::decode_buf(&mut buf, version, |r, v| NamespaceUpdate::decode(r, v));
			assert!(decoded.is_ok(), "{version}");

			// Request ID 2, one parameter: 0x29 with a two-byte value.
			let mut buf = bytes::Bytes::from(framed(version, 0x02, &[2, 1, 0x29, 2, 0, 0]));
			let decoded = crate::coding::decode_buf(&mut buf, version, |r, v| NamespaceUpdate::decode(r, v));
			assert!(decoded.is_err(), "{version}");
		}
	}

	/// TRACK_NAMESPACE_PREFIX (0x34) updates a SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS only,
	/// so on a subscription's REQUEST_UPDATE it closes the session instead of being acked.
	#[test]
	fn namespace_prefix_on_subscription_update_closes() {
		// Request ID 2, one parameter: TRACK_NAMESPACE_PREFIX, a one-field namespace "a".
		let mut buf = bytes::Bytes::from_static(&[0x02, 0x01, 0x34, 0x01, 0x01, b'a']);
		assert!(crate::coding::decode_buf(&mut buf, Version::Draft18, Update::decode_body).is_err());

		// The same update with only a priority is accepted.
		let mut buf = bytes::Bytes::from_static(&[0x02, 0x01, 0x20, 0x05]);
		let update = crate::coding::decode_buf(&mut buf, Version::Draft18, Update::decode_body).unwrap();
		assert_eq!(update.priority, Some(5));
		assert!(update.refused.is_none());
	}
}
