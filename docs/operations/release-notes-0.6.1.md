# Release notes 0.6.1

This page lists the changes from `0.6.0` to `0.6.1`.

## Fixed

- storage-durable: a data root that another user owns, with a group that can write (fsGroup, mode 2775), opens without a change of its mode. The root still keeps its contents private. A Pod with `fsGroup` no longer crashes in a loop at start (#723).
- openapi-codegen: the generated Python H2C client sends `RST_STREAM` when a deadline ends or the caller cancels, so the server stops the stream (#721).
- openapi-codegen: the generated Rust client aborts the request in flight and closes the connection when a deadline ends or the caller cancels (#722, #728). The client owns a `ClientResponse` type; the public method signatures and `ClientError` do not change.

## Notes for adopters

- A regeneration of a Rust client shows a diff. The generated Rust target now lists `tokio` as a dependency. A consumer of `v0.6.0` pins `v0.6.1` and regenerates.
- No public item of a core crate is removed or changed. `openapi-codegen` adds the public function `emit_for_target`.
