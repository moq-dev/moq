# MoQ infra

Cloudflare Workers and supporting scripts that back project-owned
infrastructure.

| Worker      | Domain          | Bucket          | What it serves                          |
| ----------- | --------------- | --------------- | --------------------------------------- |
| `infra/apt` | `apt.moq.dev`   | `apt-moq-dev`   | Debian/Ubuntu package repository        |
| `infra/rpm` | `rpm.moq.dev`   | `rpm-moq-dev`   | Fedora/RHEL package repository          |
| `infra/moq-sh` | `moq.sh`     |                 | The `moq` installer script              |
| `infra/mbx` |                 | `mbx-moq-dev` (B2) | Retired Rust build cache; CI uses Kixel Quest's shared one |
| `infra/nix` | `nix.moq.dev`   | `nix-moq-dev`, `nix-ci-moq-dev` (B2) | Nix binary cache   |
| `infra/corpus` | `corpus.moq.dev` | `corpus-moq-dev`, `corpus-private-moq-dev` | Video-quality corpus |
| `infra/go`  | `go.moq.dev`    | `go-moq-dev`    | Go module proxy for `moq.dev/moq-ffi`   |
| `infra/maven` | `maven.moq.dev` | `maven-moq-dev` (B2) | Maven repository for `dev.moq` Kotlin |
|             | `git.moq.dev`   | `pages-moq-dev` (B2) | Nightly report history behind the GitHub Pages site |

Each worker is a standalone bun package with a `wrangler.jsonc` and a
small TypeScript handler. The apt, rpm, and go workers proxy GETs out of the R2
bucket with appropriate `Content-Type` and `Cache-Control` headers for the
file kind, and the nix worker does the same across its two private Backblaze
B2 buckets, signing each read. The
moq.sh worker serves `install.sh` from its bundle at every path, with the
newest `moq-cli` release filled in as the default version.
`infra/mbx` has no Worker: it only holds the retired `mbx-moq-dev` bucket's lifecycle rules. `infra/maven` has none either: Cloudflare proxies its
public B2 bucket, rewriting each path onto the bucket's download URL. `infra/corpus` has none either: R2 serves the open bucket on its custom
domain, and CI reads the private one over S3.

## Deploying a worker

From the repo root:

```bash
just infra apt deploy
just infra rpm deploy
just infra moq-sh deploy
just infra nix deploy
just infra go deploy
```

Each recipe runs `bun install` and `bun wrangler deploy`. The
`custom_domain: true` route entry in the wrangler config auto-provisions
the DNS record on first deploy.

moq.sh also deploys from CI (`.github/workflows/moq-sh.yml`): on a push to
`release` that touches `infra/moq-sh/`, and after every `moq-cli` release.
Its `CLOUDFLARE_API_TOKEN` secret holds account Workers Scripts Write and
Account Settings Read, plus Workers Routes Write on the `moq.sh` zone, which
`wrangler deploy` needs to check the custom domain on every deploy. That can
update the existing worker but not create one, so a new worker's first deploy
runs by hand under a maintainer's `wrangler login`.

## Write credentials

Any branch pushed to this repository runs its own workflows with the
repository's Actions secrets, so a credential that can write or publish lives
in an Environment whose deployment policy admits only protected refs. A job
names the Environment, and a branch that is not on the list fails to start it.

| Environment | Deployable from | Holds |
| --- | --- | --- |
| `bot` | `main`, `release`, `moq-ffi-v*`, `moq-go-v*`, `moq-swift-v*`, `moq-cli-v*`, `moq-relay-v*`, `moq-gst-v*` | The moq-bot key (`APP_CLIENT_ID`, `APP_PRIVATE_KEY`) alone |
| `publish` | `release`, `libmoq-v*`, `moq-cli-v*`, `moq-ffi-v*`, `moq-gst-v*`, `moq-relay-v*` | Registry, signing, and deploy credentials, and the moq-bot key for jobs that also need one of those |
| `alert` | `main` | `DISCORD_WEBHOOK`, for `alert.yml`'s failure posts |
| `cache-write` | `main`, binary release tags | The Nix cache write keys ([below](#bootstrapping-the-nix-cache)) |
| `corpus` | `main` | The private corpus's read key ([below](#bootstrapping-the-video-corpus)) |
| `npm` | `release` | Nothing; npm's trusted publisher names it |
| `pypi` | `main`, `release`, `moq-ffi-v*` | Nothing; PyPI's trusted publisher names it |
| `pub.dev` | `moq-dart-v*`, `moq-ffi-v*` | Nothing; pub.dev's automated publishing names it |
| `github-pages` | `main` | The Pages bucket's write key ([below](#the-pages-report-bucket)) |

`workflow_run`, schedule, and default dispatch jobs run as `main`, so no job
that names `publish` runs that way: a tag's own run calls its publishers as
reusable workflows or dispatches them with `--ref` naming the tag or `release`
(`sh/gh/trigger-repo-publish.sh`). The `workflow_run` publishers that remain
need only the moq-bot key and name `bot`. `publish` admits only `release` and
the release tags.
A job that needs only the moq-bot key, such as Dependabot's, names `bot`; the merge queue's
build holds no secrets, and the queue watcher runs on the maintainer's host, outside Actions. A job that also runs dry on other refs names the Environment
only when it publishes, as in `environment: ${{ github.ref_type == 'tag' &&
'publish' || '' }}`. Read-only secrets stay at the
repository level, unless what they read is private.

A tag policy only helps if the tag itself is protected, so the `release tags`
ruleset ([below](#bootstrapping-the-nix-cache)) also covers `moq-ffi-v*`,
`moq-dart-v*`, `c-v*`, and `cpp-v*`. A `workflow_run` job that checks out the triggering commit
first requires its `head_branch` to be such a tag at that commit, since a
branch can share a release's name.

## Bootstrapping a new package repository

The CI workflows (`.github/workflows/apt-repo.yml`,
`.github/workflows/rpm-repo.yml`) assume the R2 bucket, Cloudflare custom
domain, and signing key already exist. To stand them up the first time:

1. **Create the R2 buckets** in the existing Cloudflare account
   (`dd618f5dbd5da77b8296f1613c301f5c`):

   ```bash
   bun wrangler r2 bucket create apt-moq-dev
   bun wrangler r2 bucket create rpm-moq-dev
   ```

2. **Deploy the workers** so the custom domains come up:

   ```bash
   just infra deploy
   ```

3. **Reuse the project GPG signing key** that's already stored in the
   `SIGNING_KEY` / `SIGNING_PASSWORD` Actions secrets (also used by the
   Kotlin release workflows). The apt/rpm publish scripts
   import the key into an ephemeral keyring and auto-detect the long key
   id, so no separate `KEY_ID` secret is needed.

4. **Upload the public key** to both buckets so users can verify the
   repository signature. The two ecosystems need different encodings of the
   *same* key, so export it twice:

   - **apt** verifies repos with `gpgv`, which reads **binary** keyrings only
     and rejects ASCII armor (`gpgv: invalid packet (ctb=2d)` -> `NO_PUBKEY`).
     Export without `--armor` (or `gpg --dearmor` an armored copy).
   - **rpm**/dnf imports the key via `gpgkey=` and wants the conventional
     **ASCII-armored** form.

   The install docs do a plain `curl | tee` with no client-side dearmor, so the
   bytes we serve have to be usable as-is.

   ```bash
   # apt: binary / dearmored
   gpg --export admin@moq.dev > moq-keyring.gpg
   bun wrangler r2 object put apt-moq-dev/moq-keyring.gpg \
     --file moq-keyring.gpg --remote

   # rpm: ASCII-armored
   gpg --export --armor admin@moq.dev > moq-keyring.asc
   bun wrangler r2 object put rpm-moq-dev/moq-keyring.gpg \
     --file moq-keyring.asc --remote
   ```

5. **Configure GitHub Actions secrets** in the `publish` Environment (see
   [Write credentials](#write-credentials)):

   - `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`: R2 API token with
     object read/write on both buckets.
   - `R2_ACCOUNT_ID`: the Cloudflare account id.
   - `SIGNING_KEY` and `SIGNING_PASSWORD`: already configured for the
     Kotlin release workflows; the apt/rpm publishers reuse them.

After this, every release that publishes a `.deb` or `.rpm` (one of the
`moq-relay-v*`, `moq-cli-v*`, `moq-gst-v*` tags)
triggers `apt-repo.yml` / `rpm-repo.yml`, which downloads the assets,
regenerates the repository metadata, signs it, and uploads the diff.

## The landing gate

PRs land through GitHub's merge queue, one at a time, squashed on `main` and
as merge commits on `release`. Each
`merge_group` build runs `just ci "$BASE"` against the group's base on the
self-hosted `public` runners (labels `self-hosted` and `public`, with their
local caches, `perf`, and `/dev/kvm`), without secrets beyond the read-only job
token (a `release` group's API diff lists release assets with it), and read-only
(`.github/workflows/queue.yml`, which calls main's `queue-build.yml`). The
`public` runner group admits only allowlisted workflows (kixel-ai/dotfiles
`nixos/modules/ci-public-workflows.nix`), this repository's `queue-build.yml`
at `refs/heads/main` among them, so no workflow outside that list, a fork's
included, reaches them. The `main` and `release`
rulesets require the `Merge queue / CI` context, the build's own (which
`queue-pr.yml` reports skipped on PRs), and the merge queue, so only the queue
(or the administrator bypass) lands on either branch. A `release` group runs
`just gate` and `just api-diff` (with `--deny`, except on a cut outside the
`additive` phase) instead of
`just ci "$BASE"`.
kixel-ai/quest's queue watcher, `quest land watch`, runs on the maintainer's
NixOS host (kixel-ai/dotfiles, `nixos/modules/quest-land.nix`) with moq-bot's
key, one daemon per base: it comments on each PR the queue drops, runs the
Codex fixer, and re-enqueues the result.
See [`CONTRIBUTING.md`](../CONTRIBUTING.md#landing-gate) for requesting a landing.

## The Rust build cache

`.github/actions/rust-cache` points hosted jobs at Kixel Quest's shared public
mbx bucket (`mbx-public` in Backblaze B2), namespaced per runner OS and
architecture, through `kixel-ai/quest`'s `setup-mbx` action with `auth: oidc`.
The job trades its GitHub OIDC token at `kixel.quest` for a short-lived key,
so a hosted job grants `id-token: write` and this repository holds no cache
key. Kixel Quest picks the mode: a push or schedule on protected `main` writes,
and every other run reads, including a dispatch on any branch and every
`release` run. A job that must not publish, such as Nightly's Gate, passes
`write: false`. The merge queue's self-hosted build uses its persistent local
store and needs no key.

Nothing here reads the old `mbx-moq-dev` bucket or the `MBX_B2_*` secrets;
[retire-infra-nix](../quest/0.22.0/ci/retire-infra-nix.md) deletes them.

## Rotating the signing key

If the key needs to be rotated, repeat steps 3 through 5 with a new key
(keeping the apt-binary / rpm-armored split). Upload the new keyring under a
versioned filename, e.g. `moq-keyring-2026.gpg`, alongside the existing
`moq-keyring.gpg`, and update the install docs at `doc/setup/install.md` to point
users at the new URL. Existing installations keep validating against the old
key until they re-import.

## Manual regeneration

If a release was missed or the repository state needs to be rebuilt
from scratch, the publish scripts can be invoked locally:

```bash
gh release download moq-relay-v1.2.3 --dir artifacts --pattern '*.deb'
ARTIFACTS_DIR=artifacts \
  R2_ACCESS_KEY_ID=... R2_SECRET_ACCESS_KEY=... R2_ACCOUNT_ID=... \
  SIGNING_KEY="$(cat private.asc)" SIGNING_PASSWORD=... \
  ./infra/apt/publish.sh
```

Or trigger the GitHub Actions workflow manually:

```bash
gh workflow run apt-repo.yml --ref release -f tag=moq-relay-v1.2.3
gh workflow run rpm-repo.yml --ref release -f tag=moq-relay-v1.2.3
```

## Bootstrapping the Nix cache

`nix.moq.dev` serves two buckets as one binary cache. `nix-moq-dev` holds
released packages, pushed by `release-nix.yml` on a release tag, and never
expires. `nix-ci-moq-dev` holds the dev shells `cache-warm.yml` pushes after each
merge to `main` that changes their inputs, for x86 Linux, ARM Linux, and ARM macOS. It publishes the full
build closure from `nix develop --profile`, uploading only missing paths, plus
`moq-libav`, its wasm build, and its downloaded sources, which `bun install`
builds outside the dev shell. Both Linux runners also publish the pinned
`.#swole` benchmark runner for Instructions and Weekly.
An independent x86 Linux job builds and pushes
the `moq-relay`, `moq`, and `moq-boy` closures that Smoke's nix channel and
demo deploys pin by commit (`just gh cache-rev`), which read them without
write keys. They build one derivation per crate (`nix/crates.nix`), and the
crates they link (`.#<package>.deps`) are published first, so a later build
rebuilds only the crates whose source, features, or dependencies changed. The other
platforms have no Smoke nix lane. Runtime warms serialize: the active run
finishes and new pushes replace only the pending run, avoiding duplicate
builds without starving publication or delaying the dev-shell matrix.
Its lifecycle rule (`infra/nix/lifecycle.json`) hides each object 14 days
after its newest upload and deletes it a day later. `nix copy` never re-uploads a path the bucket already has, so a
path many commits reuse keeps its first upload's age. Each job therefore
records the store paths it pushed under `roots/<commit>/`, the runtime job its
dependency crates too, since no runtime closure references them, then copies every
object in that commit's recorded closures that is over a week old onto itself,
restarting its age; it fails if any is already gone. The newest cached
commit, the one Smoke pins, therefore substitutes in full while `main` keeps
merging; older commits' paths still expire. `flake.nix` sets `fallback = true` because
that expiry can remove a path before one that depends on it.

The dev-shell matrix is its own workflow, `cache-warm.yml`: it runs only for a
push that changed its inputs (the `paths` list there) or a dispatch, and keeps
one active and one pending run per runner. The runtime job stays in `cache.yml`
and runs on every push, so a `cache.yml` run's success still means its runtime
closures are published. A push that skips the matrix refreshes no dev-shell
paths, and a refresh restarts only objects already a week old, so after 7 to 14
days without a change to its inputs they expire; the next such push or a
dispatch of Cache warm republishes them.

Both buckets live in Backblaze B2's `us-east-005` region. They are private:
the Worker signs each read (SigV4) with the bucket's read-only key, so nobody
can list them or download from B2 directly, where egress is billed; egress to
Cloudflare is free. B2 keeps a new version on every overwrite, including each
refresh, and counts the CI bucket's 14 days from the newest; both buckets
delete a superseded or expired version a day later.

The Worker logs a read B2 answers with a 5xx or 429, or never answers, and
treats it as inconclusive: the other bucket can still serve the path, and
otherwise the answer is a non-cacheable 503 with `Retry-After`, since Nix
caches a 404 narinfo as missing for an hour whatever `Cache-Control` says.
Nix retries the 503 and, with `fallback = true` (which `flake.nix` sets),
builds from source. A 401 or 403 fails the request only when its S3 code is
`SignatureDoesNotMatch` or `InvalidAccessKeyId`, a rejected key; B2 answers a
reached cap (Caps & Alerts) with `AccessDenied`, so any other refusal is
inconclusive too. Any other answer, such as a key too long, is a plain 404. A
body that fails after it starts streaming resumes with a ranged read whose
answer must carry the first response's ETag and continue at the bytes already
sent (a few times, then the stream errors), since a reset connection makes Nix
disable the whole cache for a minute. The check replaces `If-Match`, which
Cloudflare doesn't forward on a Worker's subrequests, failing its signature.

Nix only trusts paths signed by the key in `flake.nix`, so the signing key is
the trust boundary, not the bucket keys. It lives in the `cache-write`
Environment beside each bucket's B2 write key. Only `main` and the release
tag patterns named in the bootstrap below can deploy there; anything that can reach
the key can sign any path, so a second Environment for releases would only
guard the bucket. Readers need no secret.

All of this runs once, by a maintainer, in this order. All five steps are
done.

1. **Restrict the release tags.** Anyone with write access can push a tag
   today, and `cache-write` admits any commit carrying one. Limit creating,
   moving, and deleting them to moq-bot, the GitHub App release-plz tags
   with, plus the role the `release` branch ruleset already lets bypass:

   ```bash
   gh api -X POST repos/moq-dev/moq/rulesets --input - <<'EOF'
   {
     "name": "release tags",
     "target": "tag",
     "enforcement": "active",
     "conditions": {"ref_name": {"exclude": [], "include": [
       "refs/tags/moq-relay-v*", "refs/tags/moq-cli-v*",
       "refs/tags/libmoq-v*", "refs/tags/moq-gst-v*",
       "refs/tags/moq-ffi-v*", "refs/tags/moq-dart-v*",
       "refs/tags/c-v*", "refs/tags/cpp-v*"
     ]}},
     "rules": [{"type": "creation"}, {"type": "update"}, {"type": "deletion"}],
     "bypass_actors": [
       {"actor_type": "Integration", "actor_id": 1039466, "bypass_mode": "always"},
       {"actor_type": "RepositoryRole", "actor_id": 2, "bypass_mode": "always"}
     ]
   }
   EOF
   ```

2. **Create the buckets** in the B2 console of the `us-east-005` account
   (Buckets -> Create a Bucket): `nix-moq-dev` and `nix-ci-moq-dev`, both
   Private, with Object Lock off. Set their Lifecycle Settings to match
   `infra/nix/lifecycle.json`: "Keep only the last version" for
   `nix-moq-dev`, and one custom rule (empty prefix, hide after 14 days,
   delete a day later) for `nix-ci-moq-dev`. After editing the file,
   apply it with `just infra nix lifecycle <bucket>`, given a short-lived
   Read and Write key for that bucket in `AWS_ACCESS_KEY_ID` and
   `AWS_SECRET_ACCESS_KEY`; delete the key afterward.

3. **Create the `cache-write` Environment**, deployable from `main` and the
   release tags. A protected-branches policy would admit `release` as well, so
   name the branches instead:

   ```bash
   gh api -X PUT repos/moq-dev/moq/environments/cache-write --input - <<'EOF'
   {"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
   EOF
   gh api -X POST repos/moq-dev/moq/environments/cache-write/deployment-branch-policies \
     -f name=main -f type=branch
   for tag in 'moq-relay-v*' 'moq-cli-v*' 'libmoq-v*' 'moq-gst-v*'; do
     gh api -X POST repos/moq-dev/moq/environments/cache-write/deployment-branch-policies \
       -f name="$tag" -f type=tag
   done
   ```

   The merge queue's `gh-readonly-queue/{main,release}/*` builds get no policy:
   they run on the self-hosted runner and never deploy `cache-write`.

4. **Create four application keys** (Application Keys -> Add a New
   Application Key), each allowed one bucket, since the console offers one
   bucket or all of them. Each shows its keyID and applicationKey once; put
   them straight into their secrets, with no other copy. To rotate one,
   create a new key, replace its secrets, check reads or pushes, then delete
   the old key. The
   console's Read and Write keys also carry `writeBuckets`, so a writer could
   change its bucket's settings; only `cache-write` jobs hold them.

   - `nix-release-read` and `nix-ci-read`, **Read Only**, for the Worker.
     Set each pair in one request, since each secret change deploys, and a
     Worker signing with one key's ID and another's secret fails every read:

     ```bash
     cd infra/nix
     # {"B2_RELEASE_ACCESS_KEY_ID": "<keyID>", "B2_RELEASE_SECRET_ACCESS_KEY": "<applicationKey>"}
     bun wrangler secret bulk   # reads the JSON from stdin; again for B2_CI_*
     just infra nix deploy      # nix.moq.dev
     ```

   - `nix-release-write` and `nix-ci-write`, **Read and Write**, for
     `release-nix.yml`, `cache.yml`, and `cache-warm.yml`:

     ```bash
     gh secret set NIX_B2_RELEASE_ACCESS_KEY_ID --env cache-write --repo moq-dev/moq
     gh secret set NIX_B2_RELEASE_SECRET_ACCESS_KEY --env cache-write --repo moq-dev/moq
     gh secret set NIX_B2_CI_ACCESS_KEY_ID --env cache-write --repo moq-dev/moq
     gh secret set NIX_B2_CI_SECRET_ACCESS_KEY --env cache-write --repo moq-dev/moq
     ```

5. **Generate the signing key.** This stores it as `NIX_SIGNING_KEY` in
   `cache-write` without writing it to disk, and prints the public key:

   ```bash
   just infra nix keygen
   ```

   Put the printed `nix.moq.dev-1:...` key in `flake.nix`'s `nixConfig`.

A job missing its secrets fails rather than skip the push. A job naming an
Environment that does not exist yet creates it with no deployment policy, so
if a workflow ran before the Rust bootstrap, check the policy before adding
secrets.

To rotate the key, run `keygen` again and add the new public key next to the
old one in `flake.nix`. Drop the old key once nothing signed with it matters:
never for released ones unless they are re-signed, and for CI paths only after
emptying `nix-ci-moq-dev`, since the refresh keeps the newest cached commit's
paths, with their old signatures, indefinitely. The next Cache push refills it.

## Bootstrapping the Maven repository

`maven.moq.dev` serves `dev.moq:moq-ffi` and `dev.moq:moq` from the public
`maven-moq-dev` bucket in Backblaze B2's `us-east-005` region, in the account
that holds the mbx and Nix buckets. `release-kt-ffi.yml` and `release-kt-lib.yml`
upload to it with `infra/maven/upload.py` (`kt/README.md`, Publishing). A
public bucket answers `https://f005.backblazeb2.com/file/maven-moq-dev/<path>`
to anyone, so the Cloudflare proxy only names it and keeps egress free.

All of this runs once and is done, except where marked.

1. **Create the bucket**, Public, with no lifecycle rules, so B2 keeps every
   version of a file: an overwritten `maven-metadata.xml`, or a file a key hid,
   stays recoverable. (Done 2026-11-28.)

2. **Create its write key** with `listBuckets`, `listFiles`, `readFiles`, and
   `writeFiles` on `maven-moq-dev` alone: it uploads, but cannot delete a
   version or change the bucket. The console offers no such key, so create it
   with `b2_create_key` from a key holding `writeKeys`, and put it straight
   into the `publish` Environment, with no other copy. (Done 2026-11-28, key
   `maven-write`.)

   ```bash
   gh secret set MAVEN_B2_ACCESS_KEY_ID --env publish --repo moq-dev/moq
   gh secret set MAVEN_B2_SECRET_ACCESS_KEY --env publish --repo moq-dev/moq
   ```

   To rotate it, create a new key, replace both secrets, rerun a publish, then
   delete the old key.

3. **Serve it.** Supply a dedicated scoped `CLOUDFLARE_API_TOKEN` holding only
   DNS Write, Zone Transform Rules Write, and Config Settings Write on `moq.dev`:

   ```bash
   just infra maven serve
   curl -sI https://maven.moq.dev/dev/moq/moq-ffi/maven-metadata.xml
   ```

   It proxies a CNAME to `f005.backblazeb2.com`, rewrites each path onto
   `/file/maven-moq-dev`, and sets Full (Strict) TLS for the host, which
   Cloudflare validates against B2's certificate for the CNAME target. To rotate
   the token, create a new scoped token with those three grants, run
   `just infra maven serve` with it, verify the proxied CNAME, rewrite, strict
   TLS rule, and served `maven-metadata.xml`, and only then revoke the previous
   token. (Done 2026-11-29; verified with dedicated scoped grants 2026-12-17.)

## The Pages report bucket

moq's GitHub Pages site (`git.moq.dev`, served by GitHub) is assembled on each
deploy from the public `pages-moq-dev` bucket in Backblaze B2's `us-east-005`
region: `bench/history.json` holds the nightly benchmark history, and
`site/<directory>/` each report writer's latest render
(`sh/gh/pages-bucket.sh`, `sh/gh/pages-publish.sh`). Anyone can read it at
`https://f005.backblazeb2.com/file/pages-moq-dev/<path>`. B2 keeps an
overwritten or deleted file's old version for 30 days, so a bad night's write
is recoverable.

All of this ran once (2026-12-12) and is done:

1. **Create the bucket**, Public, with one lifecycle rule deleting a hidden
   version 30 days after it is superseded:

   ```bash
   nix run nixpkgs#backblaze-b2 -- bucket create \
     --lifecycle-rule '{"fileNamePrefix":"","daysFromHidingToDeleting":30,"daysFromUploadingToHiding":null}' \
     pages-moq-dev allPublic
   ```

2. **Create its write key** `pages-write` with `listBuckets`, `listFiles`,
   `readFiles`, `writeFiles`, and `deleteFiles` on `pages-moq-dev` alone (a
   writer's sync removes files its report no longer writes), from a key holding
   `writeKeys`, and put it straight into the `github-pages` Environment, which
   only `main` deploys from, with no other copy:

   ```bash
   gh secret set PAGES_B2_ACCESS_KEY_ID --env github-pages --repo moq-dev/moq
   gh secret set PAGES_B2_SECRET_ACCESS_KEY --env github-pages --repo moq-dev/moq
   ```

   To rotate it, create a new key, replace both secrets, rerun a Pages writer,
   then delete the old key.

## Bootstrapping the Go module proxy

`go.moq.dev` serves `moq.dev/moq-ffi` in the GOPROXY protocol out of the
`go-moq-dev` bucket, so its static libraries stay out of git. moq.dev's vanity
page (`worker/vanity.ts` in moq-dev/moq.dev) points the go command there with
a `mod` go-import tag, which proxy.golang.org and `GOPROXY=direct` both follow.
A 404 is final: nothing falls back past this proxy.

`release-go-ffi.yml` publishes each `moq-ffi-v*` tag with `just go publish-ffi`
from the `publish` Environment, reusing its `R2_ACCESS_KEY_ID` and
`R2_SECRET_ACCESS_KEY`. The current `mod` tag selects the proxy. sum.golang.org pins
the first hash it sees for each version, so the upload never replaces an
object: a rerun skips identical files and fails on different ones.

All of this runs once, by a maintainer, in this order, with no `moq-ffi`
release in flight between steps 3 and 5.

1. **Create the bucket and deploy the Worker** under your `wrangler login`:

   ```bash
   just infra go create
   just infra go deploy
   curl -fsS https://go.moq.dev/   # prints the proxy's banner
   ```

2. **Let the `publish` Environment's R2 token write the bucket.** If the token
   behind `R2_ACCESS_KEY_ID` is scoped to buckets, add `go-moq-dev` with
   **Object Read & Write** in the dashboard (R2 -> Manage API tokens). Wrangler
   cannot edit R2 tokens.

3. **Backfill and verify** every published version, with that token in the
   environment, from the dev shell with rclone added (`nix shell .#packaging`):

   ```bash
   export R2_ACCESS_KEY_ID=... R2_SECRET_ACCESS_KEY=...
   just infra go backfill
   just infra go verify
   ```

   `backfill` copies every version proxy.golang.org lists, byte for byte as
   `go mod download` checked it against sum.golang.org, and builds any mirror
   tag it lacks with `sh/go/modzip`. `verify` downloads each
   one through `https://go.moq.dev` from a clean module cache, so the go
   command checks it against sum.golang.org again, and fails if any listed
   version is missing.

4. **Cut over moq.dev.** In moq-dev/moq.dev's `worker/vanity.ts`, serve
   `<meta name="go-import" content="moq.dev/moq-ffi mod https://go.moq.dev">`
   for `/moq-ffi` and every path under it (the `/moq-ffi/lib/<goos>_<goarch>`
   modules resolve through the same tag), and drop its `go-source` tag, since
   the generated `moq.go` lives in no repository. Allow an hour for the cached page to expire
   before verifying direct downloads.

5. **Catch up and verify the paths users take**, from a clean module cache:

   ```bash
   just infra go backfill   # any release the mirror took around the cutover
   just infra go verify --proxy direct
   just infra go verify --proxy https://proxy.golang.org
   ```

   `verify` downloads every version go.moq.dev lists, which pins a
   mirror-only tag in sum.golang.org, but fails only for a missing version
   proxy.golang.org lists. Confirm a mirror-only tag, such as v0.4.28, with
   `curl -fsS https://go.moq.dev/moq.dev/moq-ffi/@v/list`. sum.golang.org may
   answer a cached 404 for such a tag for a while after an earlier lookup;
   rerun `verify` later if it does.

6. **Mirror archived.** After [v0.22.3 published through go.moq.dev](https://github.com/moq-dev/moq/actions/runs/48706713441/job/149760862970),
   the maintainer approved archiving [the mirror](https://github.com/moq-dev/moq-go-ffi).
   Existing tags remain readable for users of `github.com/moq-dev/moq-go-ffi`.

## Bootstrapping the video corpus

The nightly video-quality job ([`test/video-quality`](../test/video-quality/README.md))
reads its clips from two buckets.
`corpus-moq-dev` holds open clips and is public at `corpus.moq.dev`.
`corpus-private-moq-dev` holds clips that cannot be redistributed. It has no
custom domain and its r2.dev URL is off, since R2's public access exposes a
whole bucket. The harness's manifest records each object's sha256, so a
replaced clip fails the run. Uploading clips is a maintainer action; the
harness README's "Adding an open clip" has the commands.

The private bucket's read key lives in the `corpus` Environment, deployable
from `main` only. A dispatched run uses the workflow file from the branch it
names, so a job-level `if` cannot keep the key from other branches.

All of this runs once, by a maintainer. All four steps are done.

1. **Create the buckets and the custom domain** under your `wrangler login`:

   ```bash
   just infra corpus create
   ```

2. **Create one R2 API token** in the dashboard (R2 -> Manage API tokens ->
   Create Account API token) with **Object Read only** on
   `corpus-private-moq-dev` only. Wrangler cannot create R2 tokens. It must
   not share write credentials with the caches.

3. **Create the `corpus` Environment**, deployable from `main` only:

   ```bash
   gh api -X PUT repos/moq-dev/moq/environments/corpus --input - <<'EOF'
   {"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
   EOF
   gh api -X POST repos/moq-dev/moq/environments/corpus/deployment-branch-policies \
     -f name=main -f type=branch
   ```

4. **Store the key** in it:

   ```bash
   gh secret set CORPUS_R2_ACCESS_KEY_ID --env corpus --repo moq-dev/moq
   gh secret set CORPUS_R2_SECRET_ACCESS_KEY --env corpus --repo moq-dev/moq
   ```

   The endpoint is `https://dd618f5dbd5da77b8296f1613c301f5c.r2.cloudflarestorage.com`,
   so no account id secret is needed.
