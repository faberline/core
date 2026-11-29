/// Why a node started its last election.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElectionReason {
    /// The election timer ran out on a voter.
    Timeout,
    /// A leader sent `TimeoutNow` during a leadership transfer.
    TimeoutNow,
}

impl ElectionReason {
    /// The fixed text that the election log line writes for this reason.
    pub fn as_str(self) -> &'static str {
        match self {
            ElectionReason::Timeout => "election timeout",
            ElectionReason::TimeoutNow => "timeout-now",
        }
    }
}
