# Migrating @moq/clock

## 0.22

### First release

The released repository contained a private clock example, not this published library.
Use the current clock API directly; intermediate `Manual` method renames do not describe a published upgrade path.
`@moq/net` re-exports this package as `Clock`; its guide's "Durations are `Clock.Duration`" says what replaces `@moq/net` 0.4's `Time.Milli` and the other duration types.
