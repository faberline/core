# Contributing to raft-core

How to change `crates/raft-core`. What the crate promises lives in
[README.md](README.md); repository-wide rules live in the root
[CONTRIBUTING.md](../../CONTRIBUTING.md).

Verify a change with `cargo test -p raft-core`.

## Pre-vote and the leader lease

- The switch is `RaftNode::set_pre_vote`. It is off by default.
  `RaftHost::spawn` turns it on. `DeterministicHost` leaves it off.
- The rule: a voter refuses a pre-vote, and a real vote that is not a
  leadership transfer, for `ELECTION_TIMEOUT_FLOOR_TICKS` ticks after the
  last leader message. A leader with no peers has no lease.
- Mixed versions: an old node reads a pre-vote as a real vote, so upgrade
  all nodes of a group within one rollout.
