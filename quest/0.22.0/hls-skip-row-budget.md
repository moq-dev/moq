# [S] Yield while skipping unavailable recording rows

## Goal

Opening a recording mid-broadcast should reach the first servable row without monopolizing the executor when earlier listed rows are unavailable.

## Plan

[Ordered span review](https://github.com/moq-dev/moq/pull/11695) identified two loops in `segments::Consumer::poll_peek` and `poll_next`. Each can advance through up to 256 listed rows synchronously. Each skipped row starts a separate fetch, so no one span sees all that work.

Exercise a window of unavailable rows followed by fresh media under simulated time. Measure the ready polls across rows and yield cooperatively at the cursor when needed. Preserve the initial skip boundary and the agreement between peek and next.
