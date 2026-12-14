# [XS] A pending libmoq verdict does not hold a credential presented

## Goal

After `moq_credential_free` returns, a pending `moq_credential_answered`
callback cannot present the freed token on a connection that starts before
the callback runs. Routes and claims still keep credentials they name.

## Plan

The verdict task in `rs/libmoq/src/auth.rs` clones the credential alongside
the free notification. The fixture investigation in
[moq-dev/moq#11291](https://github.com/moq-dev/moq/pull/11291) reproduced
presentation by pausing only that task, freeing the handle, and then
allowing the connection to start. Give the task a read-only wait on the
credential and make handle release remove its owning reference synchronously.
Test free followed by admission with the verdict task held until after
admission.
