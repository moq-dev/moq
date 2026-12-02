// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
import { expect, test } from "bun:test";
import { YAML } from "bun";

test("OBS builds against this run's C++ archive before either publishes", async () => {
	const build = YAML.parse(await Bun.file(".github/workflows/build-release-cpp.yml").text());
	const wrapper = YAML.parse(await Bun.file(".github/workflows/release-cpp.yml").text());
	const obs = build.jobs["obs-build"];
	expect(obs.needs).toBe("build");
	expect(
		obs.steps.some(
			(step: { with?: { name?: string } }) =>
				step.with?.name === "${{ inputs.artifact-prefix }}moq-cpp-${{ matrix.target }}",
		),
	).toBe(true);
	expect(wrapper.jobs.release.needs).toEqual(["build", "blockers"]);
	expect(wrapper.jobs["obs-release"].needs).toEqual(["build", "release", "blockers"]);
});
