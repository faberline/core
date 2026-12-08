# Release notes 0.6.6

This page lists the changes from `0.6.5` to `0.6.6`.

## Fixed

- raft-runtime: InstallSnapshot to a lagging follower no longer fails. Before, the snapshot send to a lagging follower could fail (core#770, pull request #785). faberline/defer#342 waits for this change.
- raft-runtime: `applied_index` no longer stays one behind `commit_index` after a full group restart (core#784, pull request #786). faberline/tape#315 waits for this change.

## Security

- Yanked crates replaced: `spin` 0.10.0 (pull request #781) and `pin-project-lite` 0.2.17 (pull request #783).

## Tests

- e2e-support: the flake in `call_retries_a_transport_failure_then_succeeds` and `call_panics_after_the_retry_budget` is fixed (pull request #780).

## Notes for adopters

- tape and defer pin core by tag. A consumer of `v0.6.5` pins `v0.6.6`.
- No public item of a core crate is removed or changed.
- The version change touches the nine crates that use the workspace version. `raft-runtime` keeps its own version `0.1.0`.
- The tag `v0.6.6` is made by the owner after approval. Until it exists, the waiting issues stay open.
