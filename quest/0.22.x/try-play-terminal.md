# [XS] Try and promote terminal video playback over SSH

## Goal

Try `moq play --render terminal --audio off` over SSH in a Kitty-compatible terminal and in `tmux` once [terminal video rendering](/quest/0.22.x/play-terminal.md) lands, verify centering on resize and clean shell restoration on `q`, share a short demo showing both renderers, and remove this quest.

Non-goals: adding new terminal protocols, interactive controls, or changes to `moq play` unless testing uncovers a bug (file a follow-up issue if so).

## Plan

Imported 2026-12-15 from [moq-dev/moq#12028](https://github.com/moq-dev/moq/issues/12028) (user-facing launch follow-up for [moq-dev/moq#11908](https://github.com/moq-dev/moq/pull/11908)).

Run `moq --connect <relay> --broadcast <name> play --render terminal --audio off` against a live broadcast over SSH in a Kitty-compatible terminal and inside `tmux`. Resize the pane to verify the picture stays centered, press `q` to verify clean shell restoration, share a short demo showing both renderers, and delete this quest once done.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): once [terminal video rendering](/quest/0.22.x/play-terminal.md) lands, run `moq --connect <relay> --broadcast <name> play --render terminal --audio off` over SSH in a Kitty-compatible terminal and in `tmux`, verify centering on pane resize and clean shell restoration on `q`, share a short demo showing both renderers, and confirm so this quest can be deleted.

## Required

- [Render video in the terminal in moq play](/quest/0.22.x/play-terminal.md) - ships `--render terminal` (Kitty graphics and half-block renderers)

## Closes

- [#12028](https://github.com/moq-dev/moq/issues/12028)
