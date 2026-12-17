// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
// Tests sh/gh/winget.sh against a fake `gh`, and release-winget.yml's step
// gating: a branch dry run stays read-only, and fork-sync and manifest
// submission failures report under separate titles.
import { afterAll, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { YAML } from "bun";

const script = resolve("sh/gh/winget.sh");
const root = mkdtempSync(join(tmpdir(), "moq-winget-"));
afterAll(() => rmSync(root, { recursive: true, force: true }));

// The fake records each call's argv in $FAKE/calls and answers from env vars.
writeFileSync(
	join(root, "gh"),
	`#!/usr/bin/env bash
printf '%s\\n' "$*" >>"$FAKE/calls"
case "$*" in
"release view"*) printf '%s\\n' $ASSETS ;;
"api --include user"*) printf 'HTTP/2.0 200 OK\\r\\nX-Oauth-Scopes: %s\\r\\n\\r\\nkixelated\\n' "$SCOPES" ;;
"api repos/microsoft/winget-pkgs/compare/"*) echo "$AHEAD $BEHIND" ;;
"api --method POST"*)
    [[ -z "\${MERGE_ERROR:-}" ]] || { echo "gh: $MERGE_ERROR (HTTP 422)" >&2; exit 1; }
    echo "$MERGE_TYPE" ;;
*) echo "unexpected gh $*" >&2; exit 1 ;;
esac
`,
);
chmodSync(join(root, "gh"), 0o755);

type Run = { code: number; stdout: string; stderr: string; calls: string[]; output: string };

function run(mode: string, env: Record<string, string>): Run {
	const dir = mkdtempSync(join(root, "run-"));
	const outputFile = join(dir, "output");
	writeFileSync(outputFile, "");
	const proc = Bun.spawnSync(["bash", script, mode], {
		env: {
			PATH: `${root}:${process.env.PATH}`,
			FAKE: dir,
			GH_TOKEN: "token",
			GITHUB_OUTPUT: outputFile,
			GITHUB_REPOSITORY: "moq-dev/moq",
			TAG: "moq-cli-v1.2.3",
			IDENTIFIER: "moq-dev.moq",
			VERSION: "1.2.3",
			INSTALLERS_REGEX: "-x86_64-pc-windows-msvc\\.zip$",
			SCOPES: "public_repo, workflow",
			AHEAD: "0",
			BEHIND: "5",
			MERGE_TYPE: "fast-forward",
			...env,
		},
	});
	let calls: string[] = [];
	try {
		calls = readFileSync(join(dir, "calls"), "utf8").trim().split("\n");
	} catch {}
	return {
		code: proc.exitCode,
		stdout: proc.stdout.toString(),
		stderr: proc.stderr.toString(),
		calls,
		output: readFileSync(outputFile, "utf8"),
	};
}

const posts = (r: Run) => r.calls.filter((call) => call.includes("POST"));
const SYNC_FAILED = "::error title=WinGet fork sync failed::";

test("dry run resolves the Windows zip and only reads", () => {
	const r = run("dry-run", {
		ASSETS: "moq-cli-v1.2.3-x86_64-pc-windows-msvc.zip moq-cli-v1.2.3-aarch64-apple-darwin.tar.gz",
	});
	expect(r.code).toBe(0);
	expect(r.calls).toEqual(["release view moq-cli-v1.2.3 --repo moq-dev/moq --json assets --jq .assets[].name"]);
});

test("dry run fails without a Windows zip", () => {
	const r = run("dry-run", { ASSETS: "moq-cli-v1.2.3-aarch64-apple-darwin.tar.gz" });
	expect(r.code).toBe(1);
	expect(r.stdout).toContain("::error title=WinGet dry run failed::");
});

test("sync fast-forwards a fork that is only behind", () => {
	const r = run("sync", {});
	expect(r.code).toBe(0);
	expect(r.output).toBe("user=kixelated\n");
	expect(posts(r)).toEqual([
		"api --method POST repos/kixelated/winget-pkgs/merge-upstream -f branch=master --jq .merge_type",
	]);
});

test("sync accepts classic repo scope in place of public_repo, with any spacing", () => {
	expect(run("sync", { SCOPES: "gist, repo, workflow" }).code).toBe(0);
	expect(run("sync", { SCOPES: "public_repo,workflow" }).code).toBe(0);
});

test("sync accepts a fork another tag's run synced first", () => {
	expect(run("sync", { MERGE_TYPE: "none" }).code).toBe(0);
});

test("sync skips an up-to-date fork", () => {
	const r = run("sync", { BEHIND: "0" });
	expect(r.code).toBe(0);
	expect(posts(r)).toEqual([]);
});

for (const scopes of ["public_repo", "workflow", ""]) {
	test(`sync fails before writing when the token has scopes '${scopes}'`, () => {
		const r = run("sync", { SCOPES: scopes });
		expect(r.code).toBe(1);
		expect(r.stdout).toContain(SYNC_FAILED);
		expect(r.calls).toHaveLength(1);
	});
}

test("sync refuses to merge over fork-only commits", () => {
	const r = run("sync", { AHEAD: "2" });
	expect(r.code).toBe(1);
	expect(r.stdout).toContain(SYNC_FAILED);
	expect(posts(r)).toEqual([]);
});

test("sync reports GitHub's refusal as a sync failure", () => {
	const r = run("sync", { MERGE_ERROR: "refusing to allow a Personal Access Token to create or update workflow" });
	expect(r.code).toBe(1);
	expect(r.stderr).toContain("refusing to allow");
	expect(r.stdout).toContain(SYNC_FAILED);
});

test("sync fails on anything but a fast-forward", () => {
	const r = run("sync", { MERGE_TYPE: "merge" });
	expect(r.code).toBe(1);
	expect(r.stdout).toContain(SYNC_FAILED);
});

// release-winget.yml gating: secrets and writes only on a release tag.
type Step = { id?: string; if?: string; run?: string };
const workflow = YAML.parse(await Bun.file(".github/workflows/release-winget.yml").text()) as {
	permissions: Record<string, string>;
	jobs: { publish: { environment: string; steps: Step[] } };
};
const job = workflow.jobs.publish;
const step = (id: string) => job.steps.find((s) => s.id === id) as Step;

test("a branch dry run never touches WINGET_TOKEN or the publish Environment", () => {
	expect(workflow.permissions).toEqual({ contents: "read" });
	expect(job.environment).toBe("${{ github.ref_type == 'tag' && 'publish' || '' }}");
	expect(step("dry").if).toBe("steps.mode.outputs.dry_run == 'true'");
	expect(step("gate").if).toBe("steps.mode.outputs.dry_run == 'false'");
	for (const s of job.steps) {
		if (JSON.stringify(s).includes("WINGET_TOKEN") && s.id !== "gate") {
			expect(s.if).toContain("steps.gate.outputs.enabled == 'true'");
		}
	}
});

test("the fork syncs in its own step before submission", () => {
	const ids = job.steps.map((s) => s.id);
	expect(ids.indexOf("fork")).toBeLessThan(ids.indexOf("submit"));
	expect(step("fork").run).toBe("just gh winget sync");
});
