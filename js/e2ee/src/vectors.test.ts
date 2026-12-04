// Every vector in drafts/moq-e2ee-01.json, run against the internal primitives.
import { expect, test } from "bun:test";
import { Identity } from "@moq/net";
import { Credential } from "./credential.ts";
import {
	type Domain,
	decode,
	encode,
	keyIndex,
	keyInfo,
	keyPrefix,
	nameKeyInfo,
	nameMacInfo,
	nonce,
	pad,
	pathInfo,
} from "./derive.ts";
import { Failure } from "./failure.ts";
import { keysOf } from "./generation-internal.ts";
import { openNonce, sealNonce } from "./key.ts";
import * as Limits from "./limits.ts";
import { parse as parseProfile } from "./profile.ts";
import { expand } from "./secret.ts";

type Row = Record<string, unknown>;

const vectors = (await Bun.file(new URL("../../../drafts/moq-e2ee-01.json", import.meta.url)).json()) as {
	profile: string;
	constants: Row;
	generation: Row;
	paths: Row[];
	derivation: Row[];
	naming: Row[];
	groups: Row[];
	datagrams: Row[];
	negative: Row[];
};

const encoder = new TextEncoder();

function unhex(value: unknown): Uint8Array<ArrayBuffer> {
	const text = String(value ?? "");
	const out = new Uint8Array(text.length / 2);
	for (let i = 0; i < out.length; i++) out[i] = Number.parseInt(text.slice(i * 2, i * 2 + 2), 16);
	return out;
}

function hex(bytes: Uint8Array): string {
	return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function code(fn: () => unknown): string {
	try {
		fn();
	} catch (err) {
		if (err instanceof Failure) return err.code;
		throw err;
	}
	throw new Error("expected a failure");
}

async function rejection(promise: Promise<unknown>): Promise<string> {
	try {
		await promise;
	} catch (err) {
		if (err instanceof Failure) return err.code;
		throw err;
	}
	throw new Error("expected a failure");
}

function credentialFrom(row: Row): Credential {
	return new Credential({
		profile: "moq-e2ee-01",
		context: unhex(row.context),
		key: { kid: row.kid as number, secret: unhex(row.secret) },
	});
}

// Instance text the net layer refuses is `identity` at the profile boundary.
function instanceFrom(row: Row): Identity.Named {
	try {
		return Identity.parse(String(row.instance));
	} catch {
		throw new Failure("identity");
	}
}

function generationFrom(row: Row) {
	return credentialFrom(row).consume(String(row.broadcast), instanceFrom(row));
}

// Group inputs are decimal strings or numbers; frame inputs are numbers or non-finite names.
function group(value: unknown): bigint {
	return BigInt(value as string | number);
}

function identity(value: unknown): number {
	return typeof value === "string" ? Number(value) : (value as number);
}

test("constants match the vectors", () => {
	const c = vectors.constants;
	const credential = credentialFrom(vectors.generation);
	expect(vectors.profile).toBe(credential.profile);
	expect(c.salt).toBe(hex(encoder.encode(credential.profile)));
	expect(c.path_label).toBe(hex(encoder.encode(Limits.PATH_LABEL)));
	expect(c.name_mac_label).toBe(hex(encoder.encode(Limits.NAME_MAC_LABEL)));
	expect(c.name_key_label).toBe(hex(encoder.encode(Limits.NAME_KEY_LABEL)));
	expect(c.key_label).toBe(hex(encoder.encode(Limits.KEY_LABEL)));
	expect(c.domain_group).toBe(0);
	expect(c.domain_datagram).toBe(1);
	expect(c.datagram_key_shift).toBe(Limits.DATAGRAM_KEY_SHIFT);
	expect(c.tag_len).toBe(Limits.TAG_LEN);
	expect(c.key_len).toBe(Limits.KEY_LEN);
	expect(c.path_len).toBe(Limits.PATH_LEN);
	expect(c.name_mac_len).toBe(Limits.NAME_MAC_LEN);
	expect(c.name_nonce_len).toBe(Limits.NAME_NONCE_LEN);
	expect(c.name_block).toBe(Limits.NAME_BLOCK);
	// moq-net bounds an identity to 256 UTF-8 bytes.
	expect(Identity.parse("a".repeat(c.max_instance as number))).toBeDefined();
	expect(() => Identity.parse("a".repeat((c.max_instance as number) + 1))).toThrow();
	expect(c.max_u53).toBe(Limits.MAX_U53);
	expect(c.max_u32).toBe(Limits.MAX_U32);
	expect(c.max_grouped_payload).toBe(Limits.MAX_GROUPED_PAYLOAD);
	expect(c.max_grouped_plaintext).toBe(Limits.MAX_GROUPED_PLAINTEXT);
	expect(c.max_datagram_body).toBe(Limits.MAX_DATAGRAM_BODY);
	expect(c.max_datagram_header).toBe(Limits.MAX_DATAGRAM_HEADER);
	expect(c.max_datagram_payload).toBe(Limits.MAX_DATAGRAM_PAYLOAD);
	expect(c.max_datagram_plaintext).toBe(Limits.MAX_DATAGRAM_PLAINTEXT);
});

test("path vectors", async () => {
	for (const row of vectors.paths) {
		const credential = credentialFrom(row);
		const broadcast = String(row.broadcast);
		expect(hex(encoder.encode(broadcast))).toBe(String(row.broadcast_bytes));
		expect(hex(pathInfo(credential.context, credential.kid, broadcast))).toBe(String(row.path_info));
		const path = await credential.path(broadcast);
		expect(path).toBe(String(row.opaque) as typeof path);
		expect(encode(unhex(row.path_material))).toBe(String(row.opaque));
	}
});

test("derivation vectors", async () => {
	for (const row of vectors.derivation) {
		const generation = generationFrom(row);
		const { credential } = generation;
		const semantic = String(row.semantic_name);
		expect(hex(encoder.encode(semantic))).toBe(String(row.semantic_name_bytes));
		expect(hex(generation.scope)).toBe(String(row.scope));
		const macInfo = nameMacInfo(generation.scope);
		expect(hex(macInfo)).toBe(String(row.name_mac_info));
		expect(hex(await expand(credential, macInfo, Limits.NAME_MAC_LEN))).toBe(String(row.name_mac));
		const nameInfo = nameKeyInfo(generation.scope);
		expect(hex(nameInfo)).toBe(String(row.name_key_info));
		expect(hex(await expand(credential, nameInfo))).toBe(String(row.name_key));
		expect(hex(pad(semantic))).toBe(String(row.padded));
		const name = await generation.name(semantic);
		expect(name).toBe(String(row.physical_name) as typeof name);
		expect(hex(decode(name).subarray(0, Limits.NAME_NONCE_LEN))).toBe(String(row.name_nonce));
		const domain = row.domain as Domain;
		const index = keyIndex(domain, group(row.group));
		expect(index).toBe(group(row.index));
		expect(hex(keyInfo(keyPrefix(generation.scope, semantic, domain), index))).toBe(String(row.key_info));
		expect(hex(await keysOf(generation, semantic, domain).bytes(index))).toBe(String(row.key));
	}
});

test("naming vectors", async () => {
	const credential = credentialFrom(vectors.generation);
	for (const row of vectors.naming) {
		const semantic = String(row.semantic_name);
		expect(hex(encoder.encode(semantic))).toBe(String(row.semantic_name_bytes));
		expect(hex(pad(semantic))).toBe(String(row.padded));
		const generation = credential.produce(String(row.broadcast), instanceFrom(row));
		const name = await generation.name(semantic);
		expect(name).toBe(String(row.physical_name) as typeof name);
		// The producer recovers the semantic name from the physical one alone.
		expect(await generation.open(String(row.physical_name))).toBe(semantic);
	}
});

async function payloadRow(row: Row) {
	const generation = generationFrom(row);
	const semantic = String(row.semantic_name);
	const name = await generation.name(semantic);
	expect(name).toBe(String(row.physical_name) as typeof name);
	const domain = row.domain as Domain;
	const id = group(row.group);
	const keys = keysOf(generation, semantic, domain);
	expect(keyIndex(domain, id)).toBe(group(row.index));
	expect(hex(await keys.bytes(keyIndex(domain, id)))).toBe(String(row.key));
	const frame = row.frame as number;
	expect(hex(nonce(id, frame))).toBe(String(row.nonce));

	const plaintext = unhex(row.plaintext);
	const limit = row.payload_limit as number;
	const key = keys.key(id);
	const payload = await key.encrypt(sealNonce(id, frame, plaintext.byteLength, limit), plaintext);
	expect(hex(payload)).toBe(String(row.payload));
	const opened = await key.decrypt(openNonce(id, frame, payload.byteLength, limit), payload);
	expect(hex(opened)).toBe(String(row.plaintext));
}

test("group vectors", async () => {
	for (const row of vectors.groups) await payloadRow(row);
});

test("datagram vectors", async () => {
	for (const row of vectors.datagrams) {
		expect(row.payload_limit).toBe(Limits.MAX_DATAGRAM_PAYLOAD);
		await payloadRow(row);
	}
});

test("negative vectors", async () => {
	const generation = vectors.generation;
	const credential = credentialFrom(generation);
	const instance = instanceFrom(generation);
	for (const row of vectors.negative) {
		let got: string;
		switch (row.operation) {
			case "open": {
				const source = generationFrom(row.generation as Row);
				const semantic = String(row.semantic_name);
				const domain = row.domain as Domain;
				const id = group(row.group);
				const keys = keysOf(source, semantic, domain);
				expect(hex(await keys.bytes(keyIndex(domain, id)))).toBe(String(row.key));
				const payload = unhex(row.payload);
				const frame = row.frame as number;
				got = await rejection(
					(async () =>
						keys
							.key(id)
							.decrypt(openNonce(id, frame, payload.byteLength, row.payload_limit as number), payload))(),
				);
				break;
			}
			case "identity":
				got = code(() => nonce(group(row.group), identity(row.frame)));
				break;
			case "generation":
				got = code(() => generationFrom(row.generation as Row));
				break;
			case "profile":
				got = code(() => parseProfile(String(row.profile)));
				break;
			case "name":
				got = await rejection(generationFrom(row.generation as Row).open(String(row.physical_name)));
				break;
			case "bytes": {
				const data = "a".repeat(row.length as number);
				switch (row.field) {
					case "context":
						got = code(
							() =>
								new Credential({
									profile: "moq-e2ee-01",
									context: encoder.encode(data),
									key: { kid: 7, secret: unhex(generation.secret) },
								}),
						);
						break;
					case "broadcast":
						got = code(() => credential.produce(data, instance));
						expect(code(() => credential.consume(data, instance))).toBe(got);
						expect(await rejection(credential.path(data))).toBe(got);
						break;
					case "semantic_name":
						got = await rejection(credential.produce("meeting.hang", instance).name(data));
						break;
					default:
						throw new Error(`unknown bytes field ${row.field}`);
				}
				break;
			}
			case "protect":
				got = code(() =>
					sealNonce(
						group(row.group),
						row.frame as number,
						row.plaintext_len as number,
						row.payload_limit as number,
					),
				);
				break;
			default:
				throw new Error(`unknown operation ${row.operation}`);
		}
		expect(`${row.id}: ${got}`).toBe(`${row.id}: ${row.error}`);
	}
});
