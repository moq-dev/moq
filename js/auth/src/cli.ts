#!/usr/bin/env node

import { closeSync, fchmodSync, openSync, readFileSync, realpathSync, statSync, writeFileSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { wall } from "@moq/clock";
import { Command, Option } from "commander";
import { base64url } from "jose";
import type { Algorithm } from "./algorithm.ts";
import { Claims, prefixes, type Scope, ScopeSchema } from "./claims.ts";
import { Key } from "./key.ts";
import * as Path from "./path.ts";
import { VERSION } from "./version.ts";
import { encodeClaims, encodeGrants } from "./wire.ts";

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
			if (options.public !== undefined && sameDestination(options.out, options.public)) {
				throw new Error("--out and --public name the same destination; give each key its own");
			}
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

			// Derived before anything is written, so a symmetric key fails without leaving a file.
			// The public key goes first, so a failed write never replaces the signing key.
			if (options.public !== undefined) output(options.public, encodeKey(Key.public(key)), false);
			output(options.out, encodeKey(key), true);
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
				...(options.issued && { issued: options.issued }),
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

/** Whether two output paths reach the same place: both stdout, or one file however spelled. */
function sameDestination(a: string, b: string): boolean {
	if (a === "-" || b === "-") return a === b;
	try {
		// Hard links share one file under two names.
		const [x, y] = [statSync(a), statSync(b)];
		return x.dev === y.dev && x.ino === y.ino;
	} catch {
		const [x, y] = [realDestination(a), realDestination(b)];
		return x !== undefined && x === y;
	}
}

/**
 * The path a write to `path` lands on, with symlinks resolved, even for a file that does not
 * exist yet: its directory's real path joined with its name.
 */
function realDestination(path: string): string | undefined {
	try {
		return realpathSync(path);
	} catch {
		try {
			const absolute = resolve(path);
			return join(realpathSync(dirname(absolute)), basename(absolute));
		} catch {
			return undefined;
		}
	}
}

/** Write `contents` to `path`, or to stdout for `-`, owner-only when it holds a private key. */
function output(path: string, contents: string, secret: boolean) {
	if (path === "-") console.log(contents);
	else if (secret) writePrivateFileSync(path, contents);
	else writeFileSync(path, contents, "utf-8");
}

/**
 * Write a file holding private key material, restricted to the owner on Unix.
 *
 * The `mode` on open(2) only applies when the file is created, and is masked by the umask either
 * way. Chmod the handle before writing so overwriting an existing world-readable key tightens it
 * and the secret never sits in a readable file.
 */
function writePrivateFileSync(path: string, contents: string) {
	const fd = openSync(path, "w", 0o600);
	try {
		// Windows has no equivalent of the mode bits, so the file inherits the directory's ACL.
		if (process.platform !== "win32") {
			fchmodSync(fd, 0o600);
		}
		// writeFileSync loops until every byte lands, unlike writeSync's single short-write-prone call.
		writeFileSync(fd, contents);
	} finally {
		closeSync(fd);
	}
}

function parseUnixTimestamp(value: string): number {
	const timestamp = Number.parseInt(value, 10);
	if (Number.isNaN(timestamp)) {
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
