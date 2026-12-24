import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const src = import.meta.dir;

// Each case runs as its own test under the real preload, since the guard fails a test from a host callback.
const fixture = `
import { expect, test } from "bun:test";
import { Clock, Duration, now, origin, sleep, timeout, wall } from ${JSON.stringify(join(src, "index.ts"))};
import { host } from ${JSON.stringify(join(src, "host.ts"))};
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
const fired = Promise.withResolvers();
test("leaks a timer past its end", () => {
	arm(fired.resolve);
});
test("runs while an earlier test's timer fires", async () => {
	await fired.promise;
});
let leakedClock;
test("captures a host clock for a later read", () => {
	leakedClock = Clock.current();
});
test("runs while an earlier test's captured clock is read", () => {
	leakedClock.now();
});
`;

test("the preload denies host reads and attributes timers and captured clocks to the test that created them", () => {
	const dir = mkdtempSync(join(tmpdir(), "moq-clock-guard-"));
	try {
		writeFileSync(join(dir, "bunfig.toml"), `[test]\npreload = [${JSON.stringify(join(src, "preload.ts"))}]\n`);
		writeFileSync(join(dir, "fixture.test.ts"), fixture);
		const run = Bun.spawnSync(["bun", "test", "--reporter=junit", "--reporter-outfile=report.xml"], { cwd: dir });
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
			"leaks a timer past its end": "pass",
			"runs while an earlier test's timer fires": "pass",
			"captures a host clock for a later read": "pass",
			"runs while an earlier test's captured clock is read": "pass",
		});
		const stderr = run.stderr.toString();
		expect(stderr).toContain("read from the host clock: install a Manual clock or call hostTime()");
		expect(stderr).toContain("a timer fired on the host clock");
		expect(stderr).not.toContain("UNREACHABLE_");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});
