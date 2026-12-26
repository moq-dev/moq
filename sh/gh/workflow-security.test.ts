// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
// Which code may reach a secret, a write token, or a self-hosted runner's persistent caches.
// Only security invariants belong here: how a workflow is laid out is its own business.
import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";

type Step = { if?: string; uses?: string; run?: string; env?: Record<string, string>; with?: Record<string, unknown> };
type Job = {
	if?: string;
	uses?: string;
	secrets?: unknown;
	"runs-on"?: unknown;
	environment?: string | { name?: string };
	permissions?: Record<string, string>;
	steps?: Step[];
};
type Workflow = { on: Record<string, unknown>; permissions?: Record<string, string>; jobs: Record<string, Job> };

const text = (name: string) => readFileSync(`.github/workflows/${name}`, "utf8");
const workflows = new Map<string, Workflow>(
	readdirSync(".github/workflows")
		.filter((name) => name.endsWith(".yml"))
		.map((name) => [name, Bun.YAML.parse(text(name)) as Workflow]),
);
const read = (name: string) => {
	const workflow = workflows.get(name);
	if (!workflow) throw new Error(`no workflow ${name}`);
	return workflow;
};
const jobs = [...workflows].flatMap(([name, workflow]) =>
	Object.entries(workflow.jobs).map(([id, job]) => ({ name: `${name}:${id}`, workflow, job })),
);
const environment = (job: Job) => (typeof job.environment === "object" ? job.environment.name : job.environment) ?? "";

const RUST_CACHE = "./.github/actions/rust-cache";
const CANDIDATE = "refs/heads/quest-queue/main/candidate";
const GROUPS = ["main", "release"].map((base) => `refs/heads/gh-readonly-queue/${base}/pr-1-${"0".repeat(40)}`);

// Whether a guard step's script admits a ref: expressions compare case-insensitively, so scripts decide.
const admits = (step: Step, env: Record<string, string>) =>
	Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step.run ?? "exit 0"], {
		env: { PATH: process.env.PATH, ...env },
	}).exitCode === 0;

test("the merge queue holds no secret or write token and checks its exact ref before checkout", () => {
	for (const name of ["queue.yml", "queue-build.yml", "queue-nvidia.yml"]) {
		const workflow = read(name);
		expect(text(name), name).not.toMatch(/\bsecrets\s*[.[]/);
		expect(workflow.permissions, name).toEqual({ contents: "read" });
		for (const job of Object.values(workflow.jobs)) {
			expect([job.permissions, job.secrets, job.environment], name).toEqual([undefined, undefined, undefined]);
		}
	}
	for (const [name, admitted, workflow] of [
		["queue-build.yml", CANDIDATE, "Queue"],
		["queue-nvidia.yml", "refs/heads/main", "NVIDIA"],
	]) {
		for (const { steps = [] } of Object.values(read(name).jobs)) {
			// The first step, so no action or checkout runs ahead of it.
			const guard = steps[0];
			expect(guard.if, name).toBe("github.event_name == 'push'");
			expect(guard.env?.REF, name).toBe("${{ github.ref }}");
			if (name === "queue-nvidia.yml") {
				expect(guard.env?.WORKFLOW).toBe("${{ github.workflow }}");
				for (const other of ["Queue", "nvidia"]) {
					expect(admits(guard, { REF: admitted, WORKFLOW: other }), other).toBe(false);
				}
			}
			expect(admits(guard, { REF: admitted, WORKFLOW: workflow }), name).toBe(true);
			for (const ref of [admitted.toUpperCase(), "refs/heads/feature", "refs/pull/1/merge", ""]) {
				expect(admits(guard, { REF: ref, WORKFLOW: workflow }), `${name} at ${ref}`).toBe(false);
			}
			const checkouts = steps.filter((step) => step.uses?.startsWith("actions/checkout@"));
			expect(checkouts.length, name).toBeGreaterThan(0);
			for (const step of checkouts) expect(step.with?.["persist-credentials"], name).toBe(false);
		}
	}
});

test("the skipped queue check is posted only on an open pull request's head, never a merge group's", () => {
	const { permissions, jobs } = read("queue-pr.yml");
	expect(permissions).toEqual({ contents: "read" });
	expect(jobs.nvidia.permissions).toBeUndefined();
	const job = jobs["merge-queue"];
	expect(job.if).toBe("github.event_name == 'workflow_dispatch'");
	expect(job.permissions).toEqual({ checks: "write", "pull-requests": "read" });
	// One script, so no checkout or action runs beside the write token.
	expect(job.steps?.map((step) => step.uses)).toEqual([undefined]);
	const [head, group] = ["a".repeat(40), "b".repeat(40)];
	const run = `gh() { case "$*" in *"/pulls?state=open&"*) jq -r "\${!#}" <<<"$PULLS" ;; esac; }\n${job.steps?.[0].run}`;
	const PULLS = JSON.stringify([{ number: 1, head: { sha: head } }]);
	for (const [SHA, ok] of [
		[head, true],
		[group, false],
		["main", false],
	] as const) {
		expect(admits({ run }, { SHA, PULLS, REPO: "o/r", CONTEXT: "c", NVIDIA_CONTEXT: "n" }), SHA).toBe(ok);
	}
});

test("Dependabot landing runs only main's code beside the bot key, which cannot edit workflows", () => {
	const { steps = [] } = read("dependabot.yml").jobs["request-landing"];
	const using = (action: string) => steps.filter((step) => step.uses?.startsWith(`actions/${action}@`));
	expect(using("checkout").map((step) => step.with?.ref)).toEqual(["main"]);
	const tokens = using("create-github-app-token");
	expect(tokens.length).toBe(1);
	expect(tokens[0].with).not.toHaveProperty("permission-workflows");
	// Naming none would grant every permission the app holds.
	expect(tokens[0].with).toHaveProperty("permission-contents");
});

test("a self-hosted runner admits only reviewed trees to its persistent caches", () => {
	const { steps } = Bun.YAML.parse(readFileSync(`${RUST_CACHE}/action.yml`, "utf8")).runs as { steps: Step[] };
	const [reviewed, exact] = steps;
	const refused = new Function("runner", "github", "startsWith", `return (${reviewed.if});`);
	const startsWith = (value: string, prefix: string) => value.startsWith(prefix);
	const refs = [
		"refs/heads/main",
		"refs/heads/release",
		"refs/heads/feature",
		"refs/pull/1/merge",
		CANDIDATE,
		...GROUPS,
	];
	for (const workflow of ["Queue", "NVIDIA", "Untrusted"]) {
		for (const event of ["merge_group", "pull_request", "push", "schedule", "workflow_dispatch"]) {
			for (const ref of refs) {
				for (const ref_protected of [false, true]) {
					const trusted =
						(workflow === "Queue" && event === "merge_group" && GROUPS.includes(ref)) ||
						(workflow === "Queue" && event === "push" && ref === CANDIDATE) ||
						(["push", "schedule", "workflow_dispatch"].includes(event) && ref_protected && ref === refs[0]);
					const github = { workflow, event_name: event, ref, ref_protected };
					expect(refused({ environment: "self-hosted" }, github, startsWith), JSON.stringify(github)).toBe(
						!trusted,
					);
				}
			}
		}
	}
	expect(admits(reviewed, {})).toBe(false);
	expect(exact.if).toBe("runner.environment == 'self-hosted' && github.event_name != 'merge_group'");
	expect(exact.env).toEqual({ WORKFLOW: "${{ github.workflow }}", REF: "${{ github.ref }}" });
	for (const [WORKFLOW, REF, ok] of [
		["Queue", CANDIDATE, true],
		["queue", CANDIDATE, false],
		["NVIDIA", CANDIDATE, false],
		["Queue", CANDIDATE.toUpperCase(), false],
		["Nightly", "refs/heads/main", true],
		["Nightly", "refs/heads/Main", false],
	] as const) {
		expect(admits(exact, { WORKFLOW, REF }), `${WORKFLOW} at ${REF}`).toBe(ok);
	}
	const mbx = steps.findIndex(
		(step) => /mr-boxington|setup-mbx/.test(step.uses ?? "") || /\bmbx /.test(step.run ?? ""),
	);
	expect(mbx).toBeGreaterThan(1);
});

test("hosted Rust cache users trade an OIDC token for their key and hold none", () => {
	for (const name of workflows.keys()) expect(text(name), name).not.toContain("MBX_B2_");
	const users = jobs.filter(({ job }) => job.steps?.some((step) => step.uses === RUST_CACHE));
	const hosted = users.filter(
		({ job }) => !(Array.isArray(job["runs-on"]) && job["runs-on"].includes("self-hosted")),
	);
	expect(hosted.length).toBeGreaterThan(0);
	for (const { name, workflow, job } of hosted) {
		expect((job.permissions ?? workflow.permissions)?.["id-token"], name).toBe("write");
		expect(environment(job), name).not.toContain("cache-write");
	}
});

test("cache-write jobs never execute a compiler-cache action", () => {
	const privileged = jobs.filter(({ job }) => environment(job) === "cache-write");
	expect(privileged.length).toBeGreaterThan(0);
	for (const { name, job } of privileged) {
		for (const step of job.steps ?? []) {
			const code = `${step.uses ?? ""}\n${step.run ?? ""}`;
			expect(code, name).not.toMatch(/mr-boxington|setup-mbx|actions\/cache|(?:^|\W)mbx(?:\W|$)/i);
		}
	}

	const build = read("cache.yml").jobs.build;
	expect(build.environment).toBeUndefined();
	expect(build.permissions).toEqual({ contents: "read", "id-token": "write" });
	expect(build.steps?.some((step) => step.uses === RUST_CACHE)).toBe(true);
});

test("jobs on the queue's shared async runners run only main and hold no secret or write token", () => {
	const shared = jobs.filter(({ job }) => JSON.stringify(job["runs-on"] ?? "").includes("public-async"));
	expect(shared.length).toBeGreaterThan(0);
	const guard = `github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || `;
	for (const { name, workflow, job } of shared) {
		const runner = String(job["runs-on"]).replace("matrix.runner == 'ubuntu-24.04' && ", "");
		expect(runner.startsWith(`\${{ ${guard}`), name).toBe(true);
		expect(environment(job), name).toBe("");
		expect(JSON.stringify(job), name).not.toMatch(/\bsecrets\s*[.[]/);
		for (const [scope, access] of Object.entries(job.permissions ?? workflow.permissions ?? {})) {
			expect(access !== "write" || scope === "id-token", `${name} grants ${scope}: ${access}`).toBe(true);
		}
	}
});

test("a privileged workflow_run verifies a protected release tag before the triggering commit's code", () => {
	const { if: condition = "", steps = [] } = read("release-py.yml").jobs.build;
	// Each accepted prefix is one the `release tags` ruleset protects, or a pusher could tag their own commit.
	const prefixes = [...condition.matchAll(/head_branch, '([^']+)'\)/g)].map((match) => match[1]);
	expect(prefixes.length).toBeGreaterThan(0);
	for (const prefix of prefixes) expect(prefix).toMatch(/^(moq-(relay|cli|gst|ffi)|libmoq|c|cpp)-v$/);
	const [gate] = steps;
	expect(gate.if).toBe("github.event_name == 'workflow_run'");
	expect(gate.env?.TAG).toBe("${{ github.event.workflow_run.head_branch }}");
	expect(gate.env?.SHA).toBe("${{ github.event.workflow_run.head_sha }}");
	for (const [tagged, ok] of [
		["a", true],
		["b", false],
		["", false],
	] as const) {
		const run = `gh() { [[ "$2" == repos/o/r/commits/refs/tags/v1 ]] && echo "${tagged}"; }\n${gate.run}`;
		expect(admits({ run }, { GITHUB_REPOSITORY: "o/r", TAG: "v1", SHA: "a" }), `tag at '${tagged}'`).toBe(ok);
	}
});

test("release credentials stay in the environments that protect them", () => {
	for (const { name, workflow, job } of jobs) {
		// GitHub runs these triggers as `main`, which the `publish` environment does not admit.
		if ("schedule" in workflow.on || "workflow_run" in workflow.on) {
			expect(environment(job), name).not.toMatch(/^publish$|'publish'/);
		}
		if (JSON.stringify(job).includes("APP_PRIVATE_KEY"))
			expect(["bot", "publish"], name).toContain(environment(job));
	}
});
