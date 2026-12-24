# [S] GPU hosts run the nightly video-quality job

## Goal

`nixos2` (RTX 2070, Intel UHD 630) and the maintainer's desktop (Intel Arrow
Lake, AMD RX 9070) each host a self-hosted moq-dev/moq runner. Each runner is
labeled by its GPUs and has the device nodes and driver libraries the
encoders need. `nixos` (RTX 3070 Ti) gets its GPU for the merge queue through
[GPU CI](/quest/0.24/gpu-ci.md)'s `public-nvidia` class, which admits only
allowlisted `@refs/heads/main` workflows; its nightly row runs there by
allowlisting the video-quality workflow beside the queue's (dotfiles'
`nixos/modules/ci-nvidia-workflows.nix`), since GPU CI rejected a second,
moq-only runner on `nixos`.

This is host setup outside this repository. Check it with
`gh api orgs/moq-dev/actions/runner-groups/<id>/runners` for the restricted
group, which should list both runners online with their labels, and with
dotfiles' `ci-nvidia-workflows.nix` allowlisting the video-quality workflow.
Delete this quest once both hold; [the hardware rows](/quest/0.24/video-quality-hardware.md)
verify the first nightly run on all three hosts.

## Plan

- Checked 2026-10-28: neither host has a runner registered. `nixos`'s
  existing runner containers (`moq-ci`, `moq-pro`, `quest-land`) have no
  `/dev/nvidia*` or `/dev/dri`.
- These runners take only the scheduled or manually dispatched
  video-quality job from `main`, never `pull_request`. Register them in a
  `moq-dev` runner group restricted to that workflow at `@refs/heads/main`,
  so no other repository workflow can select a GPU host by label, and check
  the event and ref inside the workflow as `.github/workflows/queue-nvidia.yml`
  does. The workflow has
  read-only permissions. The corpus read token lives in a GitHub environment
  whose deployment branch rule allows only `main`, because a dispatched run
  uses the workflow file from whichever branch is chosen, so a job-level `if`
  cannot protect it.
- Follow `nixos`'s sandboxed runner containers where the host allows it,
  binding in only the GPU device nodes and the host driver's libraries.
- The quality job is nightly, so its runners can stay at home.

Decided 2026-12-08 (maintainer, /quest-run): run the GPU rows on self-hosted moq-dev/moq runners, as planned, as an explicit exception to the 2026-11-27 CI policy. Rejected: a scheduled SSH job on each GPU host with no Actions runner; GitHub's NVIDIA GPU runners (billed, no Intel or AMD GPU).
