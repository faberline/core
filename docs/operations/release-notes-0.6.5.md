# Release notes 0.6.5

This page lists the changes from `0.6.4` to `0.6.5`.

## Fixed

- openapi-codegen: the generated Rust client closes the socket at once when the caller cancels a call or the deadline ends. Before, the socket stayed open until the server closed it (core#763, pull request #764). faberline/lumen#77 waits for this fix.

## Security

- serde_json moves to 1.0.157 or later for RUSTSEC-2026-0649 (pull request #766).

## Notes for adopters

- lumen pins `openapi-codegen` by tag. A consumer of `v0.6.4` pins `v0.6.5` and regenerates its Rust clients. faberline/lumen#77 waits for this tag.
- No public item of a core crate is removed or changed.
- The version change touches the nine crates that use the workspace version. `raft-runtime` keeps its own version `0.1.0`.
