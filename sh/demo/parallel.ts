// Runs commands side by side, prefixing each output line with its command's name, until one exits
// or a signal arrives; the rest are then stopped. A second signal kills whatever is still running.
//
// Usage: bun sh/demo/parallel.ts NAME,NAME... COMMAND COMMAND...
import { constants } from "node:os";

const [list = "", ...commands] = Bun.argv.slice(2);
const names = list.split(",");
if (!commands.length || names.length !== commands.length)
	throw new Error("usage: parallel.ts NAME,NAME... COMMAND COMMAND...");

const color = process.stdout.isTTY && !process.env.NO_COLOR;
const width = Math.max(...names.map((name) => name.length));
const windows = process.platform === "win32";

let stopping = false;
function stop(signal: NodeJS.Signals) {
	const sent = stopping ? "SIGKILL" : signal;
	stopping = true;
	for (const { child } of children) {
		if (windows) {
			Bun.spawnSync(["taskkill", "/pid", String(child.pid), "/T", "/F"], { stdout: "ignore", stderr: "ignore" });
			continue;
		}
		try {
			process.kill(-child.pid, sent);
		} catch {
			// The whole group already exited.
		}
	}
}

// Installed before anything starts, so an early signal cannot leave a command behind.
let signaled: number | undefined;
for (const name of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
	process.on(name, () => {
		signaled ??= 128 + constants.signals[name];
		stop(name);
	});
}

const children = commands.map((command, i) => {
	// Each leads its own process group, so stopping it reaches every descendant.
	const child = Bun.spawn(["bash", "-c", command], { stdout: "pipe", stderr: "pipe", detached: !windows });
	const name = names[i].padEnd(width);
	const prefix = color ? `\x1b[${31 + (i % 6)}m[${name}]\x1b[0m ` : `[${name}] `;
	const output = Promise.all([
		relay(child.stdout, process.stdout, prefix),
		relay(child.stderr, process.stderr, prefix),
	]);
	return { child, output };
});

async function relay(from: ReadableStream<Uint8Array>, to: NodeJS.WriteStream, prefix: string) {
	const decoder = new TextDecoder();
	let partial = "";
	for await (const chunk of from) {
		const lines = (partial + decoder.decode(chunk, { stream: true })).split("\n");
		partial = lines.pop() ?? "";
		if (lines.length) to.write(lines.map((line) => `${prefix}${line}\n`).join(""));
	}
	if (partial) to.write(`${prefix}${partial}\n`);
}

const code = await Promise.race(children.map(({ child }) => child.exited));
if (!stopping) stop("SIGTERM");
// A command can close its output before it exits, and its shell can exit before the processes it
// started, which hold its output open.
await Promise.all(children.flatMap(({ child, output }) => [child.exited, output]));
process.exit(signaled ?? code);
