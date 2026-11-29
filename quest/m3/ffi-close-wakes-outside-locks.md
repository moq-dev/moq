# [S] A broadcast close wakes readers only after it releases its lock

## Goal

`MoqBroadcastProducer::close` ends its children's tracks without holding the broadcast's state lock while their readers wake, so a host that resumes a reader inline (Kotlin's `Dispatchers.Unconfined`) and calls back into the broadcast cannot deadlock the close.

## Plan

Found in review of moq-dev/moq#9920, which moved the video producer's own track abort outside its phase lock.

- `MoqBroadcastProducer::close` (`rs/moq-ffi/src/producer.rs`) holds `state` through `Children::close`, whose child aborts wake track readers. UniFFI resumes a foreign continuation on the waking thread, and only wakes raised inside the root's poll are moved off it (`Dispatch` in `rs/moq-ffi/src/ffi.rs`).
- Recommended: take what close needs under the lock, mark the broadcast closed, and run the children's aborts and the broadcast close after releasing it, keeping "a concurrent close returns only once it is done" by having later closes wait on a completion rather than on the lock. A close reentered from a reader the outer close woke inline must not wait on that completion, which needs the reader to return first: it returns at once, since the outer close is already ending everything. Alternatively route every host waker through `Dispatch` whenever a moq-ffi lock is held, which avoids the reentrant case.
- A test resumes a reader inline from the abort's wake and calls back into the broadcast, including `close()`.
