# Migrating kixel-net

How to update your code for each breaking change, newest first.

## 0.1 -> 0.2

### `transport::poll::Session::send_datagram` is gone ([#14733](https://github.com/moq-dev/moq/pull/14733))

Send with `send_datagram_buf`, which takes any `bytes::Buf`: `session.send_datagram_buf(&mut payload, options)`.
A custom transport implements it directly, as it no longer has a default. Consume the whole buffer on success:

```rust
fn send_datagram_buf(
	&self,
	payload: &mut dyn bytes::Buf,
	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
) -> Result<(), Self::Error> {
	// A transport that needs contiguous bytes copies them out.
	let payload = payload.copy_to_bytes(payload.remaining());
	...
}
```
