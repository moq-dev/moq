// cargo run --example basic

use std::time::Duration;

fn main() -> anyhow::Result<()> {
	// Generate an HMAC key with a random key ID.
	let key = moq_auth::SigningKey::generate(moq_auth::Algorithm::HS256, Some(moq_auth::KeyId::random()))?;

	// Serialize the key as base64url JWK JSON, the form `moq auth generate` writes.
	let key_str = key.to_base64()?;
	println!("Generated key:\n{key_str}\n");

	// Create claims for the token.
	let claims = moq_auth::Claims::default()
		.with_root("demo")
		.with_publish(["my-stream".parse()?]) // Can publish to demo/my-stream and below
		.with_subscribe([moq_auth::Prefix::all()]) // Can subscribe to anything under demo/
		.with_expires(kio::clock::wall() + Duration::from_secs(3600))
		.with_issued(kio::clock::wall());

	// Validate the claims (ensures at least one publish or subscribe path).
	claims.validate()?;

	// Sign a JWT token.
	let token = key.sign(&claims)?;
	println!("Signed token:\n{token}\n");

	// Verify the token.
	let verified = key.verifying().unwrap().verify(&token)?;
	println!("Verified claims:");
	println!("  root: {}", verified.root);
	println!("  publish: {:?}", verified.publish);
	println!("  subscribe: {:?}", verified.subscribe);

	// Scope the claims to a connection, the way a relay does. Connecting to
	// demo/my-stream consumes the "my-stream" grant, leaving publish access to the
	// path itself.
	let permissions = verified.authorize("demo/my-stream")?;
	println!("\nPermissions at demo/my-stream:");
	println!("  publish: {:?}", permissions.publish);
	println!("  subscribe: {:?}", permissions.subscribe);

	// Load the key back from its serialized form.
	let loaded: moq_auth::SigningKey = key_str.parse()?;
	let also_verified = loaded.verifying().unwrap().verify(&token)?;
	assert_eq!(also_verified.root, verified.root);
	println!("\nKey round-trip successful!");

	Ok(())
}
