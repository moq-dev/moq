import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { decodeProtectedHeader } from "jose";
import { Jwk, SigningKey } from "./key.ts";
import { VerifyingSet } from "./set.ts";

const CLAIMS = { root: "demo", publish: ["alice"], subscribe: [""] };

async function signers(...kids: (string | undefined)[]): Promise<SigningKey[]> {
	return await Promise.all(kids.map((kid) => SigningKey.generate("HS256", kid)));
}

async function verifiers(...kids: (string | undefined)[]): Promise<VerifyingSet> {
	return VerifyingSet.new(await Promise.all((await signers(...kids)).map((key) => key.verifying())));
}

test("parse - parses a JWKS into directional verifiers", async () => {
	const keys = await signers("key-1", "key-2");
	const set = await VerifyingSet.parse(JSON.stringify({ keys: keys.map((key) => key.toJwk()) }));

	expect(set.keys.length).toBe(2);
	expect(set.find("key-1")?.kid).toBe("key-1");
	expect(set.find("nope")).toBeUndefined();
});

test("parse - rejects invalid JSON and invalid keys", async () => {
	await expect(VerifyingSet.parse("not json")).rejects.toThrow(/invalid JSON/);
	await expect(VerifyingSet.parse(`{"keys":[{"kty":"oct","alg":"HS256"}]}`)).rejects.toThrow(
		/Failed to validate JWKS/,
	);
});

test("parse - rejects sign-only entries", async () => {
	const key = await SigningKey.generate("HS256", "sign-only");
	const jwk = key.toJwk();
	jwk.key_ops = ["sign"];
	await expect(VerifyingSet.parse(JSON.stringify({ keys: [jwk] }))).rejects.toThrow(/does not support verify/);
});

test("verify - a set selects the key by kid", async () => {
	onTestFinished(new Manual().install().close);
	const [first, second] = await signers("key-1", "key-2");
	const set = VerifyingSet.new(await Promise.all([first.verifying(), second.verifying()]));

	const token = await first.sign(CLAIMS);
	const claims = await set.verify(token);
	expect(claims.root).toBe("demo");
});

test("verify - a token signed outside the set is rejected", async () => {
	const [known, stranger] = await signers("key-1", "key-2");
	const set = VerifyingSet.new([await known.verifying()]);
	await expect(set.verify(await stranger.sign(CLAIMS))).rejects.toThrow(/Cannot find key with kid key-2/);
});

test("verify - a kid-less token is accepted only by a singleton set", async () => {
	onTestFinished(new Manual().install().close);
	const [key, other] = await signers(undefined, undefined);
	const singleton = VerifyingSet.new([await key.verifying()]);
	const token = await key.sign(CLAIMS);
	expect((await singleton.verify(token)).root).toBe("demo");
	await expect(VerifyingSet.new([await key.verifying(), await other.verifying()]).verify(token)).rejects.toThrow(
		/Missing kid/,
	);
});

test("new - refuses duplicate kids", async () => {
	const [a, b] = await signers("same", "same");
	const keys = await Promise.all([a.verifying(), b.verifying()]);
	expect(() => VerifyingSet.new(keys)).toThrow(/duplicate kid/);
});

test("public - strips asymmetric private material and rejects HMAC", async () => {
	const asymmetric = await SigningKey.generate("ES256", "key-1");
	const set = VerifyingSet.new([await asymmetric.verifying()]);
	const publicSet = set.public();
	expect(publicSet.keys[0].key_ops).toEqual(["verify"]);
	expect("d" in publicSet.keys[0]).toBe(false);

	const hmac = await verifiers("hmac");
	expect(() => hmac.public()).toThrow(/Cannot derive public key/);
});

test("parse - rejects a key whose algorithm does not match its type", async () => {
	const key = (await SigningKey.generate("HS256")).toJwk();
	await expect(VerifyingSet.parse(JSON.stringify({ keys: [{ ...key, alg: "ES256" }] }))).rejects.toThrow(
		/incompatible with oct/,
	);
});

test("Jwk remains the DTO for public set serialization", async () => {
	const key = await SigningKey.generate("ES256", "key-1");
	const set = VerifyingSet.new([await key.verifying()]);
	const parsed = Jwk.parse(JSON.stringify(set.public().keys[0]));
	expect(parsed.key_ops).toEqual(["verify"]);
});

test("token headers select the expected kid", async () => {
	onTestFinished(new Manual().install().close);
	const [first, second] = await signers("one", "two");
	const set = VerifyingSet.new(await Promise.all([first.verifying(), second.verifying()]));
	const token = await second.sign(CLAIMS);
	expect(decodeProtectedHeader(token).kid).toBe("two");
	expect((await set.verify(token)).root).toBe("demo");
});
