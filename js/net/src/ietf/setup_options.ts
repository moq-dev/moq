import { ProtocolViolation } from "../error.ts";
import type { Reader, Writer } from "../stream.ts";
import { decodeUtf8 } from "../util/utf8.ts";
import { AUTHORIZATION_TOKEN } from "./token.ts";
import { Version } from "./version.ts";

const MAX_SETUP_OPTIONS = 64;
const MAX_KVP_VALUE_LEN = 0xffff;

/// Setup Option key constants (separate namespace from Message Parameters).
export const SetupOption = {
	Path: 1n,
	AuthorizationToken: AUTHORIZATION_TOKEN,
	MaxAuthTokenCacheSize: 4n,
	Authority: 5n,
	Implementation: 7n,
	MaxRequestUpdates: 8n,
	Flate: 0x40b6an,
	/** HOP_ID, from the MoQ Cluster extension. See `cluster.ts`. */
	HopId: 0x40b54n,
	/** RELAY_COST, from the MoQ Cluster extension. See `cluster.ts`. */
	RelayCost: 0x40b56n,
	/** SOLICIT, from the MoQ Solicit extension. See `solicit.ts`. */
	Solicit: 0x40b5an,
	/** HIDDEN, from the MoQ Hidden extension. See `hidden.ts`. */
	Hidden: 0x40b5cn,
	/** ACTIVE_COUNT, from the MoQ Active Count extension. See `active_count.ts`. */
	ActiveCount: 0x40b64n,
} as const;

// Unknown SETUP options may repeat, including GREASE (draft-22 section 9.1).
const KNOWN_SETUP_OPTIONS: readonly bigint[] = Object.values(SetupOption);

/// Setup Options, used in SETUP messages: delta-coded, with no count prefix, to the end of the message.
export class SetupOptions {
	vars: Map<bigint, bigint>;
	bytes: Map<bigint, Uint8Array>;

	constructor() {
		this.vars = new Map();
		this.bytes = new Map();
	}

	get size() {
		return this.vars.size + this.bytes.size;
	}

	setBytes(id: bigint, value: Uint8Array) {
		if (id % 2n !== 1n) {
			throw new Error(`invalid parameter id: ${id.toString()}, must be odd`);
		}
		this.bytes.set(id, value);
	}

	setVarint(id: bigint, value: bigint) {
		if (id % 2n !== 0n) {
			throw new Error(`invalid parameter id: ${id.toString()}, must be even`);
		}
		this.vars.set(id, value);
	}

	getBytes(id: bigint): Uint8Array | undefined {
		if (id % 2n !== 1n) {
			throw new Error(`invalid parameter id: ${id.toString()}, must be odd`);
		}
		return this.bytes.get(id);
	}

	getVarint(id: bigint): bigint | undefined {
		if (id % 2n !== 0n) {
			throw new Error(`invalid parameter id: ${id.toString()}, must be even`);
		}
		return this.vars.get(id);
	}

	async encode(w: Writer) {
		const all = [...this.vars, ...this.bytes];
		all.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));

		let prevId = 0n;
		for (const [key, value] of all) {
			await w.u62(key - prevId);
			prevId = key;
			if (typeof value === "bigint") {
				await w.u62(value);
			} else {
				await w.u53(value.length);
				await w.write(value);
			}
		}
	}

	static async decode(r: Reader): Promise<SetupOptions> {
		const params = new SetupOptions();

		let prevType = 0n;
		let i = 0;
		while (!(await r.done())) {
			if (i >= MAX_SETUP_OPTIONS) throw new ProtocolViolation("too many Setup Options");
			const delta = await r.u62();
			const id = prevType + delta;
			if (id > 0xffff_ffff_ffff_ffffn) throw new ProtocolViolation("Setup Option type exceeds 64 bits");
			prevType = id;
			i++;

			if (id % 2n === 0n) {
				const known =
					id === SetupOption.MaxRequestUpdates
						? r.version !== Version.DRAFT_18
						: KNOWN_SETUP_OPTIONS.includes(id);
				if (known && params.vars.has(id)) {
					throw new Error(`duplicate parameter id: ${id.toString()}`);
				}
				const varint = await r.u62();
				params.setVarint(id, varint);
			} else {
				if (KNOWN_SETUP_OPTIONS.includes(id) && params.bytes.has(id)) {
					throw new Error(`duplicate parameter id: ${id.toString()}`);
				}
				const size = await r.u53();
				if (size > MAX_KVP_VALUE_LEN) throw new ProtocolViolation("Setup Option exceeds 65535 bytes");
				const bytes = await r.read(size);
				params.setBytes(id, bytes);
			}
		}

		return params;
	}
}

/**
 * Advertise our implementation in the IMPLEMENTATION option, or nothing when `value` is empty.
 *
 * @internal
 */
export function implementationIntoSetup(params: SetupOptions, value: string) {
	if (value) params.setBytes(SetupOption.Implementation, new TextEncoder().encode(value));
}

/**
 * The implementation the peer advertised, if any. Malformed UTF-8 is a protocol violation.
 *
 * @internal
 */
export function implementationFromSetup(params: SetupOptions): string | undefined {
	const bytes = params.getBytes(SetupOption.Implementation);
	if (bytes === undefined) return undefined;
	try {
		return decodeUtf8(bytes);
	} catch (cause) {
		throw new ProtocolViolation("malformed IMPLEMENTATION", { cause });
	}
}

/** @internal Wire values checked against the protocol registry. */
export { MAX_KVP_VALUE_LEN, MAX_SETUP_OPTIONS };
