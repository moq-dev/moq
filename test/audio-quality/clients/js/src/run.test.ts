import { expect, test } from "bun:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("../../../run.sh", import.meta.url));

test("a row whose path changes must play beyond the change", () => {
	for (const profile of ["step", "congestion"]) {
		for (const duration of ["20", "30"]) {
			const result = Bun.spawnSync(["bash", script, "--profiles", profile, "--duration", duration, "--list"]);
			expect(result.exitCode).toBe(2);
			expect(result.stderr.toString()).toContain(`must exceed ${profile}'s change`);
		}
		const result = Bun.spawnSync(["bash", script, "--profiles", profile, "--duration", "31", "--list"]);
		expect(result.exitCode).toBe(0);
		expect(result.stdout.toString()).toContain(`chromium-opus-48000-${profile}`);
	}
});

test("short steady rows remain supported", () => {
	const result = Bun.spawnSync(["bash", script, "--profiles", "mild", "--duration", "20", "--list"]);
	expect(result.exitCode).toBe(0);
});

test("the nightly matrix includes every profile whose path changes", () => {
	const result = Bun.spawnSync(["bash", script, "--list"]);
	expect(result.exitCode).toBe(0);
	const rows = result.stdout
		.toString()
		.trim()
		.split("\n")
		.filter((row) => row.startsWith("chromium-"));
	expect(rows).toHaveLength(14);
	for (const profile of ["bursty", "step", "congestion"]) {
		expect(rows.filter((row) => row.endsWith(`-${profile}`))).toHaveLength(2);
	}
});

test("the A/V rows play in the browser, and the control and the collapse natively, beyond each profile's last rate change", () => {
	const listed = Bun.spawnSync([
		"bash",
		script,
		"--av",
		"--runtimes",
		"chromium,native",
		"--duration",
		"85",
		"--list",
	]);
	expect(listed.exitCode).toBe(0);
	expect(listed.stdout.toString().trim().split("\n")).toEqual([
		"chromium-opus-48000-av-steady",
		"native-opus-48000-av-steady",
		"chromium-aac-44100-av-steady",
		"native-aac-44100-av-steady",
		"chromium-opus-48000-av-bloat",
		"native-opus-48000-av-bloat",
		"chromium-aac-44100-av-bloat",
		"native-aac-44100-av-bloat",
		"chromium-opus-48000-av-staircase",
		"chromium-aac-44100-av-staircase",
		"chromium-opus-48000-av-wifi",
		"chromium-aac-44100-av-wifi",
	]);
	// Without --duration, an A/V profile plays long enough to cover its last change.
	const defaulted = Bun.spawnSync(["bash", script, "--av", "--list"]);
	expect(defaulted.exitCode).toBe(0);
	expect(defaulted.stderr.toString()).toContain("at 85s each");
	const short = Bun.spawnSync(["bash", script, "--profiles", "av-staircase", "--duration", "66", "--list"]);
	expect(short.exitCode).toBe(2);
	expect(short.stderr.toString()).toContain("must exceed av-staircase's change, which ends by 66s");
});
