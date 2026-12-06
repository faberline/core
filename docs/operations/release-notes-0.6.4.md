# Release notes 0.6.4

This page lists the changes from `0.6.3` to `0.6.4`.

## Fixed

- raft-runtime and raft-core: a write that a follower forwards to a new leader after a leader change no longer fails with `raft: follower apply timeout at index N` for more than the write timeout. The follower now sees its own applied index reach the returned index (core#756, pull request #758). faberline/defer#335 (the e2e test `operator_recovery`) waits for this fix.

## Notes for adopters

- defer pins `raft-runtime` by tag. A consumer of `v0.6.3` pins `v0.6.4`. faberline/defer#335 waits for this tag.
- No public item of a core crate is removed or changed.
- The version change touches the nine crates that use the workspace version. `raft-runtime` keeps its own version `0.1.0`.
