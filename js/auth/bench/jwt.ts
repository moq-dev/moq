import assert from "node:assert/strict";
import { Claims, Key, KeySet } from "../src/index.ts";

console.log("algorithm,keys,grants,sign_us_per_op,verify_us_per_op,match_us_per_op");
for (const algorithm of ["HS256", "ES256", "EdDSA"] as const) {
	const active = await Key.generate(algorithm, "active");
	const retired = await Promise.all(
		Array.from({ length: 255 }, async (_, i) => {
			const key = await Key.generate(algorithm, String(i));
			key.key_ops = ["verify"];
			return key;
		}),
	);
	for (const keys of [1, 16, 256]) {
		// Exercise the full search for both the signing key and the token's kid.
		const set = KeySet.new([...retired.slice(0, keys - 1), active]);
		for (const grants of [1, 16, 64]) {
			const publish = Array.from({ length: grants }, (_, i) => `room-${i}`);
			const claims = { root: "live", publish };
			const path = `live/room-${grants - 1}/camera`;
			const token = await KeySet.sign(set, claims);
			const verified = await KeySet.verify(set, token);
			assert.deepEqual(verified, claims);
			assert.throws(() => Claims.authorize(verified, "live/room-other"));
			const expired = await KeySet.sign(set, { ...claims, expires: 1 });
			await assert.rejects(KeySet.verify(set, expired));
			const signature = token.lastIndexOf(".") + 1;
			const forged =
				token.slice(0, signature) + (token[signature] === "A" ? "B" : "A") + token.slice(signature + 1);
			await assert.rejects(KeySet.verify(set, forged));

			const rounds = 64;
			const tokens: string[] = [];
			const results: Claims[] = [];
			const start = performance.now();
			for (let i = 0; i < rounds; i++) tokens.push(await KeySet.sign(set, claims));
			const signed = performance.now();
			for (const jwt of tokens) results.push(await KeySet.verify(set, jwt));
			const end = performance.now();
			for (const result of results) assert.deepEqual(result, claims);

			const matches = 1024;
			const permissions = [];
			const begin = performance.now();
			for (let i = 0; i < matches; i++) permissions.push(Claims.authorize(verified, path));
			const elapsed = performance.now() - begin;
			for (const { publish, subscribe } of permissions) {
				assert.equal(publish.size, 1);
				assert(publish.matches(""));
				assert.equal(subscribe.size, 0);
			}
			console.log(
				[
					algorithm,
					keys,
					grants,
					((signed - start) * 1000) / rounds,
					((end - signed) * 1000) / rounds,
					(elapsed * 1000) / matches,
				].join(","),
			);
		}
	}
}
