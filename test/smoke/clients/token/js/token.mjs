// Drive the published @moq/auth library the way token.sh drives each CLI:
//
//   generate --out <path> --algorithm <alg> [--public <path>]
//   sign --key <path> --root <root> --publish <prefix> --subscribe <prefix>   (token on stdout)
//   verify --key <path> --root <root>   (token on stdin, claims as JSON on stdout)
//
// @moq/auth ships no CLI, so this adapter calls its API. token.sh runs it under both node
// and bun against the installed package, never the in-tree source.
import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const [command, ...rest] = process.argv.slice(2);

// TODO(0.22): delete once npm latest is a 0.22 @moq/auth. Releases before it ship a
// `moq-auth` bin with these same flags and lack this API's `Claims.authorize`, so run that bin
// under this runtime instead. The manifest is read off disk because @moq/auth's exports map
// doesn't expose ./package.json, which Node's strict ESM resolver refuses.
const pkgDir = new URL("./node_modules/@moq/auth/", import.meta.url);
const legacyBin = JSON.parse(readFileSync(new URL("package.json", pkgDir), "utf8")).bin?.["moq-auth"];
if (legacyBin) {
	const result = spawnSync(process.execPath, [fileURLToPath(new URL(legacyBin, pkgDir)), command, ...rest], {
		stdio: "inherit",
	});
	process.exit(result.status ?? 1);
}

const { Claims, Key } = await import("@moq/auth");
const { values } = parseArgs({
	args: rest,
	options: {
		out: { type: "string" },
		public: { type: "string" },
		algorithm: { type: "string" },
		key: { type: "string" },
		root: { type: "string", default: "" },
		publish: { type: "string", multiple: true },
		subscribe: { type: "string", multiple: true },
	},
});

function required(name) {
	const value = values[name];
	if (value === undefined) throw new Error(`${command} requires --${name}`);
	return value;
}

const readKey = () => Key.parse(readFileSync(required("key"), "utf8"));

switch (command) {
	case "generate": {
		const key = await Key.generate(required("algorithm"));
		if (values.public !== undefined) writeFileSync(values.public, JSON.stringify(Key.public(key)));
		writeFileSync(required("out"), JSON.stringify(key), { mode: 0o600 });
		break;
	}
	case "sign": {
		const issued = Math.floor(Date.now() / 1000);
		const claims = { root: values.root, issued, expires: issued + 3600 };
		if (values.publish) claims.publish = values.publish;
		if (values.subscribe) claims.subscribe = values.subscribe;
		console.log(await Key.sign(readKey(), claims));
		break;
	}
	case "verify": {
		const parsed = readKey();
		// WebCrypto cannot verify with a JWK that still carries its private half.
		const key = parsed.kty === "oct" ? parsed : Key.public(parsed);
		const claims = await Key.verify(key, readFileSync(0, "utf8").trim());
		Claims.authorize(claims, values.root);
		console.log(JSON.stringify(claims));
		break;
	}
	default:
		throw new Error(`unknown command: ${command}`);
}
