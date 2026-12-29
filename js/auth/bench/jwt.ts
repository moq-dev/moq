import assert from "node:assert/strict";
import { Claims, SigningKey, VerifyingSet } from "../src/index.ts";

console.log("algorithm,keys,grants,sign_us_per_op,verify_us_per_op,match_us_per_op");
for (const algorithm of ["HS256", "ES256", "EdDSA"] as const) {
	const active = await SigningKey.generate(algorithm, "active");
	const retired = await Promise.all(
		Array.from({ length: 255 }, (_, i) => SigningKey.generate(algorithm, String(i)).then((key) => key.verifying())),
	);
	for (const keys of [1, 16, 256]) {
		// Include the active verifier alongside rotated keys.
		const set = new VerifyingSet([...retired.slice(0, keys - 1), await active.verifying()]);
		for (const grants of [1, 16, 64]) {
			const publish = Array.from({ length: grants }, (_, i) => `room-${i}`);
			const claims = { root: "live", publish };
			const path = `live/room-${grants - 1}/camera`;
			const token = await active.sign(claims);
			const verified = await set.verify(token);
			assert.deepEqual(verified, claims);
			assert.throws(() => Claims.authorize(verified, "live/room-other"));
			const expired = await active.sign({ ...claims, expires: 1 });
			await assert.rejects(set.verify(expired));
			const signature = token.lastIndexOf(".") + 1;
			const forged =
				token.slice(0, signature) + (token[signature] === "A" ? "B" : "A") + token.slice(signature + 1);
			await assert.rejects(set.verify(forged));

			const rounds = 64;
			const tokens: string[] = [];
			const results: Claims[] = [];
			const start = performance.now();
			for (let i = 0; i < rounds; i++) tokens.push(await active.sign(claims));
			const signed = performance.now();
			for (const jwt of tokens) results.push(await set.verify(jwt));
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
