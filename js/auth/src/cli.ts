#!/usr/bin/env node

import {
	closeSync,
	constants,
	fchmodSync,
	fstatSync,
	ftruncateSync,
	lstatSync,
	openSync,
	readFileSync,
	unlinkSync,
	writeFileSync,
} from "node:fs";
import { wall } from "@moq/clock";
import { Command, Option } from "commander";
import { base64url } from "jose";
import type { Algorithm } from "./algorithm.ts";
import { Claims, prefixes, type Scope, ScopeSchema } from "./claims.ts";
import { Key } from "./key.ts";
import * as Path from "./path.ts";
import { VERSION } from "./version.ts";
import { encodeClaims, encodeGrants, UnixSecondsSchema } from "./wire.ts";

const program = new Command();

program.name("moq-auth").description("Generate, sign, and verify tokens for moq-relay").version(VERSION);

program
	.command("generate")
	.description("Generate a new signing key, written as base64url-encoded JSON")
	.option("--out <path>", "Path to save the key. Use - for stdout.", "-")
	.option("--algorithm <algorithm>", "Algorithm to use", "HS256")
	.option("--id <id>", "Key ID (randomly generated if not provided)")
	.option("--public <path>", "Path to save the public key (asymmetric algorithms only). Use - for stdout.")
	.option("--root <root>", "Root path for the optional key scope", "")
	.option("--publish <prefix...>", 'Publish prefixes the key may grant, each with its subtree ("" for everything)')
	.option(
		"--subscribe <prefix...>",
		'Subscribe prefixes the key may grant, each with its subtree ("" for everything)',
	)
	.action(async (options) => {
		try {
			const algorithm = options.algorithm as Algorithm;
			let key = await Key.generate(algorithm, options.id ?? randomKid());
			if (options.publish || options.subscribe) {
				// Parse rather than cast, so a useless scope fails here like it does
				// in the Rust CLI instead of writing an unusable key to disk. Flags take
				// prefixes alone; only a key file reads the subtree patterns releases wrote.
				Path.signable(options.root);
				prefixes(options.publish);
				prefixes(options.subscribe);
				const scope: Scope = ScopeSchema.parse({
					root: options.root,
					...(options.publish && { publish: options.publish }),
					...(options.subscribe && { subscribe: options.subscribe }),
				});
				key = { ...key, scope };
			}

			const encodeKey = (k: { scope?: Scope }): string =>
				base64url.encode(JSON.stringify(k.scope ? { ...k, scope: encodeGrants(k.scope) } : k));

			// Derived before anything is created, so a symmetric key fails without leaving a file.
			const publicKey = options.public !== undefined ? encodeKey(Key.public(key)) : undefined;

			// Both halves in one place would leave the signing key where the public one is
			// published. Each file is created, then the two are compared by identity, which
			// catches every alias of one file (a symlink, a hard link, a case-folded name, or
			// stdout redirected into the other file).
			const outputs: Output[] = [];
			try {
				const pub = options.public !== undefined ? create(options.public, false) : undefined;
				if (pub) outputs.push(pub);
				const out = create(options.out, true);
				outputs.push(out);
				if (pub && same(pub, out)) {
					if (pub.created) unlinkSync(options.public);
					throw new Error("--out and --public name the same destination; give each key its own file");
				}

				// The public key goes first, so a failed write never replaces the signing key.
				if (pub && publicKey !== undefined) write(pub, publicKey);
				write(out, encodeKey(key));
			} finally {
				for (const output of outputs) if (output.fd !== undefined) closeSync(output.fd);
			}
		} catch (error) {
			console.error("Error generating key:", error instanceof Error ? error.message : error);
			process.exit(1);
		}
	});

program
	.command("sign")
	.description("Sign a token to stdout")
	.requiredOption("--key <path>", "Path to the key file")
	.option("--root <root>", "Root path for the token", "")
	.option("--publish <prefix...>", 'Prefixes the holder may publish, each with its subtree ("" for everything)')
	.option(
		"--subscribe <prefix...>",
		'Prefixes the holder may subscribe to, each with its subtree ("" for everything)',
	)
	.addOption(
		new Option("--expires <timestamp>", "Expiration time as unix timestamp, instead of --ttl from now")
			.argParser(parseUnixTimestamp)
			.conflicts(["ttl", "unbounded"]),
	)
	.addOption(
		new Option("--ttl <duration>", "How long the token lasts from now, such as 30m or 1d")
			.argParser(parseDuration)
			.conflicts("unbounded"),
	)
	.addOption(new Option("--unbounded", "Write no exp, so the token never expires"))
	.option("--issued <timestamp>", "Issued time as unix timestamp", parseUnixTimestamp)
	.option("--id <id>", "Token ID, written as its jti, such as one you record to revoke it")
	.action(async (options) => {
		try {
			const keyEncoded = readFileSync(options.key, "utf-8");
			const key = Key.parse(keyEncoded);

			const expires = options.unbounded
				? undefined
				: (options.expires ?? Math.floor(wall().asUnixMillis() / 1000) + (options.ttl ?? 3600));
			const token = await Key.sign(key, {
				root: options.root,
				...(options.publish && { publish: options.publish }),
				...(options.subscribe && { subscribe: options.subscribe }),
				...(expires !== undefined && { expires }),
				...(options.issued !== undefined && { issued: options.issued }),
				...(options.id !== undefined && { id: options.id }),
			});
			console.log(token);
		} catch (error) {
			console.error("Error signing token:", error instanceof Error ? error.message : error);
			process.exit(1);
		}
	});

program
	.command("verify")
	.description("Verify a token, writing its verified claims to stdout as normalized JSON")
	.requiredOption("--key <path>", "Path to the key file")
	.option("--in <path>", "Path to read the token from. Use - for stdin.", "-")
	.addOption(new Option("--root <root>", "Path to authorize the token against").hideHelp())
	.action(async (options) => {
		try {
			const parsed = Key.parse(readFileSync(options.key, "utf-8"));
			// EdDSA (and WebCrypto) cannot verify with a JWK that still carries `d`.
			const key = parsed.kty === "oct" ? parsed : Key.public(parsed);

			const token = readFileSync(options.in === "-" ? 0 : options.in, "utf-8").trim();

			const claims = await Key.verify(key, token);
			if (options.root !== undefined) {
				Claims.authorize(claims, options.root);
			}
			// The verified claims, normalized, as `moq auth verify` prints it.
			console.log(JSON.stringify(encodeClaims(claims), null, 2));
		} catch (error) {
			console.error("Error verifying token:", error instanceof Error ? error.message : error);
			process.exit(1);
		}
	});

/** A random key ID: 16 hex characters, as `moq auth generate` assigns. */
function randomKid(): string {
	const bytes = new Uint8Array(8);
	crypto.getRandomValues(bytes);
	return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** A destination for a key: stdout, or a file opened without truncating it so it can be compared first. */
interface Output {
	fd?: number;
	/** Whether this run created the file, so a refusal can remove it again. */
	created: boolean;
	/** It will hold a private key, so it's restricted to the owner on Unix. */
	secret: boolean;
}

/** Open `path` for a key, or stdout for `-`, without writing anything yet. */
function create(path: string, secret: boolean): Output {
	if (path === "-") return { created: false, secret };
	// Without following a symlink, so a refusal never removes one the operator made.
	const created = lstatSync(path, { throwIfNoEntry: false }) === undefined;
	const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT, secret ? 0o600 : 0o666);
	return { fd, created, secret };
}

/** Whether both are stdout, or both are one file however it was named, stdout included. */
function same(a: Output, b: Output): boolean {
	if (a.fd === undefined && b.fd === undefined) return true;
	// Bigints, since a Windows file index can exceed a double's precision. Descriptor 1 is
	// stdout, borrowed rather than opened, so nothing closes it.
	const [x, y] = [fstatSync(a.fd ?? 1, { bigint: true }), fstatSync(b.fd ?? 1, { bigint: true })];
	return x.dev === y.dev && x.ino === y.ino;
}

/**
 * Replace an output's contents with `contents`, owner-only when it holds a private key.
 *
 * The `mode` on open(2) only applies when the file is created, and is masked by the umask either
 * way. Chmod the handle before writing so overwriting an existing world-readable key tightens it
 * and the secret never sits in a readable file.
 */
function write(output: Output, contents: string) {
	if (output.fd === undefined) {
		console.log(contents);
		return;
	}
	// A pipe or FIFO (`--public /dev/stdout | cmd`) keeps nothing to tighten or truncate, and
	// ftruncate fails on one.
	if (fstatSync(output.fd).isFile()) {
		// Windows has no equivalent of the mode bits, so the file inherits the directory's ACL.
		if (output.secret && process.platform !== "win32") fchmodSync(output.fd, 0o600);
		ftruncateSync(output.fd);
	}
	// writeFileSync loops until every byte lands, unlike writeSync's single short-write-prone call.
	writeFileSync(output.fd, contents);
}

function parseUnixTimestamp(value: string): number {
	const timestamp = Number(value);
	if (!/^\d+$/.test(value) || !UnixSecondsSchema.safeParse(timestamp).success) {
		throw new Error("Expected unix timestamp");
	}
	return timestamp;
}

/** Seconds in a duration of whole `s`, `m`, `h`, or `d`, such as `90s` or `1d`. */
function parseDuration(value: string): number {
	const match = value.match(/^(\d+)(s|m|h|d)$/);
	if (!match) {
		throw new Error("Expected a duration such as 30m or 1d");
	}
	const unit = { s: 1, m: 60, h: 3600, d: 86400 }[match[2] as "s" | "m" | "h" | "d"];
	return Number.parseInt(match[1], 10) * unit;
}

program.parse();
