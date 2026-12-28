// cargo run --example asymmetric
//
// Demonstrates asymmetric key usage where the private key signs tokens
// and the public key verifies them. This is the recommended approach for
// production: the relay only needs the public key.

use std::time::Duration;

fn main() -> anyhow::Result<()> {
	// Generate an ECDSA P-384 key pair.
	let private_key = moq_auth::SigningKey::generate(moq_auth::Algorithm::ES384, Some(moq_auth::KeyId::random()))?;
	println!("Private key:\n{}\n", private_key.to_base64()?);

	// Extract the public key for the relay.
	let public_key = private_key.verifying()?;
	println!("Public key (give this to the relay):\n{}\n", public_key.to_base64()?);

	// Sign a token with the private key.
	let claims = moq_auth::Claims::default()
		.with_root("rooms/meeting-123")
		.with_publish(["alice".parse()?])
		.with_subscribe([moq_auth::Prefix::all()])
		.with_expires(kio::clock::wall() + Duration::from_secs(3600))
		.with_issued(kio::clock::wall());

	let token = private_key.sign(&claims)?;
	println!("Signed token:\n{token}\n");

	// Verify with the public key (this is what the relay does).
	let verified = public_key.verify(&token)?;
	println!("Verified with public key:");
	println!("  root: {}", verified.root);
	println!("  publish: {:?}", verified.publish);
	println!("  subscribe: {:?}", verified.subscribe);

	Ok(())
}
