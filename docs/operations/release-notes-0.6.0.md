# Release notes 0.6.0

This page lists the changes from `0.5.0` to `0.6.0`.

## Breaking changes

- raft-core: `VoteReq` has the new public fields `pre_vote` and `leader_transfer`, and `VoteResp` has the new public field `pre_vote` (#706). A struct literal of these types in a downstream crate adds `pre_vote: false, leader_transfer: false` (and `pre_vote: false` for `VoteResp`). The JSON does not change: a `false` field is not written, and old JSON without the fields still decodes. Migration: [raft-core vote flags](../migration/raft-core-vote-flags.md).

## Added

- openapi-codegen: a Managed profile. `generate_with_auth` with a `GenerationAuth` that holds a `ManagedAuth` emits a TypeScript, Python or Rust client that takes a CA path, accepts only `https:` URLs, reads the fixed token path `/var/run/secrets/kubernetes.io/serviceaccount/token` on every request, fails before any transport call when the token or the CA file is missing or empty, and never retries a 401 without the token. Output of a generation without Managed auth, and of `FileBearerAuth`, does not change (#263).
- faberline/lumen#109 uses the Managed profile after the next core tag.
- openapi-codegen: the generated TypeScript, Python and Rust clients read `Retry-After` (seconds or HTTP date), use a capped exponential backoff with jitter, stop at the caller's deadline and on cancel, and take an injectable clock (#688). Without a policy value the defaults are 3 attempts, base delay 100 ms, cap 5 s, jitter 0.2, `Retry-After` honored. The default delay is now exponential; before it was linear (100 ms times the attempt). Nothing new is retried: the statuses and classes are the same as before (the Rust client still does not retry a 500), and this policy adds no retry for a 401. A Rust caller that builds `RetryPolicy` with a struct literal adds `..RetryPolicy::default()`. The output of the three clients changes, so a regeneration shows a diff.
- openapi-codegen: the generated TypeScript, Python and Rust clients with a token source (file-bearer extension or Managed profile) send a request one more time after a 401, with a fresh token, for a safe-read operation and for an idempotency-key operation that carries a non-empty Idempotency-Key (#689). The re-send does not sleep and stays inside the caller's deadline; a second 401 is returned. A client without a token source, a fixed Authorization header, or a non-retryable or unclassified operation is not changed. The output of a generation with a token source changes, so a regeneration shows a diff; a generation without auth does not change.
