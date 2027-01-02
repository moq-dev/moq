import { afterEach, beforeEach, expect, test } from "bun:test";
import { createHmac } from "node:crypto";
import { type Installed, Wall, wall } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { base64url, CompactSign, decodeJwt, exportJWK, generateKeyPair, SignJWT } from "jose";
import type { Algorithm } from "./algorithm.ts";
import { Claims } from "./claims.ts";
import { INSECURE_TEST_RS256_OTHER, INSECURE_TEST_RSA_KEYS } from "./insecure-test-keys.ts";
import { Jwk, KeyIdSchema, SigningKey } from "./key.ts";

// Helper function to encode JSON to base64url
function encodeJwk(obj: unknown): string {
	const jsonString = JSON.stringify(obj);
	const data = new TextEncoder().encode(jsonString);
	return base64url.encode(data);
}

const testKey = {
	alg: "HS256",
	key_ops: ["sign", "verify"],
	kty: "oct",
	k: "dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEyNTY", // "test-secret-that-is-long-enough-for-hmac-sha256" in base64url
	kid: "test-key-1",
} as const;

const testClaims = {
	root: "test-path",
	publish: ["test-pub"],
	subscribe: ["test-sub"],
	expires: Math.floor(wall().asUnixMillis() / 1000 + 60), // 1 minute from now in seconds
	issued: Math.floor(wall().asUnixMillis() / 1000), // now in seconds
};

type AsymmetricAlgorithm = Exclude<Algorithm, "HS256" | "HS384" | "HS512">;

async function generateAsymmetricKeyPair(
	alg: AsymmetricAlgorithm,
): Promise<{ privateEncoded: string; publicEncoded: string }> {
	const { privateKey, publicKey } = await generateKeyPair(alg, { extractable: true });
	const privateJwk = await exportJWK(privateKey);
	const publicJwk = await exportJWK(publicKey);

	return {
		privateEncoded: encodeJwk({
			...privateJwk,
			alg,
			key_ops: ["sign", "verify"],
			kid: `test-${alg}`,
		}),
		publicEncoded: encodeJwk({
			...publicJwk,
			alg,
			key_ops: ["verify"],
			kid: `test-${alg}`,
		}),
	};
}

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

test("verify refuses unsafe signed payloads without dropping their restrictions", async () => {
	clock.stepWall(Wall.unixMillis(1_000_000));
	try {
		const key = Jwk.parse(encodeJwk(testKey));
		const secret = new TextEncoder().encode("test-secret-that-is-long-enough-for-hmac-sha256");
		const signed = (payload: Record<string, unknown>, header = { alg: "HS256", kid: testKey.kid as string }) =>
			new SignJWT(payload).setProtectedHeader(header).sign(secret);
		for (const payload of [
			{ custom: "refused", exp: 1 },
			{},
			{ publish: [] },
			{ publish: [""], exp: 1000 },
			{ publish: [""], nbf: 1001 },
			{ publish: [""], subscribe: { path: "alice", rate: 8000 } },
			{ publish: { path: ["alice"], rate: 0 }, subscribe: [""] },
			{ publish: { path: ["alice"] }, subscribe: [""] },
		]) {
			await expect((await Jwk.intoVerifying(key)).verify(await signed(payload))).rejects.toThrow();
		}
		await expect(
			(await Jwk.intoVerifying(key)).verify(await signed({ publish: [""], exp: 1001, nbf: 1000 })),
		).resolves.toMatchObject({
			publish: [""],
		});
		// A payload serde_json refuses: invalid UTF-8, a repeated claim, or a lone surrogate.
		const raw = (payload: Uint8Array) =>
			new CompactSign(payload).setProtectedHeader({ alg: "HS256", kid: testKey.kid as string }).sign(secret);
		const text = (payload: string) => raw(new TextEncoder().encode(payload));
		await expect((await Jwk.intoVerifying(key)).verify(await text('{"publish":[""]}'))).resolves.toMatchObject({
			publish: [""],
		});
		for (const token of [
			await raw(
				new Uint8Array([
					...new TextEncoder().encode('{"publish":["'),
					0xff,
					...new TextEncoder().encode('"]}'),
				]),
			),
			await text('{"publish":[""],"publish":["alice"]}'),
			await text('{"publish":["\\ud800"]}'),
		]) {
			await expect((await Jwk.intoVerifying(key)).verify(token)).rejects.toThrow(/Failed to parse token claims/);
		}
		await expect(
			(await Jwk.intoVerifying(key)).verify(await signed({ publish: [""] }, { alg: "HS256", kid: "other" })),
		).rejects.toThrow(/kid/);
		await expect(
			(await Jwk.intoVerifying(key)).verify(await signed({ publish: [""] }, { alg: "HS384", kid: testKey.kid })),
		).rejects.toThrow();
	} finally {
	}
});

test("verify rejects duplicate protected-header members before cryptographic verification", async () => {
	const payload = base64url.encode(new TextEncoder().encode('{"publish":[""]}'));
	const header = base64url.encode(
		new TextEncoder().encode('{"alg":"HS256","kid":"test-key-1","typ":"JWT","typ":"JWT"}'),
	);
	const input = `${header}.${payload}`;
	const signature = createHmac("sha256", base64url.decode(testKey.k)).update(input).digest();
	const token = `${input}.${base64url.encode(signature)}`;
	await expect((await Jwk.intoVerifying(Jwk.parse(encodeJwk(testKey)))).verify(token)).rejects.toThrow();
});

test("parse - valid JWK", () => {
	const jwk = encodeJwk(testKey);
	const key = Jwk.parse(jwk);

	expect(key.alg).toBe("HS256");
	expect(key.key_ops).toEqual(["sign", "verify"]);
	expect(key.kty).toBe("oct");
	expect((key as { k?: string }).k).toBe(testKey.k);
	expect(key.kid).toBe("test-key-1");
});

test("parse - invalid base64url", () => {
	const invalidJwk = "invalid-base64url!@#$%";

	expect(() => {
		Jwk.parse(invalidJwk);
	}).toThrow();
});

test("parse - invalid JSON after base64url decode", () => {
	// Base64url encode invalid JSON
	const data = new TextEncoder().encode("invalid json");
	const invalidJwk = base64url.encode(data);

	expect(() => {
		Jwk.parse(invalidJwk);
	}).toThrow();
});

test("parse - invalid secret format", () => {
	const invalidKey = {
		...testKey,
		k: "invalid-base64url-chars!@#$%",
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - secret too short", () => {
	const invalidKey = {
		...testKey,
		k: "c2hvcnQ", // "short" in base64url (only 5 bytes)
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - a field with non-base64 characters is refused, whatever its length", () => {
	// Long enough to pass the 32-byte check if the bad characters were silently zeroed.
	const invalidKey = { ...testKey, k: `${testKey.k.slice(0, -2)}!!` };

	expect(() => Jwk.parse(encodeJwk(invalidKey))).toThrow();
});

test("parse - refuses a JWK in standard padded base64, as moq-auth does", () => {
	// The note survives as "+" and "/" in standard base64, and the kid length forces padding.
	const json = JSON.stringify({ ...testKey, kid: "key-1", note: "~~~???" });
	const encoded = Buffer.from(json).toString("base64");
	expect(encoded).toMatch(/\+/);
	expect(encoded).toMatch(/\//);
	expect(encoded).toMatch(/=$/);

	expect(() => Jwk.parse(encoded)).toThrow(/invalid base64url/);
	expect(() => Jwk.parse(encoded.replace(/=+$/, ""))).toThrow(/invalid base64url/);
	expect(Jwk.parse(Buffer.from(json).toString("base64url")).kid).toBe("key-1");
});

test("generate - an HMAC secret is unpadded base64url that round-trips", async () => {
	for (const [alg, bytes] of [
		["HS256", 32],
		["HS384", 48],
		["HS512", 64],
	] as const) {
		const key = (await SigningKey.generate(alg, "generated")).toJwk();
		const k = (key as { k: string }).k;
		expect(k).toMatch(/^[A-Za-z0-9_-]+$/);
		expect(base64url.decode(k).byteLength).toBe(bytes);

		const parsed = Jwk.parse(encodeJwk(key));
		expect(parsed).toEqual(key);
		const claims = await (await Jwk.intoVerifying(parsed)).verify(
			await (await Jwk.intoSigning(key)).sign(testClaims),
		);
		expect(claims.root).toBe(testClaims.root);
	}
});

test("parse - missing required fields", () => {
	const invalidKey = {
		alg: "HS256",
		kty: "oct",
		// missing k
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - missing key_ops defaults to sign and verify", async () => {
	const { key_ops: _ignored, ...keyWithoutOps } = testKey;
	const key = Jwk.parse(encodeJwk(keyWithoutOps));

	expect(key.key_ops).toEqual(["sign", "verify"]);

	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const claims = await (await Jwk.intoVerifying(key)).verify(token);
	expect(claims.root).toBe(testClaims.root);
});

test("public - defaulted key_ops yields exactly verify", async () => {
	const { privateKey } = await generateKeyPair("EdDSA", { extractable: true });
	const jwk = await exportJWK(privateKey);
	const key = Jwk.parse(encodeJwk({ ...jwk, alg: "EdDSA", kid: "defaulted" }));
	expect(key.key_ops).toEqual(["sign", "verify"]);

	const publicKey = Jwk.public(key);
	expect(publicKey.key_ops).toEqual(["verify"]);
});

test("parse - oct key without kty is refused", () => {
	const { kty: _ignored, ...legacyKey } = testKey;
	const jwk = encodeJwk(legacyKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow(/Failed to validate JWK/);
});

test("sign - successful signing", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);

	expect(typeof token === "string").toBeTruthy();
	expect(token.length > 0).toBeTruthy();
	expect(token.split(".").length === 3).toBeTruthy(); // JWT format: header.payload.signature
});

test("sign - key doesn't support signing", async () => {
	const verifyOnlyKey = {
		...testKey,
		key_ops: ["verify"],
	};
	const key = Jwk.parse(encodeJwk(verifyOnlyKey));

	await expect(
		(async () => {
			await (await Jwk.intoSigning(key)).sign(testClaims);
		})(),
	).rejects.toThrow();
});

test("verify - successful verification", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const claims = await (await Jwk.intoVerifying(key)).verify(token);

	expect(claims.root).toBe(testClaims.root);
	expect(claims.publish).toEqual(testClaims.publish);
	expect(claims.subscribe).toEqual(testClaims.subscribe);
});

test("verify - key doesn't support verification", async () => {
	const signOnlyKey = {
		...testKey,
		key_ops: ["sign"],
	};
	const key = Jwk.parse(encodeJwk(signOnlyKey));

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify("some.jwt.token");
		})(),
	).rejects.toThrow();
});

test("verify - invalid token format", async () => {
	const key = Jwk.parse(encodeJwk(testKey));

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify("invalid-token");
		})(),
	).rejects.toThrow();
});

test("verify - expired token", async () => {
	const expiredClaims = {
		...testClaims,
		expires: Math.floor(wall().asUnixMillis() / 1000 - 60), // 1 minute ago in seconds
	};

	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(expiredClaims);

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify(token);
		})(),
	).rejects.toThrow();
});

test("verify - token without exp field", async () => {
	const claimsWithoutExp = {
		root: "test-path",
		publish: ["test-pub"],
	};

	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(claimsWithoutExp);
	const claims = await (await Jwk.intoVerifying(key)).verify(token);

	expect(claims.root).toBe("test-path");
	expect(claims.publish).toEqual(["test-pub"]);
	expect(claims.expires).toBe(undefined);
});

test("claims validation - must have pub or sub", async () => {
	const invalidClaims = {
		root: "test-path",
		// missing both pub and sub
	};

	const key = Jwk.parse(encodeJwk(testKey));

	await expect(
		(async () => {
			await (await Jwk.intoSigning(key)).sign(invalidClaims as Claims);
		})(),
	).rejects.toThrow();
});

test("round-trip - sign and verify", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const originalClaims = {
		root: "test-path",
		publish: ["test-pub"],
		subscribe: ["test-sub"],
		expires: Math.floor(wall().asUnixMillis() / 1000 + 60),
		issued: Math.floor(wall().asUnixMillis() / 1000),
		id: "round-trip",
	};

	const token = await (await Jwk.intoSigning(key)).sign(originalClaims);
	const verifiedClaims = await (await Jwk.intoVerifying(key)).verify(token);

	expect(verifiedClaims.root).toBe(originalClaims.root);
	expect(verifiedClaims.publish).toEqual(originalClaims.publish);
	expect(verifiedClaims.subscribe).toEqual(originalClaims.subscribe);
	expect(verifiedClaims.expires).toBe(originalClaims.expires);
	expect(verifiedClaims.issued).toBe(originalClaims.issued);
	expect(verifiedClaims.id).toBe(originalClaims.id);
});

test("verify - ignores the path, which authorize() checks instead", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);

	// Verification is signature-only, so a token for an unrelated path still decodes...
	const claims = await (await Jwk.intoVerifying(key)).verify(token);
	expect(claims.root).toBe(testClaims.root);

	// ...and is rejected only once authorized against that path.
	expect(() => Claims.authorize(claims, "different-path")).toThrow();
});

test("sign - invalid claims without pub or sub", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const invalidClaims = {
		root: "test-path",
	};

	await expect(
		(async () => {
			await (await Jwk.intoSigning(key)).sign(invalidClaims as Claims);
		})(),
	).rejects.toThrow();
});

test("sign - claims validation path not prefix absolute sub", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const validClaims = {
		root: "test-path",
		subscribe: ["absolute-sub"],
	};

	const token = await (await Jwk.intoSigning(key)).sign(validClaims);
	expect(typeof token === "string").toBeTruthy();
	expect(token.length > 0).toBeTruthy();
});

test("sign - claims validation path is prefix with relative paths", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const validClaims = {
		root: "test-path",
		publish: ["relative-pub"],
		subscribe: ["relative-sub"],
	};

	const token = await (await Jwk.intoSigning(key)).sign(validClaims);
	expect(typeof token === "string").toBeTruthy();
	expect(token.length > 0).toBeTruthy();
});

test("sign - claims validation empty root", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const validClaims = {
		root: "",
		publish: ["test-pub"],
	};

	const token = await (await Jwk.intoSigning(key)).sign(validClaims);
	expect(typeof token === "string").toBeTruthy();
	expect(token.length > 0).toBeTruthy();
});

test("different algorithms - HS384", async () => {
	const hs384Key = {
		alg: "HS384",
		key_ops: ["sign", "verify"],
		kty: "oct",
		k: "dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEzODQtYWxnb3JpdGhtLXRlc3RpbmctcHVycG9zZXM", // longer secret for HS384
		kid: "test-key-hs384",
	} as const;

	const key = Jwk.parse(encodeJwk(hs384Key));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const verifiedClaims = await (await Jwk.intoVerifying(key)).verify(token);

	expect(verifiedClaims.root).toBe(testClaims.root);
	expect(verifiedClaims.publish).toEqual(testClaims.publish);
});

test("different algorithms - HS512", async () => {
	const hs512Key = {
		alg: "HS512",
		key_ops: ["sign", "verify"],
		kty: "oct",
		k: "dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGE1MTItYWxnb3JpdGhtLXRlc3RpbmctcHVycG9zZXMtYW5kLW1vcmUtZGF0YQ", // longer secret for HS512
		kid: "test-key-hs512",
	} as const;

	const key = Jwk.parse(encodeJwk(hs512Key));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const verifiedClaims = await (await Jwk.intoVerifying(key)).verify(token);

	expect(verifiedClaims.root).toBe(testClaims.root);
	expect(verifiedClaims.publish).toEqual(testClaims.publish);
});

test("verify - private to public key", async () => {
	const key = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private);
	const publicKey = Jwk.public(key);

	expect(publicKey.alg).toBe(key.alg);

	expect(key.key_ops.indexOf("sign") >= 0).toBeTruthy();
	expect(key.key_ops.indexOf("verify") >= 0).toBeTruthy();
	expect(publicKey.key_ops.indexOf("sign") === -1).toBeTruthy();
	expect(publicKey.key_ops.indexOf("verify") >= 0).toBeTruthy();
});

test("RSA imports refuse partial private parameters and other primes", () => {
	const original = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private);
	if (original.kty !== "RSA") throw new Error("expected RSA fixture");
	for (const field of ["d", "p", "q", "dp", "dq", "qi"] as const) {
		const partial = { ...original };
		delete partial[field];
		expect(() => Jwk.parse(encodeJwk(partial))).toThrow();
	}
	for (const oth of [[], [{ r: "AQ", d: "AQ", t: "AQ" }], null]) {
		expect(() => Jwk.parse(encodeJwk({ ...original, oth }))).toThrow();
	}
});

test("RSA algorithms - sign and verify", async () => {
	for (const alg of ["RS256", "RS384", "RS512"] as const) {
		const key = Jwk.parse(INSECURE_TEST_RSA_KEYS[alg].private);
		expect(key.alg).toBe(alg);

		const token = await (await Jwk.intoSigning(key)).sign(testClaims);
		const verifiedClaims = await (await Jwk.intoVerifying(Jwk.public(key))).verify(token);
		expect(verifiedClaims.root).toBe(testClaims.root);
	}
});

test("RSA public keys verify but cannot sign", async () => {
	const privateKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private);
	const publicKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.public);

	const token = await (await Jwk.intoSigning(privateKey)).sign(testClaims);
	const claims = await (await Jwk.intoVerifying(publicKey)).verify(token);
	expect(claims.root).toBe(testClaims.root);

	await expect(
		(async () => {
			await (await Jwk.intoSigning(publicKey)).sign(testClaims);
		})(),
	).rejects.toThrow();
});

test("RSA-PSS algorithms - sign and verify", async () => {
	for (const alg of ["PS256", "PS384", "PS512"] as const) {
		const key = Jwk.parse(INSECURE_TEST_RSA_KEYS[alg].private);
		expect(key.alg).toBe(alg);

		const token = await (await Jwk.intoSigning(key)).sign(testClaims);
		const verifiedClaims = await (await Jwk.intoVerifying(Jwk.public(key))).verify(token);
		expect(verifiedClaims.root).toBe(testClaims.root);
	}
});

test("RSA verification rejects foreign keys and mangled tokens", async () => {
	const key = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private);
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);

	// A different RS256 key is the same algorithm and the same shape, so only the
	// signature check can reject it.
	const foreign = Jwk.parse(INSECURE_TEST_RS256_OTHER.public);
	await expect((await Jwk.intoVerifying(foreign)).verify(token)).rejects.toThrow();

	const publicKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.public);
	const [header, payload, signature] = token.split(".");

	// Truncated, over-segmented, and empty tokens are all malformed.
	await expect((await Jwk.intoVerifying(publicKey)).verify(`${header}.${payload}`)).rejects.toThrow();
	await expect((await Jwk.intoVerifying(publicKey)).verify(`${token}.${signature}`)).rejects.toThrow();
	await expect((await Jwk.intoVerifying(publicKey)).verify("")).rejects.toThrow();

	// So is a well-formed token whose signature no longer covers the payload.
	const tamperedPayload = encodeJwk({ ...testClaims, root: "somewhere-else" });
	await expect(
		(await Jwk.intoVerifying(publicKey)).verify(`${header}.${tamperedPayload}.${signature}`),
	).rejects.toThrow();
	await expect(
		(await Jwk.intoVerifying(publicKey)).verify(`${header}.${payload}.${signature.slice(0, -4)}AAAA`),
	).rejects.toThrow();
});

// RSA key generation searches for random primes, so its cost has a long tail:
// unlike signing, it has no bound. Generating a pair per algorithm inline is
// what pushed the sign/verify tests above past Bun's 5s per-test deadline under
// concurrent suite load, so those use committed fixtures and generation is
// covered exactly once, here, where it is the behavior under test. The deadline
// below is local to this test rather than a suite-wide bump, and is roughly ten
// times the slowest single generation measured under load.
test("RSA key generation - a generated key signs and verifies", async () => {
	const key = (await SigningKey.generate("RS256", "generated")).toJwk();
	expect(key.alg).toBe("RS256");
	expect(key.kty).toBe("RSA");

	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const claims = await (await Jwk.intoVerifying(Jwk.public(key))).verify(token);
	expect(claims.root).toBe(testClaims.root);

	// A fresh key is genuinely fresh: it cannot verify a fixture's signature.
	const fixtureToken = await (await Jwk.intoSigning(Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private))).sign(
		testClaims,
	);
	await expect((await Jwk.intoVerifying(Jwk.public(key))).verify(fixtureToken)).rejects.toThrow();
}, 30_000);

test("EC algorithms - sign and verify", async () => {
	for (const alg of ["ES256", "ES384"] as const) {
		const { privateEncoded } = await generateAsymmetricKeyPair(alg);
		const key = Jwk.parse(privateEncoded);
		const token = await (await Jwk.intoSigning(key)).sign(testClaims);
		const verifiedClaims = await (await Jwk.intoVerifying(Jwk.public(key))).verify(token);
		expect(verifiedClaims.root).toBe(testClaims.root);
	}
});

test("EdDSA algorithm - sign and verify", async () => {
	const { privateEncoded, publicEncoded } = await generateAsymmetricKeyPair("EdDSA");
	const privateKey = Jwk.parse(privateEncoded);
	const publicKey = Jwk.parse(publicEncoded);
	const token = await (await Jwk.intoSigning(privateKey)).sign(testClaims);
	const verifiedClaims = await (await Jwk.intoVerifying(publicKey)).verify(token);
	expect(verifiedClaims.root).toBe(testClaims.root);
});

test("EdDSA algorithm - static sign and verify", async () => {
	// Key generated via `moq auth generate`
	const privateKey =
		"eyJhbGciOiJFZERTQSIsImtleV9vcHMiOlsidmVyaWZ5Iiwic2lnbiJdLCJrdHkiOiJPS1AiLCJjcnYiOiJFZDI1NTE5IiwieCI6Imd4cXVxMDlJUE4xVHl1TG1nTnNqZmo2NWtoa05OWndKVmp1MEEtUmQ0dkEiLCJkIjoiU1NFSHBIeTFUNHJaemhua3dpVVFlUGV1TUh2MWpLUGlxRzRsbFhyQV91cyJ9";
	const key = Jwk.parse(privateKey);
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);
	const verifiedClaims = await (await Jwk.intoVerifying(Jwk.public(key))).verify(token);
	expect(verifiedClaims.root).toBe(testClaims.root);
});

test("a private key verifies as its public half, as moq-auth's does", async () => {
	// EdDSA key generated via `moq auth generate`
	const eddsa =
		"eyJhbGciOiJFZERTQSIsImtleV9vcHMiOlsidmVyaWZ5Iiwic2lnbiJdLCJrdHkiOiJPS1AiLCJjcnYiOiJFZDI1NTE5IiwieCI6Imd4cXVxMDlJUE4xVHl1TG1nTnNqZmo2NWtoa05OWndKVmp1MEEtUmQ0dkEiLCJkIjoiU1NFSHBIeTFUNHJaemhua3dpVVFlUGV1TUh2MWpLUGlxRzRsbFhyQV91cyJ9";
	const keys = [
		Jwk.parse(eddsa),
		Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private),
		Jwk.parse(INSECURE_TEST_RSA_KEYS.PS256.private),
		(await SigningKey.generate("ES256")).toJwk(),
	];
	for (const key of keys) {
		const token = await (await Jwk.intoSigning(key)).sign(testClaims);
		expect((await (await Jwk.intoVerifying(key)).verify(token)).root).toBe(testClaims.root);
	}
});

test("asymmetric cross-algorithm verification fails", async () => {
	const rsKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.private);
	const rsPublicKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.RS256.public);
	const psPublicKey = Jwk.parse(INSECURE_TEST_RSA_KEYS.PS256.public);
	const token = await (await Jwk.intoSigning(rsKey)).sign(testClaims);

	const verifiedClaims = await (await Jwk.intoVerifying(rsPublicKey)).verify(token);
	expect(verifiedClaims.root).toBe(testClaims.root);

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(psPublicKey)).verify(token);
		})(),
	).rejects.toThrow();
});

test("cross-algorithm verification fails", async () => {
	const hs256Key = Jwk.parse(encodeJwk(testKey));
	const hs384Key = Jwk.parse(
		encodeJwk({
			alg: "HS384",
			key_ops: ["sign", "verify"],
			kty: "oct",
			k: "dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEzODQtYWxnb3JpdGhtLXRlc3RpbmctcHVycG9zZXM",
			kid: "test-key-hs384",
		}),
	);

	const token = await (await Jwk.intoSigning(hs256Key)).sign(testClaims);

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(hs384Key)).verify(token);
		})(),
	).rejects.toThrow();
});

test("parse - invalid algorithm", () => {
	const invalidKey = {
		...testKey,
		alg: "ES512", // unsupported algorithm
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - mismatched algorithm", () => {
	const invalidKey = {
		...testKey,
		alg: "RS256", // mismatched algorithm for oct key
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - invalid key_ops", () => {
	const invalidKey = {
		...testKey,
		key_ops: ["invalid-operation"],
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("parse - missing alg field", () => {
	const invalidKey = {
		key_ops: ["sign", "verify"],
		kty: "oct",
		k: testKey.k,
	};
	const jwk = encodeJwk(invalidKey);

	expect(() => {
		Jwk.parse(jwk);
	}).toThrow();
});

test("sign - includes kid in header when present", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);

	// Decode the header to verify kid is present
	const [headerB64] = token.split(".");
	const headerBuffer = base64url.decode(headerB64);
	const header = JSON.parse(new TextDecoder().decode(headerBuffer));

	expect(header.kid).toBe("test-key-1");
	expect(header.alg).toBe("HS256");
	expect(header.typ).toBe("JWT");
});

test("sign - no kid in header when not present", async () => {
	const keyWithoutKid = {
		...testKey,
		kid: undefined,
	};
	delete keyWithoutKid.kid;

	const key = Jwk.parse(encodeJwk(keyWithoutKid));
	const token = await (await Jwk.intoSigning(key)).sign(testClaims);

	// Decode the header to verify kid is not present
	const [headerB64] = token.split(".");
	const headerBuffer = base64url.decode(headerB64);
	const header = JSON.parse(new TextDecoder().decode(headerBuffer));

	expect(header.kid).toBe(undefined);
	expect(header.alg).toBe("HS256");
	expect(header.typ).toBe("JWT");
});

test("sign - writes iat and jti only when the claims carry them", async () => {
	const key = Jwk.parse(encodeJwk(testKey));

	// Unset stays off the wire, matching the Rust crate rather than stamping now().
	const withoutIat = await (await Jwk.intoSigning(key)).sign({ root: "test-path", publish: ["test-pub"] });
	expect(decodeJwt(withoutIat)).toEqual({ root: "test-path", publish: ["test-pub"] });

	// A caller-supplied time and ID are written under their registered names.
	const withIat = await (await Jwk.intoSigning(key)).sign({
		root: "test-path",
		publish: ["test-pub"],
		issued: 1700000000,
		id: "t-1",
	});
	expect(decodeJwt(withIat)).toEqual({
		root: "test-path",
		publish: ["test-pub"],
		iat: 1700000000,
		jti: "t-1",
	});

	// The wire names, and the legacy grants, are not claims to sign.
	for (const field of [{ iat: 1700000000 }, { put: ["test-pub"] }, { jti: "t-1" }]) {
		await expect(
			(await Jwk.intoSigning(key)).sign({ root: "test-path", publish: ["test-pub"], ...field } as Claims),
		).rejects.toThrow();
	}
});

test("verify - malformed token parts", async () => {
	const key = Jwk.parse(encodeJwk(testKey));

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify("invalid");
		})(),
	).rejects.toThrow();

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify("invalid.token");
		})(),
	).rejects.toThrow();

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify("invalid.token.signature.extra");
		})(),
	).rejects.toThrow();
});

test("verify - invalid payload structure", async () => {
	const key = Jwk.parse(encodeJwk(testKey));

	// Create a token with invalid payload structure
	const headerData = new TextEncoder().encode(JSON.stringify({ alg: "HS256", typ: "JWT" }));
	const header = base64url.encode(headerData);

	const payloadData = new TextEncoder().encode(JSON.stringify({ invalid: "payload" }));
	const payload = base64url.encode(payloadData);
	const signature = "invalid";
	const invalidToken = `${header}.${payload}.${signature}`;

	await expect(
		(async () => {
			await (await Jwk.intoVerifying(key)).verify(invalidToken);
		})(),
	).rejects.toThrow();
});

test("verify - claims validation during verification", async () => {
	const key = Jwk.parse(encodeJwk(testKey));

	// We need to create a token with valid claims since Key.sign() would reject invalid ones
	const token = await (await Jwk.intoSigning(key)).sign({ root: "test-path", publish: ["absolute-pub"] });

	// Test that valid tokens pass verification
	const verifiedClaims = await (await Jwk.intoVerifying(key)).verify(token);
	expect(verifiedClaims.root).toBe("test-path");
});

test("verify - a legacy put/get prefix token reads as subtrees", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const secret = await crypto.subtle.importKey(
		"raw",
		Buffer.from(testKey.k, "base64url"),
		{ name: "HMAC", hash: "SHA-256" },
		false,
		["sign"],
	);
	// A well-signed token that speaks prefixes, as @moq/token minted them.
	const legacy = await new SignJWT({ root: "test-path", put: ["alice"], get: [""] })
		.setProtectedHeader({ alg: "HS256", kid: testKey.kid })
		.sign(secret);
	const claims = await (await Jwk.intoVerifying(key)).verify(legacy);
	expect(claims.publish).toEqual(["alice"]);
	expect(claims.subscribe).toEqual([""]);
});

test("sign - grants are written as bare prefixes", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const token = await (await Jwk.intoSigning(key)).sign({ root: "test-path", publish: ["alice"], subscribe: [""] });
	expect(decodeJwt(token)).toEqual({ root: "test-path", publish: ["alice"], subscribe: [""] });
	const claims = await (await Jwk.intoVerifying(key)).verify(token);
	expect([claims.publish, claims.subscribe]).toEqual([["alice"], [""]]);
});

test("a wildcard is refused at signing and at verification", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	await expect((await Jwk.intoSigning(key)).sign({ root: "test-path", publish: ["alice/**"] })).rejects.toThrow(
		/write \\"alice\\" for its subtree/,
	);
	await expect((await Jwk.intoSigning(key)).sign({ root: "test-path", subscribe: ["**"] })).rejects.toThrow(
		/write the empty prefix \\"\\" for everything/,
	);
	await expect(
		(await Jwk.intoSigning(key)).sign({ root: "test-path", publish: { path: ["cam-*.hang"], rate: 8000 } }),
	).rejects.toThrow();

	// A token minted with patterns verifies when each is a subtree, and is refused otherwise,
	// rather than read differently.
	const secret = await crypto.subtle.importKey(
		"raw",
		Buffer.from(testKey.k, "base64url"),
		{ name: "HMAC", hash: "SHA-256" },
		false,
		["sign"],
	);
	const mint = (publish: string[]) =>
		new SignJWT({ root: "test-path", publish }).setProtectedHeader({ alg: "HS256", kid: testKey.kid }).sign(secret);
	expect((await (await Jwk.intoVerifying(key)).verify(await mint(["**", "alice/**"]))).publish).toEqual([
		"",
		"alice",
	]);
	expect((await (await Jwk.intoVerifying(key)).verify(await mint(["alice/**", "bob"]))).publish).toEqual([
		"alice",
		"bob",
	]);
	for (const publish of [["room/*/cam"], ["*/chat"], ["room/*/**"]]) {
		await expect((await Jwk.intoVerifying(key)).verify(await mint(publish))).rejects.toThrow();
	}
});

test("sign - refuses the legacy put/get spelling, even within scope", async () => {
	const scoped: Jwk = {
		...Jwk.parse(encodeJwk(testKey)),
		scope: { root: "demo", publish: ["inside"] },
	};
	const inside = { root: "demo", put: ["inside"] } as unknown as Claims;
	await expect((await Jwk.intoSigning(scoped)).sign(inside)).rejects.toThrow('"put"');
	const outside = { root: "demo", put: ["outside"] } as unknown as Claims;
	await expect((await Jwk.intoSigning(scoped)).sign(outside)).rejects.toThrow('"put"');
});

test("key scope is enforced when signing and verifying", async () => {
	const unrestricted = Jwk.parse(encodeJwk(testKey));
	const scoped: Jwk = {
		...unrestricted,
		scope: { root: "project", publish: ["live"] },
	};
	const allowed = { root: "project", publish: ["live/room"] };
	const denied = { root: "project", publish: ["other"] };

	await expect((await Jwk.intoSigning(scoped)).sign(allowed)).resolves.toBeString();
	await expect((await Jwk.intoSigning(scoped)).sign(denied)).rejects.toThrow("exceed the key scope");

	// A token signed by an unscoped copy of the key must still be rejected on the
	// way in, so a scope can't be stripped by re-signing elsewhere.
	const forged = await (await Jwk.intoSigning(unrestricted)).sign(denied);
	await expect((await Jwk.intoVerifying(scoped)).verify(forged)).rejects.toThrow("exceed the key scope");
});

test("caps survive signing, and a key scope bounds only their paths", async () => {
	const key: Jwk = { ...Jwk.parse(encodeJwk(testKey)), scope: { root: "room", publish: [""], subscribe: [""] } };
	const capped = {
		root: "room",
		publish: { path: ["alice"], rate: 8000 },
		subscribe: { path: ["bob"], rate: 16000 },
	};
	const claims = await (await Jwk.intoVerifying(key)).verify(await (await Jwk.intoSigning(key)).sign(capped));
	expect(claims).toMatchObject(capped);

	// The decoded claims sign again with their caps.
	const resigned = await (await Jwk.intoVerifying(key)).verify(await (await Jwk.intoSigning(key)).sign(claims));
	expect(resigned).toMatchObject(capped);
	await expect(
		(await Jwk.intoSigning(key)).sign({ ...claims, publish: { path: ["alice"], rate: 0 } }),
	).rejects.toThrow(/rate must be a positive integer/);
	// A flat cap beside the role is not a spelling; it is refused, never dropped.
	const flat = { root: "room", publish: ["alice"], publish_rate: 8000 } as unknown as Claims;
	await expect((await Jwk.intoSigning(key)).sign(flat)).rejects.toThrow();
});

test("key scope treats absolute and rooted grants alike", async () => {
	const scoped: Jwk = { ...Jwk.parse(encodeJwk(testKey)), scope: { root: "project", publish: ["live"] } };

	await expect(
		(await Jwk.intoSigning(scoped)).sign({ root: "", publish: ["project/live/room"] }),
	).resolves.toBeString();
	await expect(
		(await Jwk.intoSigning(scoped)).sign({ root: "project/live", publish: ["room"] }),
	).resolves.toBeString();
	// Segment-aware: "live" must not cover "lively".
	await expect((await Jwk.intoSigning(scoped)).sign({ root: "project", publish: ["lively"] })).rejects.toThrow(
		"exceed the key scope",
	);
	// A root above the scope does not widen it.
	await expect((await Jwk.intoSigning(scoped)).sign({ root: "", publish: [""] })).rejects.toThrow(
		"exceed the key scope",
	);
	// Roles are independent: a publish-only scope grants no subscribe.
	await expect((await Jwk.intoSigning(scoped)).sign({ root: "project", subscribe: ["live"] })).rejects.toThrow(
		"exceed the key scope",
	);
});

/** Sign an arbitrary payload with `testKey`, bypassing the claims schema, as another issuer might. */
async function signRaw(payload: Record<string, unknown>): Promise<string> {
	const secret = new TextEncoder().encode("test-secret-that-is-long-enough-for-hmac-sha256");
	return new SignJWT(payload).setProtectedHeader({ alg: "HS256", typ: "JWT", kid: testKey.kid }).sign(secret);
}

// An issuer's bookkeeping is read and dropped; anything else is refused by name, since it
// might narrow the grant, and a misspelled `root` would widen it to everything.
test("verify - only registered claims", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const now = Math.floor(wall().asUnixMillis() / 1000);

	const token = await signRaw({ root: "room", publish: [""], iss: "api", sub: "alice", jti: "1", iat: now });
	const claims = await (await Jwk.intoVerifying(key)).verify(token);
	expect(claims.root).toBe("room");
	expect(claims.id).toBe("1");
	expect(claims).not.toHaveProperty("iss");

	for (const [claim, payload] of [
		["rooot", { rooot: "room/123", publish: [""] }],
		["user_id", { root: "room", publish: [""], user_id: 7 }],
		["cluster", { root: "room", put: [""], cluster: true }],
		["aud", { root: "room", publish: [""], aud: "relay" }],
	] as const) {
		await expect((await Jwk.intoVerifying(key)).verify(await signRaw(payload))).rejects.toThrow(claim);
	}
});

test("verify - enforces not before", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	const now = Math.floor(wall().asUnixMillis() / 1000);
	expect(
		(await (await Jwk.intoVerifying(key)).verify(await signRaw({ publish: [""], nbf: now - 60 }))).notBefore,
	).toBe(now - 60);
	await expect(
		(await Jwk.intoVerifying(key)).verify(await signRaw({ publish: [""], nbf: now + 3600 })),
	).rejects.toThrow();
});

test("key IDs share Rust's grammar and 128-character limit", async () => {
	for (const kid of ["a", "A0_-", "a".repeat(128)]) {
		expect(KeyIdSchema.parse(kid)).toBe(kid);
		expect(Jwk.parse(JSON.stringify({ ...testKey, kid })).kid).toBe(kid);
	}
	for (const kid of ["", "bad.key", "é", "a".repeat(129)]) {
		expect(KeyIdSchema.safeParse(kid).success).toBe(false);
		expect(() => Jwk.parse(JSON.stringify({ ...testKey, kid }))).toThrow();
	}
	await expect(SigningKey.generate("HS256", "a".repeat(129))).rejects.toThrow();
});

test("sign refuses a root no path can spell", async () => {
	const key = Jwk.parse(encodeJwk(testKey));
	for (const root of ["/room", "room/", "a//b", "a\\b", "a\\", "a".repeat(4097), "a\uD800"]) {
		await expect((await Jwk.intoSigning(key)).sign({ root, publish: [""] })).rejects.toThrow("invalid root");
	}
	for (const root of ["", "room", "a\\\\b", "a\\/b"]) {
		await expect((await Jwk.intoSigning(key)).sign({ root, publish: [""] })).resolves.toBeString();
	}
});

test("public - refuses a key that cannot verify", async () => {
	const key = (await SigningKey.generate("ES256")).toJwk();
	key.key_ops = ["sign"];
	expect(() => Jwk.public(key)).toThrow(/verify/);
});

test("public - shares no scope with the signer, and parses back", async () => {
	const key = (await SigningKey.generate("EdDSA")).toJwk();
	key.scope = { root: "", publish: ["a"], push: ["inbox"], listen: [] };
	const publicKey = Jwk.public(key);
	expect(publicKey.scope).toEqual({ root: "", publish: ["a"], push: ["inbox"] });
	expect(key.scope).toEqual({ root: "", publish: ["a"], push: ["inbox"], listen: [] });
	expect(publicKey.scope).not.toBe(key.scope);
	expect(publicKey.scope?.push).not.toBe(key.scope.push);
	const parsed = Jwk.parse(JSON.stringify(publicKey));
	expect([parsed.key_ops, parsed.scope]).toEqual([["verify"], publicKey.scope]);
});

test("public - typed and 0.22 keys publish bare prefixes and sign the same subtrees", async () => {
	const generated = (await SigningKey.generate("ES256")).toJwk();
	const scope = { root: "demo", publish: ["video"], subscribe: [""] };
	const typed = { ...generated, scope };
	const released = { ...generated, scope: { root: "demo", publish: ["video/**"], subscribe: ["**"] } };
	const parsed = Jwk.parse(JSON.stringify(released));
	expect(parsed.scope).toEqual(scope);
	for (const key of [typed, released, parsed]) {
		const published = Jwk.public(key);
		expect(published.scope).toEqual(scope);
		expect(Jwk.public(key).scope).toEqual(scope);

		const token = await (await Jwk.intoSigning(key)).sign({
			root: "demo",
			publish: ["video/cam"],
			subscribe: [""],
		});
		expect(decodeJwt(token)).toEqual({ root: "demo", publish: ["video/cam"], subscribe: [""] });
		const claims = await (await Jwk.intoVerifying(Jwk.parse(JSON.stringify(published)))).verify(token);
		expect([claims.publish, claims.subscribe]).toEqual([["video/cam"], [""]]);
		await expect((await Jwk.intoSigning(key)).sign({ root: "demo", publish: ["audio"] })).rejects.toThrow(
			/exceed the key scope/,
		);
	}
});

test("parse - refuses an algorithm another key type owns", async () => {
	const key = (await SigningKey.generate("HS256")).toJwk();
	expect(() => Jwk.parse(JSON.stringify({ ...key, alg: "ES256" }))).toThrow(/incompatible with oct/);
	const ec = (await SigningKey.generate("ES256")).toJwk();
	expect(() => Jwk.parse(JSON.stringify({ ...ec, alg: "ES384" }))).toThrow(/requires curve/);
});

test("derived signers cannot widen scope", async () => {
	const signer = await SigningKey.generate("ES256");
	const parent = signer.withScope({ root: "room", publish: ["live"] });
	const child = parent.withScope({ root: "room/live", publish: ["cam"] });
	expect(child.withScope(child.scope).scope).toEqual(child.scope);
	for (const wider of [
		parent.scope,
		{ root: "room", publish: ["lively"] },
		{ root: "room/live/cam", subscribe: [""] },
		{ ...child.scope, root: "room/live", push: [""] },
		{ ...child.scope, root: "room/live", listen: [""] },
	]) {
		expect(() => child.withScope(wider)).toThrow(/scope/);
	}
});

test("withScope refuses removing a scope and validates signable roots", async () => {
	const signer = await Jwk.intoSigning({ ...Jwk.parse(encodeJwk(testKey)), scope: { root: "room", publish: [""] } });
	expect(() => signer.withScope(undefined)).toThrow(/remove an existing key scope/);
	expect(() => signer.withScope({ root: "room/", publish: [""] })).toThrow();
});
