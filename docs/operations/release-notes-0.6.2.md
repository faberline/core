# Release notes 0.6.2

This page lists the changes from `0.6.1` to `0.6.2`.

## Fixed

- raft-runtime: under load, a leader could send no heartbeat for 1.1 s, and a follower started term 2. Concurrent proposals now share one durable save (group commit through a proposal queue), so the node lock is held for a short time and the leader keeps its heartbeat under a burst of proposals (#739, faberline/tape#282). The public API of the crate does not change.
- raft-runtime: the test `three_voter_full_group_restart_keeps_history_and_commits_in_the_new_term` now prints the voter states when it fails (#737). The code of the crate does not change in this item.
- openapi-codegen: the generated Rust client aborts a streamed NDJSON request body when a deadline ends or the caller cancels (#736).
- openapi-codegen tests: the dependency check of the generated Rust client pins `futures-util` to 0.3.32, so the generated-client tests build again after crates.io yanked `pin-project-lite` 0.2.17 (#741).

## Notes for adopters

- tape and lumen read core by tag. A consumer of `v0.6.1` pins `v0.6.2` to take the raft fix.
- No public item of a core crate is removed or changed.
