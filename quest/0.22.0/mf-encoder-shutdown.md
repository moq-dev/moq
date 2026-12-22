# [S] Shut down the Media Foundation encoder before releasing it

## Goal

Every encoder transform `moq-video` activates through Media Foundation is shut
down exactly once before its last reference is released, including when `open`
fails partway. The PR records thread and handle counts over repeated open and
drop, before and after.

Non-goals: claiming to fix the
[in-process test crash](/quest/0.22.0/windows-video-in-process.md), and the
paths that enumerate synchronous transforms (the video decoder and
`moq-audio`).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ fix the encoder's broken
contract alone (rejected: covering the synchronous transforms too).

`enumerate_encoder` drops its `IMFActivate` right after `ActivateObject`
(`rs/moq-video/src/encode/backend/mediafoundation.rs:1138`), and
`MediaFoundation` has no `Drop`. Microsoft makes the caller
[shut down what it activates](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfactivate-activateobject),
and an [asynchronous MFT](https://learn.microsoft.com/en-us/windows/win32/medfound/asynchronous-mfts)
must implement `IMFShutdown`, which stops its event queue.

- Return an owning guard from `enumerate_encoder` that shuts the transform down
  in `Drop`. Every later `?` in `open` is then covered, and a second shutdown
  can't be written.
- The guard must drop before `_com`, the `ComGuard` that ends Media Foundation,
  and on the thread that owns the encoder. Struct fields drop in declaration
  order; `open`'s locals drop in reverse.
- `Drop` can't return an error, so log a failed shutdown.

On a hardware encoder, open and drop encoders many times in one process and
record the process's thread and handle counts, including runs where `open` fails
after activation. Nobody has measured whether they grow today, so report the
numbers without setting a limit. If the crash quest has gained a stack by then,
compare it.

Public API: none. Wire: none.

## Hosts

- windows - Media Foundation and a hardware encoder

## Closes

- [#12868](https://github.com/moq-dev/moq/issues/12868)

## Related

- [Fix the Windows video library crash when tests share a process](/quest/0.22.0/windows-video-in-process.md) - names this missing shutdown, with no proven link to the crash
