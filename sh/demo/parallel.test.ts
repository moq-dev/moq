import { expect, test } from "bun:test";
import { join } from "node:path";

const script = join(import.meta.dir, "parallel.ts");

function run(...args: string[]) {
	return Bun.spawn(["bun", script, ...args], {
		stdout: "pipe",
		stderr: "pipe",
		env: { ...process.env, NO_COLOR: "1" },
	});
}

function alive(pid: number): boolean {
	try {
		process.kill(pid, 0);
		return true;
	} catch {
		return false;
	}
}

test("prefixes each line, and the first exit stops the rest with its code", async () => {
	// The other command outlives the test unless its whole group, including the child it waits on, is stopped.
	const child = run(
		"one,three",
		"read -r < <(sleep 0.1); echo out; echo err >&2; printf partial; exit 3",
		"sleep 1000; true",
	);
	const [out, err, code] = await Promise.all([
		new Response(child.stdout).text(),
		new Response(child.stderr).text(),
		child.exited,
	]);
	expect(out).toBe("[one  ] out\n[one  ] partial\n");
	expect(err).toBe("[one  ] err\n");
	expect(code).toBe(3);
});

test("a signal stops every descendant, and a second one kills what ignores it", async () => {
	// The stubborn command also closes its output, which must not pass for its exit.
	const child = run(
		"graceful,stubborn",
		"sleep 1000 & wait",
		`exec bun -e '
			const { closeSync, writeSync } = require("node:fs");
			process.on("SIGTERM", () => {
				writeSync(1, "ignored\\n");
				closeSync(1);
				closeSync(2);
			});
			console.log(process.pid);
			setInterval(() => {}, 1000);
		'`,
	);
	const reader = child.stdout.pipeThrough(new TextDecoderStream()).getReader();
	let out = "";
	const until = async (pattern: RegExp) => {
		while (!pattern.test(out)) {
			const { value, done } = await reader.read();
			if (done) throw new Error(`exited early: ${out}`);
			out += value;
		}
		return pattern.exec(out) as RegExpExecArray;
	};
	const pid = Number((await until(/^\[stubborn\] (\d+)$/m))[1]);
	child.kill("SIGTERM");
	await until(/ignored/);
	expect(alive(pid)).toBe(true);
	child.kill("SIGTERM");
	expect(await child.exited).toBe(143);
	expect(alive(pid)).toBe(false);
});

test("a name for each command is required", async () => {
	expect(await run("a,b", "true").exited).toBe(1);
});
