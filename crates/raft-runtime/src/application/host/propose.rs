use super::*;
use crate::domain::{ForwardReply, PUBLISH_PATH, READ_INDEX_PATH};
use raft_core::Term;
use tokio::sync::oneshot;

/// The waiter owns this registration, including across cancellation. The applier
/// records the actual term, even when a different entry occupies the same index.
/// It owns its `Arc` so the combiner can create it for the waiter (#738).
pub(crate) struct ProposalIdentity {
    shared: Arc<Shared>,
    index: Index,
    term: Term,
}

impl ProposalIdentity {
    fn committed_or_resident_term(&self, node: &RaftNode) -> Option<Term> {
        self.shared
            .proposal_committed_terms
            .lock()
            .unwrap()
            .get(&(self.index, self.term.get()))
            .copied()
            .flatten()
            .or_else(|| {
                // Only the boundary itself has an exact term after compaction.
                (self.index >= node.snapshot_index())
                    .then(|| node.term_at_index(self.index))
                    .flatten()
            })
    }
}

impl Drop for ProposalIdentity {
    fn drop(&mut self) {
        self.shared
            .proposal_committed_terms
            .lock()
            .unwrap()
            .remove(&(self.index, self.term.get()));
    }
}

/// The combiner's answer to one queued proposal. `Err(None)` means this node
/// was no longer leader, so nothing was appended and the caller may re-route.
pub(crate) type ProposalReply = oneshot::Sender<Result<ProposalIdentity, Option<ProposalOutcome>>>;

/// One proposal that waits for the next group commit (#738).
pub(crate) struct QueuedProposal {
    command: Command,
    permit: Option<AdmissionPermit>,
    reply: ProposalReply,
}

impl Shared {
    /// Append every queued proposal under ONE node-lock hold and persist the
    /// image ONCE (#738). Invariant "durable before shipped": the outbox is
    /// drained only under the node lock (`flush`, `tick`), and this method keeps
    /// the lock from the first `propose` until `persist` returned. So no
    /// `Append` that carries an entry of this batch can leave before the batch
    /// is durable, and the leader counts its own entry toward commit only
    /// inside the same lock hold.
    pub(super) async fn drain_proposal_queue(self: &Arc<Self>) {
        let mut n = self.node.lock().await;
        let batch = std::mem::take(&mut *self.proposal_queue.lock().unwrap());
        let mut admitted: Vec<(ProposalReply, ProposalIdentity)> = Vec::new();
        for queued in batch {
            let QueuedProposal {
                command,
                permit,
                reply,
            } = queued;
            // A cancelled waiter left before the append: dropping `permit` here
            // releases it, as a cancel before the lock always did.
            if reply.is_closed() {
                continue;
            }
            if self.lifecycle_generation.load(Ordering::Acquire) > 0 {
                self.proposal_rejected_before_append
                    .fetch_add(1, Ordering::Relaxed);
                let _ = reply.send(Err(Some(ProposalOutcome::RejectedBeforeAdmission {
                    reason: "raft: proposal admission closed".to_string(),
                })));
                continue;
            }
            if n.resident_log_bytes().saturating_add(command.len()) > self.max_resident_log_bytes {
                let _ = reply.send(Err(Some(ProposalOutcome::RejectedBeforeAdmission {
                    reason: format!(
                        "raft: resident log memory limit reached ({} bytes); retry after snapshot compaction",
                        self.max_resident_log_bytes
                    ),
                })));
                continue;
            }
            let Some(idx) = n.propose(command) else {
                let _ = reply.send(Err(None));
                continue;
            };
            let term = n.current_term();
            self.proposal_committed_terms
                .lock()
                .unwrap()
                .insert((idx, term.get()), None);
            let identity = ProposalIdentity {
                shared: Arc::clone(self),
                index: idx,
                term,
            };
            if let Some(permit) = permit {
                let previous = self
                    .pending_admission
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert((idx, term.get()), permit);
                debug_assert!(previous.is_none(), "Raft index permit was replaced");
            }
            admitted.push((reply, identity));
        }
        if admitted.is_empty() {
            return;
        }
        // The one persist of the batch. On failure no entry is applied; each
        // waiter gets the failure with its own index, and its permit stays
        // host-owned in `pending_admission`.
        match self.persist(&n) {
            Ok(()) => {
                self.apply_ready(&mut n); // sole voter queues its committed apply here
                for (reply, identity) in admitted {
                    let _ = reply.send(Ok(identity));
                }
            }
            Err(failure) => {
                for (reply, identity) in admitted {
                    let index = identity.index;
                    // Drop the registration before the waiter sees the failure.
                    drop(identity);
                    let _ = reply.send(Err(Some(ProposalOutcome::DurabilityFailure {
                        index: Some(index),
                        failure: failure.clone(),
                    })));
                }
            }
        }
    }

    /// Try a leader-side proposal and return its index once the **state machine
    /// applies** it (read-your-write). `None` means this node was no longer
    /// leader when the node lock was acquired, so the caller may safely
    /// re-route the command: it was not appended. Once an index is allocated,
    /// an apply timeout remains an error and must not be retried blindly.
    pub(crate) async fn try_propose_applied(
        self: &Arc<Self>,
        command: Command,
    ) -> Option<ProposalOutcome> {
        if self.lifecycle_generation.load(Ordering::Acquire) > 0 {
            self.proposal_rejected_before_append
                .fetch_add(1, Ordering::Relaxed);
            return Some(ProposalOutcome::RejectedBeforeAdmission {
                reason: "raft: proposal admission closed".to_string(),
            });
        }
        let permit = match self.sm.admit_proposal(&command) {
            Ok(permit) => permit,
            Err(error) => {
                self.proposal_rejected_before_append
                    .fetch_add(1, Ordering::Relaxed);
                return Some(rejected_admission(error));
            }
        };
        // Queue the proposal, then take the node lock through the combiner. The
        // combiner appends and persists the whole queue, and it answers each
        // waiter (#738). Cancelling this future drops `answer`, which marks the
        // entry as dead for the next combiner.
        let (reply, answer) = oneshot::channel();
        self.proposal_queue.lock().unwrap().push(QueuedProposal {
            command,
            permit,
            reply,
        });
        self.drain_proposal_queue().await;
        let identity = match answer.await {
            Ok(Ok(identity)) => identity,
            Ok(Err(outcome)) => return outcome,
            Err(_) => {
                return Some(ProposalOutcome::Ambiguous {
                    index: None,
                    reason: "raft: proposal queue dropped its reply".to_string(),
                })
            }
        };
        let (index, term) = (identity.index, identity.term);
        self.flush().await;

        if let Some(failure) = self.latched_failure.lock().unwrap().clone() {
            return Some(ProposalOutcome::DurabilityFailure {
                index: Some(index),
                failure,
            });
        }
        let mut rx = self.applied_tx.subscribe();
        let deadline = Instant::now() + self.cfg.propose_timeout();
        loop {
            {
                let mut n = self.node.lock().await;
                self.apply_ready(&mut n);
                if let Some(failure) = self.latched_failure.lock().unwrap().clone() {
                    return Some(ProposalOutcome::DurabilityFailure {
                        index: Some(index),
                        failure,
                    });
                }
                let entry_term = identity.committed_or_resident_term(&n);
                if let Some(replacing_term) = entry_term {
                    if replacing_term != term {
                        return Some(ProposalOutcome::Ambiguous {
                            index: Some(index),
                            reason: format!(
                                "raft: proposal at index {index} (term {term}) superseded by entry of term {replacing_term}"
                            ),
                        });
                    }
                }
                if self.completed_applied_index() >= index {
                    if entry_term == Some(term) {
                        return Some(ProposalOutcome::Completed { index });
                    }
                    return Some(ProposalOutcome::Ambiguous {
                        index: Some(index),
                        reason: format!("raft: proposal identity unavailable after compaction at index {index} (term {term})"),
                    });
                }
                if entry_term.is_none() && index > n.last_index() {
                    // A newer leader truncated the entry and no entry took its
                    // place: the proposal is gone, so answer now.
                    return Some(ProposalOutcome::Ambiguous {
                        index: Some(index),
                        reason: format!(
                            "raft: proposal at index {index} (term {term}) truncated: log ends at index {} in term {}",
                            n.last_index(),
                            n.current_term()
                        ),
                    });
                }
            }
            tokio::select! {
                _ = rx.changed() => {}
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            if Instant::now() >= deadline {
                return Some(ProposalOutcome::Ambiguous {
                    index: Some(index),
                    reason: format!("raft: apply timeout at index {index}"),
                });
            }
        }
    }
}

impl RaftHost {
    /// Propose on the leader (locally), else forward to the current leader's
    /// `/raft/publish` over h2c. Returns the assigned index once applied
    /// (read-your-write). Retries within the propose deadline while no leader.
    pub async fn propose(&self, command: Command) -> Result<Index> {
        match self.propose_outcome(command).await {
            ProposalOutcome::Completed { index } => Ok(index),
            ProposalOutcome::RejectedBeforeAdmission { reason } => {
                if let Some(backpressure) = decode_backpressure(&reason) {
                    Err(anyhow::Error::new(backpressure))
                } else {
                    Err(anyhow!(reason))
                }
            }
            ProposalOutcome::Ambiguous { reason, .. } => Err(anyhow!(reason)),
            ProposalOutcome::DurabilityFailure { failure, .. } => Err(anyhow!(failure)),
        }
    }

    /// Propose on the leader (locally), else forward to the current leader's
    /// `/raft/publish` over h2c. Returns a typed [`ProposalOutcome`]
    /// classifying the terminal state of the proposal. Retries within the
    /// propose deadline while no leader.
    pub async fn propose_outcome(&self, command: Command) -> ProposalOutcome {
        let s = &self.shared;
        if s.lifecycle_generation.load(Ordering::Acquire) > 0 {
            s.proposal_rejected_before_routing
                .fetch_add(1, Ordering::Relaxed);
            return ProposalOutcome::RejectedBeforeAdmission {
                reason: "raft: proposal admission closed".to_string(),
            };
        }
        if let Some(err) = s.latched_failure.lock().unwrap().clone() {
            return ProposalOutcome::DurabilityFailure {
                index: None,
                failure: err,
            };
        }
        let deadline = Instant::now() + s.cfg.propose_timeout();
        let mut last_route_error = None;
        loop {
            let route = {
                let n = s.node.lock().await;
                if n.is_leader() {
                    Route::Local
                } else {
                    match s.leader_url(&n).1 {
                        Some(url) => Route::Remote(url),
                        None => Route::Unknown,
                    }
                }
            };
            match route {
                Route::Local => {
                    if let Some(outcome) = s.try_propose_applied(command.clone()).await {
                        return outcome;
                    }
                }
                Route::Remote(url) => match self.forward(&url, &command).await {
                    ProposalOutcome::Completed { index } => {
                        return ProposalOutcome::Completed { index }
                    }
                    ProposalOutcome::Ambiguous {
                        index: Some(seq),
                        reason,
                    } => {
                        return ProposalOutcome::Ambiguous {
                            index: Some(seq),
                            reason,
                        };
                    }
                    outcome @ ProposalOutcome::DurabilityFailure { .. } => return outcome,
                    outcome @ ProposalOutcome::RejectedBeforeAdmission { .. } => return outcome,
                    ProposalOutcome::Ambiguous {
                        index: None,
                        reason,
                    } => {
                        last_route_error = Some(reason);
                    }
                },
                Route::Unknown => {}
            }
            if Instant::now() >= deadline {
                return match last_route_error {
                    Some(error) => ProposalOutcome::Ambiguous {
                        index: None,
                        reason: format!("raft: proposal routing timed out: {error}"),
                    },
                    None => ProposalOutcome::RejectedBeforeAdmission {
                        reason: "raft: no leader elected (cluster not ready)".to_string(),
                    },
                };
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Forward a command to the leader and wait until **this node's** state
    /// machine applies the returned index (read-your-write on a follower).
    ///
    /// # Invariant
    ///
    /// Returning `ProposalOutcome::Completed { index: seq }` relies on:
    /// 1. The leader replying `200` only for its own committed entry (#47),
    ///    ensuring that a superseded or truncated uncommitted entry never yields `200`; and
    /// 2. Raft log matching for the follower's apply, ensuring that the entry applied
    ///    at `seq` on this node matches the leader's committed entry.
    pub(super) async fn forward(&self, leader_url: &str, command: &[u8]) -> ProposalOutcome {
        let seq = match self.shared.peer_client.forward(leader_url, command).await {
            ForwardReply::Accepted { seq } => Index::new(seq),
            ForwardReply::Backpressure {
                reason,
                retry_after_seconds,
            } => {
                return ProposalOutcome::RejectedBeforeAdmission {
                    reason: encode_backpressure(&ProposalBackpressure {
                        reason,
                        retry_after_seconds,
                    }),
                };
            }
            ForwardReply::Rejected { reason } => {
                return ProposalOutcome::RejectedBeforeAdmission { reason };
            }
            ForwardReply::Ambiguous { index, reason } => {
                return ProposalOutcome::Ambiguous {
                    index: index.map(Index::new),
                    reason,
                };
            }
            ForwardReply::Failed { reason } => {
                return ProposalOutcome::Ambiguous {
                    index: None,
                    reason,
                };
            }
        };
        // Wait for our own apply (the leader's commit propagates via AppendEntries).
        let mut rx = self.shared.applied_tx.subscribe();
        let deadline = Instant::now() + self.shared.cfg.propose_timeout();
        while self.shared.completed_applied_index() < seq {
            tokio::select! {
                _ = rx.changed() => {}
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            let latched = self.shared.latched_failure.lock().unwrap().clone();
            if let Some(failure) = latched {
                return ProposalOutcome::DurabilityFailure {
                    index: Some(seq),
                    failure,
                };
            }
            if Instant::now() >= deadline {
                let state = self.follower_state_summary().await;
                return ProposalOutcome::Ambiguous {
                    index: Some(seq),
                    reason: format!("raft: follower apply timeout at index {seq}; {state}"),
                };
            }
        }
        ProposalOutcome::Completed { index: seq }
    }

    /// The node state that a follower apply timeout names, so the next
    /// occurrence shows its own cause (#756).
    async fn follower_state_summary(&self) -> String {
        let applied = self.shared.completed_applied_index();
        let n = self.shared.node.lock().await;
        format!(
            "role={:?} term={} commit_index={} last_index={} snapshot_index={} applied_index={}",
            n.role(),
            n.current_term().get(),
            n.commit_index().get(),
            n.last_index().get(),
            n.snapshot_index().get(),
            applied.get(),
        )
    }

    /// The leader-side write target. The direct router, registry router, and
    /// follower forward client all use this one public path.
    pub const PUBLISH_PATH: &'static str = PUBLISH_PATH;

    /// The leader-side linearizable read-index route (#187 part 2).
    pub const READ_INDEX_PATH: &'static str = READ_INDEX_PATH;
}

pub(super) enum Route {
    Local,
    Remote(String),
    Unknown,
}
