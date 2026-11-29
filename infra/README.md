# MoQ infra

Cloudflare Workers and supporting scripts that back project-owned
infrastructure.

| Worker      | Domain          | Bucket          | What it serves                          |
| ----------- | --------------- | --------------- | --------------------------------------- |
| `infra/apt` | `apt.moq.dev`   | `apt-moq-dev`   | Debian/Ubuntu package repository        |
| `infra/rpm` | `rpm.moq.dev`   | `rpm-moq-dev`   | Fedora/RHEL package repository          |
| `infra/maven` | `maven.moq.dev` | `maven-moq-dev` (B2) | Maven repository for `dev.moq` Kotlin |

Each worker is a standalone bun package with a `wrangler.jsonc` and a
small TypeScript handler that proxies GETs out of the R2 bucket with
appropriate `Content-Type` and `Cache-Control` headers for the file kind.
`infra/maven` has no Worker: Cloudflare proxies its public B2 bucket,
rewriting each path onto the bucket's download URL.

## Deploying a worker

From the repo root:

```bash
just infra apt deploy
just infra rpm deploy
```

Each recipe runs `bun install` and `bun wrangler deploy`. The
`custom_domain: true` route entry in the wrangler config auto-provisions
the DNS record on first deploy.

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
   Maven Central / Kotlin release workflow). The apt/rpm publish scripts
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

5. **Configure GitHub Actions secrets** (Settings -> Secrets and variables
   -> Actions):

   - `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`: R2 API token with
     object read/write on both buckets.
   - `R2_ACCOUNT_ID`: the Cloudflare account id.
   - `SIGNING_KEY` and `SIGNING_PASSWORD`: already configured for the
     Maven Central release workflow; the apt/rpm publishers reuse them.

After this, every release that publishes a `.deb` or `.rpm` (one of the
`moq-relay-v*`, `moq-cli-v*`, `moq-gst-v*` tags)
triggers `apt-repo.yml` / `rpm-repo.yml`, which downloads the assets,
regenerates the repository metadata, signs it, and uploads the diff.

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

3. **Serve it.** With a `CLOUDFLARE_API_TOKEN` that may edit moq.dev's DNS,
   Transform Rules, and Config Rules:

   ```bash
   just infra maven serve
   curl -sI https://maven.moq.dev/dev/moq/moq-ffi/maven-metadata.xml
   ```

   It proxies a CNAME to `f005.backblazeb2.com`, rewrites each path onto
   `/file/maven-moq-dev`, and sets Full (Strict) TLS for the host, which
   Cloudflare validates against B2's certificate for the CNAME target. Kixel's `cloudflare-admin-token` holds these
   permissions on moq.dev. (Done 2026-11-29.)
