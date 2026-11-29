# raft-core: vote messages carry pre_vote and leader_transfer

## What changed

Since `0.6.0`, three public fields of type `bool` exist in `crates/raft-core/src/domain/message.rs`:

- `VoteReq.pre_vote`
- `VoteReq.leader_transfer`
- `VoteResp.pre_vote`

## What to change

A struct literal needs the new fields. A pattern that uses `..` needs no change.

Before:

```rust
let req = VoteReq { term, candidate, last_log_index, last_log_term };
let resp = VoteResp { term, granted };
```

After:

```rust
let req = VoteReq {
    term,
    candidate,
    last_log_index,
    last_log_term,
    pre_vote: false,
    leader_transfer: false,
};
let resp = VoteResp { term, granted, pre_vote: false };
```

## Wire

- A `false` field is not serialized. The JSON of a vote does not change.
- Old JSON without the fields still decodes. Both flags then read as `false`.
- A node of `0.5.x` ignores an unknown field. So a `0.5.x` node would read a pre-vote as a real vote.
- Nothing sends `pre_vote: true` or `leader_transfer: true` in `0.6.0`. Do not run mixed `0.5.x` and `0.6.x` raft nodes once a pre-vote is sent.
