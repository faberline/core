# Release notes 0.6.3

This page lists the changes from `0.6.2` to `0.6.3`.

## Fixed

- openapi-codegen: the generated TypeScript clients (fetch and axios backends) create a default `Idempotency-Key` for each call of an operation with `x-retry-class: idempotency-key`. One key covers all attempts of the call and the 401 re-send. A key that the caller sets wins (#745, pull request #751).
- openapi-codegen: the generated Python clients create a default `Idempotency-Key` for each call of an operation with `x-retry-class: idempotency-key`. A key that the caller sets wins (#746, pull request #749).
- openapi-codegen: the generated Rust client creates a default `Idempotency-Key` for each call of an operation with `x-retry-class: idempotency-key`. A key that the caller sets wins (#747, pull request #752).
- openapi-codegen: the docs name the default `Idempotency-Key` and the release tag (#748, pull request #754).
- openapi-codegen tests: the test `ts_deadline_cancel::axios_backend_deadline_and_cancel` is stable again. The test waits for the slow server to count each request before it aborts the call (#753).

## Notes for adopters

- tape and lumen read core by tag. A consumer of `v0.6.2` pins `v0.6.3` and regenerates its clients. faberline/lumen#538 waits for this tag.
- A regeneration shows a diff. Each call of an `idempotency-key` operation now sends a default `Idempotency-Key` header: a random UUID in TypeScript and Python, and 32 hex digits in Rust.
- No public item of a core crate is removed or changed.
