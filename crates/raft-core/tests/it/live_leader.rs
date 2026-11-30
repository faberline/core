//! A live leader keeps its office when one follower hears nothing.
use std::collections::{HashMap, HashSet};

use raft_core::{auto_membership, NodeId, RaftNode, Role, Term};

struct Bus {
    nodes: HashMap<NodeId, RaftNode>,
    dropped_links: HashSet<(NodeId, NodeId)>,
}

impl Bus {
    fn new(n: u64, pre_vote: bool) -> Bus {
        let m = auto_membership(n);
        let nodes = (0..n)
            .map(NodeId::new)
            .map(|id| {
                let mut node = RaftNode::new(id, &m);
                node.set_leader_noop(true);
                node.set_pre_vote(pre_vote);
                (id, node)
            })
            .collect();
        Bus {
            nodes,
            dropped_links: HashSet::new(),
        }
    }
    fn pump(&mut self) {
        for _ in 0..10_000 {
            let mut msgs = Vec::new();
            for (id, node) in self.nodes.iter_mut() {
                for o in node.take_outgoing() {
                    msgs.push((*id, o));
                }
            }
            if msgs.is_empty() {
                return;
            }
            for (from, o) in msgs {
                if self.dropped_links.contains(&(from, o.to)) {
                    continue;
                }
                if let Some(n) = self.nodes.get_mut(&o.to) {
                    n.handle(from, o.msg);
                }
            }
        }
        panic!("pump did not converge");
    }
    fn tick_all(&mut self) {
        let mut ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        ids.sort();
        for id in ids {
            self.nodes.get_mut(&id).unwrap().tick();
        }
        self.pump();
    }
    fn leader(&self) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|(_, n)| n.is_leader())
            .map(|(id, _)| *id)
    }
    fn elect(&mut self) -> NodeId {
        for _ in 0..200 {
            self.tick_all();
            if let Some(l) = self.leader() {
                return l;
            }
        }
        panic!("no leader");
    }
    fn terms(&self) -> Vec<(NodeId, Term)> {
        let mut v: Vec<_> = self
            .nodes
            .iter()
            .map(|(i, n)| (*i, n.current_term()))
            .collect();
        v.sort();
        v
    }
}

fn slow_follower_scenario(pre_vote: bool) -> (Bus, NodeId, NodeId, Vec<(NodeId, Term)>) {
    let mut bus = Bus::new(3, pre_vote);
    let leader = bus.elect();
    for i in 0..20u8 {
        bus.nodes
            .get_mut(&leader)
            .unwrap()
            .propose(vec![i])
            .expect("leader accepts");
        bus.pump();
    }
    let x = *bus.nodes.keys().filter(|id| **id != leader).min().unwrap();
    bus.dropped_links.insert((leader, x));
    let before = bus.terms();
    for _ in 0..300 {
        bus.tick_all();
    }
    (bus, leader, x, before)
}

#[test]
fn slow_follower_does_not_depose_a_live_leader() {
    let (bus, leader, x, before) = slow_follower_scenario(true);
    assert_eq!(bus.terms(), before);
    assert_eq!(bus.leader(), Some(leader));
    assert_eq!(bus.nodes[&leader].role(), Role::Leader);
    assert_eq!(bus.nodes[&x].role(), Role::Follower);
}

#[test]
fn without_pre_vote_the_slow_follower_deposes_the_leader() {
    let (bus, _, _, before) = slow_follower_scenario(false);
    assert_ne!(bus.terms(), before);
}

#[test]
fn healed_follower_follows_the_leader() {
    let (mut bus, leader, x, _) = slow_follower_scenario(true);
    bus.dropped_links.clear();
    for _ in 0..20 {
        bus.tick_all();
    }
    assert_eq!(
        bus.nodes[&x].current_term(),
        bus.nodes[&leader].current_term()
    );
    assert_eq!(bus.nodes[&x].leader(), Some(leader));
}

#[test]
fn dead_leader_is_replaced() {
    let mut bus = Bus::new(3, true);
    let leader = bus.elect();
    let old_term = bus.nodes[&leader].current_term();
    let others: Vec<NodeId> = bus.nodes.keys().copied().filter(|i| *i != leader).collect();
    for o in &others {
        bus.dropped_links.insert((leader, *o));
        bus.dropped_links.insert((*o, leader));
    }
    for _ in 0..300 {
        bus.tick_all();
    }
    let new_leader = others
        .iter()
        .copied()
        .find(|i| bus.nodes[i].is_leader())
        .expect("replaced");
    assert!(bus.nodes[&new_leader].current_term() > old_term);
}

#[test]
fn sole_voter_elects_itself() {
    let mut bus = Bus::new(1, true);
    for _ in 0..60 {
        bus.tick_all();
    }
    assert_eq!(bus.leader(), Some(NodeId::new(0)));
}
