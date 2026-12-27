import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const src = import.meta.dir;

// Each case runs as its own test under the real preload, since the guard fails a test from a host callback.
const fixture = `
import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Clock, Duration, now, origin, sleep, timeout, wall } from ${JSON.stringify(join(src, "index.ts"))};
import { guard, host } from ${JSON.stringify(join(src, "host.ts"))};
import { hostTime } from ${JSON.stringify(join(src, "test.ts"))};
import { Manual } from ${JSON.stringify(join(src, "manual.ts"))};

const ms = (n) => Duration.millis(n);

const arm = (ready) => host.arm((performance.now() + 5) * 1_000_000, ready, true);
test("a host timer fires during its own test", async () => {
	await new Promise(arm);
});
test("races sleep to prove nothing happened", async () => {
	await Promise.race([new Promise(() => {}), sleep(ms(5))]);
});
test("a watchdog on progress that settles first", async () => {
	await timeout(ms(1000), Promise.resolve(1));
});
test("a sleep already due", async () => {
	await sleep(Duration.ZERO);
});
test("direct host.now fails synchronously", () => {
	host.now();
	console.error("UNREACHABLE_NOW");
});
test("direct host.wall fails synchronously", () => {
	host.wall();
	console.error("UNREACHABLE_WALL");
});
test("direct host.origin fails synchronously", () => {
	host.origin();
	console.error("UNREACHABLE_ORIGIN");
});
test("a captured host clock read fails", () => {
	const captured = Clock.current();
	const installed = new Manual().install();
	try {
		captured.now();
		console.error("UNREACHABLE_CAPTURED");
	} finally {
		installed.close();
	}
});
test("a swallowed host read still fails the test", () => {
	try {
		host.now();
	} catch {}
});
test("manual clock reads pass", () => {
	const installed = new Manual().install();
	try {
		now();
		wall();
		origin();
		Clock.current().now();
	} finally {
		installed.close();
	}
});
test("opted out with hostTime", async () => {
	hostTime(); // the case under test
	host.now();
	host.wall();
	host.origin();
	Clock.current().now();
	now();
	wall();
	origin();
	await sleep(ms(5));
});
const debug = console.debug;
const setup = setTimeout(() => {}, 60_000);
test("setup stays outside ownership", () => {});
test("setup still active", () => {
	expect(setup._destroyed).toBe(false);
	clearTimeout(setup);
});
const later = () => (performance.now() + 60_000) * 1_000_000;
const handles = [];
const schedule = guard.schedule;
guard.schedule = (...args) => {
	const timer = schedule(...args);
	handles.push(timer);
	return timer;
};
function clean() {
	expect(console.debug).toBe(debug);
	using fresh = spyOn(console, "debug");
	expect(fresh.mock.calls).toEqual([]);
	for (const handle of handles.splice(0)) expect(handle._destroyed).toBe(true);
}
test("explicit and scoped restores", () => {
	spyOn(console, "debug").mockRestore();
	using scoped = spyOn(console, "debug");
	spyOn({ method() {} }, "method");
});
test("finish cleanup", () => {
	const spy = spyOn(console, "debug");
	const timer = setTimeout(() => {}, 60_000);
	onTestFinished(() => {
		spy.mockRestore();
		clearTimeout(timer);
	});
});
test("leaks a spy", () => {
	spyOn(console, "debug").mockImplementation(() => {});
	spyOn(console, "debug");
	console.debug("old call");
});
test("fresh spy", clean);
for (const mode of ["guarded", "hostTime"]) {
	const allow = () => { if (mode === "hostTime") hostTime(); };
	test(mode + " timeout", () => {
		allow();
		handles.push(setTimeout(() => {}, 60_000).unref());
	});
	test(mode + " interval", () => {
		allow();
		handles.push(setInterval(() => {}, 60_000));
	});
	test(mode + " arm", () => {
		allow();
		host.arm(later(), () => {}, false);
	});
	test(mode + " cleaned", () => {
		expect(handles).toHaveLength(3);
		clean();
	});
}
test("throws with leaks", () => {
	spyOn(console, "debug");
	handles.push(setTimeout(() => {}, 60_000));
	handles.push(setInterval(() => {}, 60_000));
	host.arm(later(), () => {}, true);
	throw new Error("body failed");
});
test("clean after throw", clean);
test("leaks in finish", () => {
	onTestFinished(() => {
		spyOn(console, "debug");
		handles.push(setInterval(() => {}, 60_000));
		host.arm(later(), () => {}, false);
	});
});
test("clean after finish", clean);
test("throws in teardown", () => {
	spyOn(console, "debug");
	handles.push(setTimeout(() => {}, 60_000));
	onTestFinished(() => { throw new Error("teardown failed"); });
});
test("clean after teardown", clean);
test("completed timers", async () => {
	clearTimeout(setTimeout(() => {}, 60_000));
	clearInterval(+setInterval(() => {}, 60_000));
	await new Promise(resolve => setTimeout(function(a, b) {
		expect([a, b]).toEqual([1, 2]);
		resolve();
	}, 0, 1, 2));
	await new Promise(resolve => {
		const id = setInterval((value) => {
			expect(value).toBe(3);
			clearInterval(id);
			resolve();
		}, 1, 3);
	});
	const disarm = host.arm(later(), () => {}, true);
	disarm();
	disarm();
	host.arm(0, () => {}, true);
});
test("discarded Manual", () => {
	const installed = new Manual().install();
	void sleep(ms(60_000));
	installed.close();
});
let leakedClock;
test("captures a host clock for a later read", () => {
	leakedClock = Clock.current();
});
test("runs while an earlier test's captured clock is read", () => {
	leakedClock.now();
});
`;

const cleanup = `
import { afterEach, onTestFinished } from "bun:test";
import { guard } from ${JSON.stringify(join(src, "host.ts"))};
afterEach(() => {
	if (!globalThis.order) return;
	order.push(guard.test ? "preload" : "too early");
	clearTimeout(globalThis.sweep);
	onTestFinished(() => {
		order.push(guard.test ? "still owned" : "checked");
		console.log(order.join(","));
		delete globalThis.order;
	});
});
`;

const orderFixture = `
import { afterEach, describe, mock, onTestFinished, spyOn, test } from "bun:test";
afterEach(() => { order.push("file1"); mock.restore(); });
afterEach(() => { order.push("file2"); });
describe("teardown", () => {
	afterEach(() => { order.push("suite1"); });
	afterEach(() => { order.push("suite2"); });
	test("file restore", () => {
		globalThis.order = [];
		globalThis.sweep = setTimeout(() => {}, 60_000);
		spyOn(console, "debug");
		onTestFinished(() => { order.push("finish1"); });
		onTestFinished(() => { order.push("finish2"); });
	});
});
`;

test("the preload reports creations to their owner after Bun teardown and cleans up before the next test", () => {
	const dir = mkdtempSync(join(tmpdir(), "moq-clock-guard-"));
	try {
		writeFileSync(
			join(dir, "bunfig.toml"),
			`[test]\npreload = [${JSON.stringify(join(src, "preload.ts"))}, "./cleanup.ts"]\n`,
		);
		writeFileSync(join(dir, "cleanup.ts"), cleanup);
		writeFileSync(join(dir, "first.test.ts"), orderFixture);
		writeFileSync(join(dir, "fixture.test.ts"), fixture);
		const run = Bun.spawnSync(
			[
				"bun",
				"test",
				"./first.test.ts",
				"./fixture.test.ts",
				"--reporter=junit",
				"--reporter-outfile=report.xml",
			],
			{ cwd: dir },
		);
		const report = readFileSync(join(dir, "report.xml"), "utf8");
		const results = Object.fromEntries(
			[...report.matchAll(/<testcase name="([^"]+)"[^>]*?(\/?)>/g)].map(([, name, closed]) => [
				name.replaceAll("&apos;", "'"),
				closed ? "pass" : "fail",
			]),
		);
		expect(results).toEqual({
			"a host timer fires during its own test": "fail",
			"races sleep to prove nothing happened": "fail",
			"a watchdog on progress that settles first": "fail",
			"a sleep already due": "fail",
			"direct host.now fails synchronously": "fail",
			"direct host.wall fails synchronously": "fail",
			"direct host.origin fails synchronously": "fail",
			"a captured host clock read fails": "fail",
			"a swallowed host read still fails the test": "fail",
			"manual clock reads pass": "pass",
			"opted out with hostTime": "pass",
			"file restore": "pass",
			"setup stays outside ownership": "pass",
			"setup still active": "pass",
			"explicit and scoped restores": "pass",
			"finish cleanup": "pass",
			"leaks a spy": "fail",
			"fresh spy": "pass",
			"guarded timeout": "fail",
			"guarded interval": "fail",
			"guarded arm": "fail",
			"guarded cleaned": "pass",
			"hostTime timeout": "fail",
			"hostTime interval": "fail",
			"hostTime arm": "fail",
			"hostTime cleaned": "pass",
			"throws with leaks": "fail",
			"clean after throw": "pass",
			"leaks in finish": "fail",
			"clean after finish": "pass",
			"throws in teardown": "fail",
			"clean after teardown": "pass",
			"completed timers": "pass",
			"discarded Manual": "pass",
			"captures a host clock for a later read": "pass",
			"runs while an earlier test's captured clock is read": "pass",
		});
		expect(run.stdout.toString()).toContain("suite1,suite2,file1,file2,preload,finish1,finish2,checked");
		const stderr = run.stderr.toString();
		const failure = (name: string) => report.split(`<testcase name="${name}"`)[1].split("</testcase>")[0];
		for (const mode of ["guarded", "hostTime"]) {
			for (const [kind, message] of [
				["timeout", "host timeout leaked"],
				["interval", "host interval leaked"],
				["arm", "host.arm created here"],
			]) {
				const entry = failure(`${mode} ${kind}`);
				expect(entry).toContain(message);
				expect(entry).toMatch(/fixture\.test\.ts:\d+:\d+/);
				if (kind === "arm") expect(entry).not.toContain("host timeout leaked");
			}
		}
		expect(failure("leaks a spy")).toContain("console.debug spy leaked");
		expect(failure("leaks a spy")).toMatch(/fixture\.test\.ts:\d+:\d+/);
		for (const name of ["throws with leaks", "leaks in finish"]) {
			const entry = failure(name);
			expect(entry).toContain("console.debug spy leaked");
			expect(entry).toContain("host interval leaked");
			expect(entry).toContain("host.arm created here");
		}
		expect(failure("throws with leaks")).toContain("body failed");
		expect(failure("throws with leaks")).toContain("host timeout leaked");
		expect(stderr).toContain("read from the host clock: install a Manual clock or call hostTime()");
		expect(stderr).toContain("a timer fired on the host clock");
		expect(stderr).not.toContain("UNREACHABLE_");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});
