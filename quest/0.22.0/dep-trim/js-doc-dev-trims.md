# [S] Drop vitepress-plugin-llms, concurrently, open, tsx, and stale JS overrides

## Goal

Remove 99 exclusive npm packages (12.5% of `bun.lock`) and two dead overrides:
- Replace `vitepress-plugin-llms` (71 exclusive packages) in `doc/` with a small
  `buildEnd` script in `doc/.vitepress/` producing equivalent `llms.txt`,
  `llms-full.txt`, and per-page `.md` twins.
- Replace `concurrently` (14 exclusive packages) in root `package.json` with a
  small Bun process runner script for `demo/justfile`.
- Replace `open` (13 exclusive packages) in `demo/web/open-tabs.ts` with a 5-line
  platform `spawn` (`open` / `xdg-open` / `cmd /c start`).
- Remove `tsx` from `test/interop/clients/js-native` (and `test/interop/*.sh` /
  `rs` test callers) by running erasable `.ts` directly on the flake's `nodejs_24`
  native type stripping (`node file.ts`).
- Delete obsolete `undici@7` and `ws@8` entries from root `package.json` `overrides`.

Non-goals: upgrading VitePress or changing `llms.txt` / `llms-full.txt` URLs or
content structure.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ remove all five
items together, including replacing `vitepress-plugin-llms` with a local `buildEnd`
generator (rejected: keeping `vitepress-plugin-llms`).

Implementation:

1. **`vitepress-plugin-llms` (`doc/`)**:
   - Inspect current `doc/.vitepress/dist/{llms.txt,llms-full.txt}` and `.md` twins
     before removal as a golden reference.
   - Implement a ~60-line `doc/.vitepress/llms.ts` module invoked from `buildEnd` in
     `doc/.vitepress/config.ts` (before `copyFileSync(llms.txt, index.md)`): walk
     published Markdown pages (honoring `srcExclude` and ignoring `public/**`),
     strip VitePress frontmatter/custom containers cleanly, emit per-page `.md`
     twins in `outDir`, write `llms.txt` (with `https://doc.moq.dev` links), and
     write `llms-full.txt` excluding `lib/js/api/**`.
   - Remove `vitepress-plugin-llms` from `doc/package.json:20` and add a unit test
     under `doc/.vitepress/` asserting `llms.txt`, `llms-full.txt` (excluding API
     signatures), and `.md` twin output.
2. **`concurrently` (root `package.json:15`)**:
   - Add a ~30-line Bun helper script (e.g. `sh/run-parallel.ts`) supporting named
     colored prefixes and `--kill-others` (SIGINT/SIGTERM cleanup of all child
     process groups), update the 3 invocations in `demo/justfile:23,111,488` (and
     `demo/relay-free/justfile:5` if still present), and delete `concurrently` from
     root `package.json`.
3. **`open` (`demo/web/package.json:33`, `demo/web/open-tabs.ts:1-31`)**:
   - Replace `import open from "open"` with a 5-line `child_process.spawn` helper
     (`darwin` → `open`, `win32` → `cmd /c start ""`, else `xdg-open`, detached &
     unref'd, ignoring spawn errors) and delete `open` from `demo/web/package.json`.
4. **`tsx` (`test/interop/clients/js-native`)**:
   - Fix the one extensionless local import in
     `test/interop/clients/js-native/subscribe.ts:35` (`"./finish"` → `"./finish.ts"`;
     all other local imports and `js/net/src/` imports already use explicit `.ts`).
   - Drop `--import tsx` from every caller: `test/interop/interop.sh`,
     `test/interop/compat.sh`, `test/interop/compat/boundary.sh`,
     `test/ietf-conformance/run.sh:120` (which runs `ranges.ts` on Node),
     `test/interop/clients/rust/{control,goaway}.rs`, and the doc comments in
     `test/interop/README.md:172` and
     `test/interop/clients/js-native/{subscribe,hls,catalog}.ts` (also update
     `test/smoke/smoke.sh:893`, `test/smoke/clients/js-native/subscribe.ts:9`, and
     `test/smoke/clients/js-native/package.json:12` once verified on Node 24).
     Remove `tsx` from `test/interop/clients/js-native/package.json:17`.
5. **Stale overrides (`package.json:24,26`)**:
   - Remove `"undici@7": "^7.30.1"` and `"ws@8": "^8.23.0"` from root `package.json`,
     regenerate `bun.lock` (`bun install`), and run `bash sh/js/audit.sh` to confirm
     zero advisories regress.
6. Verify with `just doc build`, `just doc test`, `just js check`,
   `just test interop` (Node native client), `just test ietf-conformance --fetch`,
   and `just ci`.

Public API: none. Wire: none.
