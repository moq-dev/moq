// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
// Runner timing and action execution stay in CI. These tests check the cache and corpus setup.
import { expect, test } from "bun:test";

type Step = {
	name?: string;
	id?: string;
	uses?: string;
	run?: string;
	if?: string;
};

test("self-hosted Linux queue jobs inherit the runner's remote mbx cache without B2 credentials", async () => {
	const action = Bun.YAML.parse(await Bun.file(".github/actions/rust-cache/action.yml").text());
	const setups = action.runs.steps.filter((step: Step) => step.uses?.startsWith("jdx/mr-boxington-action@"));
	expect(setups).toHaveLength(2);
	const selfHosted = setups.find((step: Step) => step.id === "mbx-self-hosted");
	const hosted = setups.find((step: Step) => step.id === "mbx-hosted");
	expect(selfHosted.if).toBe("runner.environment == 'self-hosted'");
	expect(hosted.if).toBe("runner.environment != 'self-hosted'");
	const evalExpr = (expr: string) =>
		new Function(
			"runner",
			"inputs",
			`return (${expr
				.replaceAll("inputs.access-key-id", 'inputs["access-key-id"]')
				.replaceAll("inputs.secret-access-key", 'inputs["secret-access-key"]')
				.replace(/^\$\{\{\s*|\s*\}\}$/g, "")});`,
		);
	const selfHostedBackend = evalExpr(selfHosted.with.backend);
	const hostedBackend = evalExpr(hosted.with.backend);
	// GitHub's expression `startsWith`, so the guard evaluates as written.
	const startsWith = (value: string, prefix: string) => value.startsWith(prefix);
	const guard = new Function("runner", "github", "startsWith", `return (${action.runs.steps[0].if});`);
	const queues = [
		"refs/heads/gh-readonly-queue/main/pr-1-0123456789abcdef0123456789abcdef01234567",
		"refs/heads/gh-readonly-queue/release/pr-1-0123456789abcdef0123456789abcdef01234567",
	];
	const refs = [
		"refs/heads/main",
		"refs/heads/release",
		"refs/heads/feature",
		"refs/pull/1/merge",
		...queues,
		"refs/heads/gh-readonly-queue/feature/pr-1-0",
	];
	for (const name of ["Queue", "Land", "Check", "Untrusted"]) {
		for (const event of ["merge_group", "pull_request", "push"]) {
			for (const ref of refs) {
				const github = { workflow: name, event_name: event, ref };
				const trusted = name === "Queue" && event === "merge_group" && queues.includes(ref);
				expect(guard({ environment: "self-hosted" }, github, startsWith)).toBe(!trusted);
				expect(guard({ environment: "github-hosted" }, github, startsWith)).toBe(false);
			}
		}
	}
	// Linux self-hosted runners inherit MBX_REMOTE_* from their ci-slot unit without overrides;
	// non-Linux self-hosted runners (such as Windows) stay on local storage.
	expect(selfHosted.with["remote-url"]).toBeUndefined();
	expect(selfHosted.with["server-url"]).toBeUndefined();
	expect(selfHosted.with.namespace).toBeUndefined();
	expect(selfHostedBackend({ environment: "self-hosted", os: "Linux" }, {})).toBe("remote");
	expect(selfHostedBackend({ environment: "self-hosted", os: "Windows" }, {})).toBe("local");
	expect(selfHostedBackend({ environment: "self-hosted", os: "macOS" }, {})).toBe("local");
	// Hosted runners keep B2 remote caching when credentials are supplied.
	expect(hosted.with["remote-url"]).toBe("s3://mbx-moq-dev");
	expect(hosted.with.namespace).toBe("${{ runner.os }}-${{ runner.arch }}");
	for (const credentials of [
		{ "access-key-id": "key", "secret-access-key": "secret" },
		{ "access-key-id": "", "secret-access-key": "" },
	]) {
		expect(hostedBackend({ environment: "github-hosted", os: "Linux" }, credentials)).toBe(
			credentials["access-key-id"] ? "remote" : "local",
		);
	}
	const dropState = action.runs.steps.find((step: Step) => step.name === "Drop another mbx version's private state");
	expect(dropState.env.VERSION).toBe("${{ steps.mbx-self-hosted.outputs.mbx-version }}");
	for (const name of ["Cache credentials", "Check the cache"]) {
		expect(action.runs.steps.find((step: Step) => step.name === name).if).toStartWith(
			"runner.environment != 'self-hosted'",
		);
	}
	expect(action.runs.steps[0].run).toContain("exit 1");
});

test("nightly fuzzing restores and saves minimized target-specific corpora", async () => {
	const nightly = Bun.YAML.parse(await Bun.file(".github/workflows/nightly.yml").text());
	const steps = nightly.jobs.fuzz.steps;
	const restore = steps.findIndex((step: Step) => step.uses?.startsWith("actions/cache/restore@"));
	const run = steps.findIndex((step: Step) => step.name === "Fuzz");
	const minimize = steps.findIndex((step: Step) => step.name === "Minimize corpus");
	const save = steps.findIndex((step: Step) => step.uses?.startsWith("actions/cache/save@"));
	expect(restore).toBeGreaterThan(0);
	expect(run).toBeGreaterThan(restore);
	expect(minimize).toBeGreaterThan(run);
	expect(save).toBeGreaterThan(minimize);
	// A concrete path: a glob over rs/* restores a renamed crate's directory and breaks the workspace.
	const locate = steps.findIndex((step: Step) => step.id === "corpus");
	expect(locate).toBeGreaterThan(0);
	expect(restore).toBeGreaterThan(locate);
	const cached = steps[restore].with;
	expect(cached.path).toBe("${{ steps.corpus.outputs.path }}");
	expect(cached.key).toContain("${{ matrix.target }}");
	expect(cached.key).toContain("${{ github.run_id }}-${{ github.run_attempt }}");
	expect(cached.key).toStartWith(cached["restore-keys"].trim());
	expect(steps[save].with.path).toBe(cached.path);
	expect(steps[save].with.key).toBe(cached.key);
	// Default success guards preserve the last healthy corpus after a crash or failed minimization.
	expect(steps[minimize].if).toBeUndefined();
	expect(steps[save].if).toBeUndefined();
	expect(steps[minimize].run).toBe("nix develop .#rs --command just rs fuzz --minimize ${{ matrix.target }}");
	expect(steps.find((step: Step) => step.name === "Preserve failure inputs").if).toBe("${{ failure() }}");
});
