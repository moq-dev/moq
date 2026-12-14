// Preloaded only in the isolated release CLI. PATH is empty of tools even if a call escapes the spy.
import { spyOn } from "bun:test";
import * as commands from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { Instant } from "@moq/clock";
import { Manual } from "@moq/clock/test";

type Manifest = {
	dependencies?: Record<string, string>;
	peerDependencies?: Record<string, string>;
};
// `misses` answers E404 to that many views before the reply, as a CDN still catching up.
type Reply = { output?: string; misses?: number } | { error: string };

/** Command responses for one release invocation. */
export type Fixture = {
	manifest: Manifest;
	published?: boolean;
	replies?: Record<string, Reply>;
};

const fixture: Fixture = JSON.parse(readFileSync("fixture.json", "utf8"));
const calls: string[][] = [];
// Only view reads stdout. Build, pack and publish inherit stdio.
const cli: { execFileSync(tool: string, args: string[], options: commands.ExecFileSyncOptions): string | Buffer } =
	commands;
spyOn(cli, "execFileSync").mockImplementation((tool, args, options) => {
	calls.push([tool, ...args]);
	const [command, spec] = args;
	if (tool === "bun" && command === "run" && spec === "build") {
		mkdirSync("dist", { recursive: true });
		writeFileSync("dist/package.json", JSON.stringify(fixture.manifest));
		return "";
	}
	if (tool === "npm" && (command === "pack" || command === "publish")) {
		if (options.cwd !== "dist") throw new Error("Expected to package dist");
		return "";
	}
	if (tool !== "npm" || command !== "view") throw new Error(`Unexpected command: ${tool} ${args.join(" ")}`);
	if (spec === "@moq/fixture") return fixture.published ? "1.0.0" : "0.9.0";

	const reply = fixture.replies?.[spec];
	const views = calls.filter((call) => call[2] === spec).length;
	if (!args.includes("--json")) throw new Error("Expected npm view --json");
	if (reply && !("error" in reply) && views > (reply.misses ?? 0)) {
		return reply.output ? JSON.stringify(reply.output.split("\n")) : "";
	}
	const network = reply && "error" in reply;
	const code = network ? "ECONNRESET" : "E404";
	throw Object.assign(new Error(code), {
		stdout: JSON.stringify({ error: { code } }),
		stderr: network ? reply.error : "E404: version not found",
	});
});

const clock = new Manual();
clock.install();
process.on("exit", () => {
	writeFileSync("calls.json", JSON.stringify(calls));
	console.log(`waited ${clock.now().since(Instant.ZERO).asSecs()}s`);
});
void (async () => {
	for (;;) await clock.fire();
})();
