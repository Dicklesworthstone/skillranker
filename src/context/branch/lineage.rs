//! Scope-aware event identity and parent-link selection. No filesystem effects.
//!
//! Explicit target qualifiers constrain the leaf even when an event ID is
//! supplied. Ancestors stay in that leaf's agent namespace. A parent first
//! resolves in the child's branch; a unique same-agent ancestor in another
//! branch can establish a fork, but an ambiguous bare parent ID cannot.

use super::{
    ActiveBranch, BranchResolution, BranchResolutionTarget, UnresolvedBranchReason, epoch_name,
};
use crate::context::{EventKind, NormalizedEvent, Role};
use crate::identity::{AgentId, BranchId, EventId, ToolCallId};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

type EventKey<'a> = (Option<&'a AgentId>, Option<&'a BranchId>, &'a EventId);
type AgentEventKey<'a> = (Option<&'a AgentId>, &'a EventId);

struct Index<'a> {
    events: BTreeMap<EventKey<'a>, &'a NormalizedEvent>,
    by_agent: BTreeMap<AgentEventKey<'a>, Vec<EventKey<'a>>>,
    conflicts: BTreeSet<EventKey<'a>>,
    /// Provider response each event is a fragment of, when the source says.
    responses: &'a BTreeMap<EventId, String>,
    /// Compaction boundaries whose logical parent is one of their own
    /// descendants. Claude's partial compaction names the tail of a preserved
    /// segment it rewrites after the boundary, so following that link would
    /// close a cycle (sr-8tlh). The link is severed and the boundary is a root
    /// that claims a parent it does not have.
    severed: BTreeSet<EventKey<'a>>,
}

fn key(event: &NormalizedEvent) -> Option<EventKey<'_>> {
    Some((
        event.agent_id.as_ref(),
        event.branch_id.as_ref(),
        event.event_id.as_ref()?,
    ))
}

fn matches_target(event: &NormalizedEvent, target: &BranchResolutionTarget) -> bool {
    target
        .target_agent_id
        .as_ref()
        .is_none_or(|agent| event.agent_id.as_ref() == Some(agent))
        && target
            .target_branch_id
            .as_ref()
            .is_none_or(|branch| event.branch_id.as_ref() == Some(branch))
}

/// A system message with no tool payload: a harness notice (Claude's
/// informational, turn-duration and away-summary records) or the empty
/// placeholder the Claude overlay keeps for harness-internal records so parent
/// links stay intact. The user's conversation never continues from one.
fn carries_no_conversation(event: &NormalizedEvent) -> bool {
    event.role == Role::System && event.kind == EventKind::Message && event.tool.is_none()
}

/// A tool result whose parent is the invocation it answers, matched by call ID.
fn answers_own_call(result: &NormalizedEvent, call: Option<&NormalizedEvent>) -> bool {
    let Some(call) = call else {
        return false;
    };
    let call_id = |event: &NormalizedEvent| event.tool.as_ref().and_then(|t| t.call_id.clone());
    result.kind == EventKind::ToolResult
        && call.kind == EventKind::ToolInvocation
        && call_id(result).is_some()
        && call_id(result) == call_id(call)
}

/// What the subtree below a tool call of one provider response holds.
enum Batch<'a> {
    /// Only fragments of that response, results answering its calls, and
    /// content-free harness records, with every call answered: the subtree.
    Answered(Vec<EventKey<'a>>),
    /// A later response or another turn: the conversation goes on here.
    Beyond,
    /// A call still waiting for its result, or a result for another call.
    Incomplete,
}

impl<'a> Index<'a> {
    fn new(events: &'a [NormalizedEvent], responses: &'a BTreeMap<EventId, String>) -> Self {
        let mut index = Self {
            events: BTreeMap::new(),
            by_agent: BTreeMap::new(),
            conflicts: BTreeSet::new(),
            responses,
            severed: BTreeSet::new(),
        };
        for event in events {
            let Some(key) = key(event) else {
                continue;
            };
            match index.events.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(event);
                    index.by_agent.entry((key.0, key.2)).or_default().push(key);
                }
                Entry::Occupied(slot) if *slot.get() != event => {
                    index.conflicts.insert(key);
                }
                Entry::Occupied(_) => {} // Identical redelivery, not another definition.
            }
        }
        let severed: BTreeSet<EventKey<'a>> = index
            .events
            .iter()
            .filter(|(_, event)| event.kind == EventKind::Compaction)
            .filter(|&(&boundary, &event)| {
                // Bounded by the event count, so any other cycle cannot spin.
                let mut current = event;
                for _ in 0..index.events.len() {
                    match index.parent(current) {
                        Ok(Some(parent)) if key(parent) == Some(boundary) => return true,
                        Ok(Some(parent)) => current = parent,
                        _ => return false,
                    }
                }
                false
            })
            .map(|(&boundary, _)| boundary)
            .collect();
        index.severed = severed;
        index
    }

    fn parent(
        &self,
        event: &'a NormalizedEvent,
    ) -> Result<Option<&'a NormalizedEvent>, UnresolvedBranchReason> {
        let Some(parent) = event.parent_id.as_ref() else {
            return Ok(None);
        };
        if key(event).is_some_and(|event| self.severed.contains(&event)) {
            return Ok(None);
        }
        if let Some(event) =
            self.events
                .get(&(event.agent_id.as_ref(), event.branch_id.as_ref(), parent))
        {
            return Ok(Some(*event));
        }
        match self.by_agent.get(&(event.agent_id.as_ref(), parent)) {
            None => Ok(None),
            Some(candidates) if candidates.len() == 1 => {
                Ok(self.events.get(&candidates[0]).copied())
            }
            Some(_) => Err(UnresolvedBranchReason::AmbiguousEventIdentity {
                event: parent.clone(),
            }),
        }
    }

    fn select(
        &self,
        events: &'a [NormalizedEvent],
        target: &BranchResolutionTarget,
    ) -> Result<&'a NormalizedEvent, UnresolvedBranchReason> {
        if let Some(id) = target.target_event_id.as_ref() {
            let mut candidates = self.events.values().copied().filter(|event| {
                event.event_id.as_ref() == Some(id) && matches_target(event, target)
            });
            let first =
                candidates
                    .next()
                    .ok_or_else(|| UnresolvedBranchReason::TargetEventNotFound {
                        target: id.clone(),
                    })?;
            if candidates.next().is_some() {
                return Err(UnresolvedBranchReason::AmbiguousEventIdentity { event: id.clone() });
            }
            return Ok(first);
        }

        // Only a resolved parent edge removes a candidate leaf. An unrelated
        // agent referencing the same bare ID must not hide this agent's leaf.
        let mut referenced = BTreeSet::new();
        for event in self.events.values() {
            if let Ok(Some(parent)) = self.parent(event)
                && let Some(key) = key(parent)
            {
                referenced.insert(key);
            }
        }
        let mut first_in_scope = None;
        let mut leaves = Vec::new();
        for (&key, &event) in &self.events {
            if !matches_target(event, target) {
                continue;
            }
            if self.conflicts.contains(&key) {
                return Err(UnresolvedBranchReason::ConflictingEventDefinitions {
                    event: key.2.clone(),
                });
            }
            first_in_scope.get_or_insert(event);
            if !referenced.contains(&key) {
                leaves.push(event);
            }
        }
        match leaves.as_slice() {
            [leaf] => Ok(*leaf),
            [] => {
                if events.len() == 1
                    && events[0].event_id.is_none()
                    && matches_target(&events[0], target)
                {
                    return Ok(&events[0]);
                }
                // Preserve cycle diagnostics for an actual cycle, not for a
                // requested scope that happens to contain no candidate leaf.
                if let Some(event) = first_in_scope {
                    self.trace(event, target)?;
                }
                Err(UnresolvedBranchReason::NoMatchingEvents)
            }
            _ => {
                // Side branches are not where the conversation continues:
                // harness records (a PreToolUse hook's `hook_success`
                // attachment, a parentless informational notice) and a tool
                // result filed beside its own call while that call's message
                // goes on elsewhere. Pruning them is structural, not a
                // file-order guess: two conversation leaves remain a fork.
                let substantive = self.substantive_leaves(target);
                match substantive.as_slice() {
                    [leaf] => Ok(*leaf),
                    [] => Err(Self::forks(&leaves)),
                    _ => self
                        .after_unlinked_compaction(events, &substantive)
                        .ok_or_else(|| Self::forks(&substantive)),
                }
            }
        }
    }

    /// The one leaf continuing the latest unlinked compaction (sr-8tlh).
    /// Claude's partial compaction can name a logical parent it never writes,
    /// so the boundary starts a chain that nothing links to the conversation
    /// it summarized. That conversation's tip is superseded: it precedes the
    /// boundary in the transcript, and the compacted chain is where the
    /// conversation goes on. The harness marks the break explicitly, so this
    /// is not a file-order guess between siblings. The rule applies only to a
    /// boundary that claims a parent which cannot be found. A boundary claiming
    /// no parent at all proves nothing about which conversation it
    /// summarized, and stays a second root. Two leaves descending from the
    /// boundary, or an older leaf written after it, remain a fork.
    fn after_unlinked_compaction(
        &self,
        events: &'a [NormalizedEvent],
        leaves: &[&'a NormalizedEvent],
    ) -> Option<&'a NormalizedEvent> {
        let (position, boundary) = events.iter().enumerate().rev().find(|(_, event)| {
            event.kind == EventKind::Compaction
                && event.parent_id.is_some()
                && matches!(self.parent(event), Ok(None))
        })?;
        let boundary = key(boundary)?;
        let descends = |leaf: &'a NormalizedEvent| {
            let mut current = leaf;
            // Bounded by the event count, so a malformed cycle cannot spin.
            for _ in 0..=events.len() {
                if key(current) == Some(boundary) {
                    return true;
                }
                match self.parent(current) {
                    Ok(Some(parent)) => current = parent,
                    _ => return false,
                }
            }
            false
        };
        let written_before = |leaf: &NormalizedEvent| {
            events[..position]
                .iter()
                .any(|event| std::ptr::eq(event, leaf))
        };
        let mut continuing = leaves.iter().copied().filter(|leaf| descends(leaf));
        let leaf = continuing.next()?;
        if continuing.next().is_some() {
            return None;
        }
        leaves
            .iter()
            .all(|other| std::ptr::eq(*other, leaf) || written_before(other))
            .then_some(leaf)
    }

    fn forks(leaves: &[&NormalizedEvent]) -> UnresolvedBranchReason {
        UnresolvedBranchReason::AmbiguousSiblingForks {
            candidate_leaves: leaves
                .iter()
                .filter_map(|event| event.event_id.clone())
                .collect(),
        }
    }

    /// In-scope leaves left after removing side branches that no conversation
    /// continues from. First, system-message dead ends, repeatedly: a parent
    /// becomes a candidate once all of its children are pruned. Then a tool
    /// result filed beside its own call while that call's message goes on
    /// through another surviving child (Claude's layout for parallel tool
    /// calls and for calls a PreToolUse hook blocked). Last, a subtree of
    /// answered calls from a response that goes on elsewhere (see
    /// [`Self::answered_side_batches`]).
    fn substantive_leaves(&self, target: &BranchResolutionTarget) -> Vec<&'a NormalizedEvent> {
        let mut children: BTreeMap<EventKey<'a>, usize> = BTreeMap::new();
        let mut parent_of: BTreeMap<EventKey<'a>, EventKey<'a>> = BTreeMap::new();
        for event in self.events.values() {
            if let (Some(child), Ok(Some(parent))) = (key(event), self.parent(event))
                && let Some(parent) = key(parent)
            {
                *children.entry(parent).or_default() += 1;
                parent_of.insert(child, parent);
            }
        }
        let is_leaf = |children: &BTreeMap<EventKey<'a>, usize>, key: &EventKey<'a>| {
            children.get(key).is_none_or(|count| *count == 0)
        };
        let mut pruned = BTreeSet::new();
        let prune = |key: EventKey<'a>,
                     children: &mut BTreeMap<EventKey<'a>, usize>,
                     pruned: &mut BTreeSet<EventKey<'a>>| {
            pruned.insert(key);
            let parent = parent_of.get(&key).copied()?;
            let count = children.get_mut(&parent)?;
            *count -= 1;
            (*count == 0).then_some(parent)
        };

        let mut pending: Vec<EventKey<'a>> = self
            .events
            .keys()
            .filter(|key| !children.contains_key(*key))
            .copied()
            .collect();
        while let Some(candidate) = pending.pop() {
            let notice = self
                .events
                .get(&candidate)
                .is_some_and(|event| carries_no_conversation(event));
            if pruned.contains(&candidate) || !is_leaf(&children, &candidate) || !notice {
                continue;
            }
            if let Some(parent) = prune(candidate, &mut children, &mut pruned) {
                pending.push(parent);
            }
        }

        let side_results: Vec<EventKey<'a>> = self
            .events
            .iter()
            .filter(|(key, event)| {
                !pruned.contains(*key)
                    && is_leaf(&children, key)
                    && parent_of.get(*key).is_some_and(|parent| {
                        answers_own_call(event, self.events.get(parent).copied())
                    })
            })
            .map(|(key, _)| *key)
            .collect();
        let mut candidates_under: BTreeMap<EventKey<'a>, usize> = BTreeMap::new();
        for result in &side_results {
            *candidates_under.entry(parent_of[result]).or_default() += 1;
        }
        for result in side_results {
            let call = parent_of[&result];
            let surviving = children.get(&call).copied().unwrap_or(0);
            if surviving > candidates_under[&call] {
                prune(result, &mut children, &mut pruned);
            }
        }
        // A tool result whose call precedes a truncated window (sr-l1nr). A
        // bounded tail read can begin between a response's parallel calls and
        // their results, stranding the side result filed beside its own call
        // without that call to prove it. The conversation never continues from
        // such a fragment, since its newest records are all in the window. An
        // orphan of any other kind is left alone and still counts as a fork.
        for (&key, event) in &self.events {
            if !pruned.contains(&key)
                && is_leaf(&children, &key)
                && event.kind == EventKind::ToolResult
                && event.parent_id.is_some()
                && matches!(self.parent(event), Ok(None))
            {
                pruned.insert(key);
            }
        }

        if !self.responses.is_empty() {
            let mut kids: BTreeMap<EventKey<'a>, Vec<EventKey<'a>>> = BTreeMap::new();
            for (&child, &parent) in &parent_of {
                kids.entry(parent).or_default().push(child);
            }
            // Decided on the whole graph, not on what earlier pruning left, so
            // the outcome does not depend on visiting order.
            let side_batches: Vec<(EventKey<'a>, Vec<EventKey<'a>>)> = kids
                .keys()
                .flat_map(|&fork| {
                    self.answered_side_batches(fork, &kids)
                        .into_iter()
                        .chain(self.answered_carrier_results(fork, &kids))
                })
                .collect();
            for (head, subtree) in side_batches {
                if !pruned.contains(&head) {
                    prune(head, &mut children, &mut pruned);
                }
                pruned.extend(subtree);
            }
        }
        self.events
            .iter()
            .filter(|(key, event)| {
                matches_target(event, target)
                    && !pruned.contains(*key)
                    && children.get(*key).is_none_or(|count| *count == 0)
            })
            .map(|(_, event)| *event)
            .collect()
    }

    /// The source projection annotates an expanded assistant record's empty
    /// physical tail with its provider-response or record-only group. Follow
    /// only that contiguous, same-scope group to find its uniquely named calls.
    /// User turns, results, lifecycle boundaries and foreign responses stop it.
    fn carrier_calls(&self, fork: EventKey<'a>) -> Option<BTreeSet<ToolCallId>> {
        let carrier = self.events.get(&fork).copied()?;
        if !carries_no_conversation(carrier) || !carrier.text.as_str().is_empty() {
            return None;
        }
        let response = self.responses.get(fork.2)?;
        let mut current = Some(carrier);
        let mut calls = BTreeSet::new();
        let mut seen = BTreeSet::new();
        while let Some(event) = current {
            let node = key(event)?;
            if (node.0, node.1) != (fork.0, fork.1) || self.responses.get(node.2) != Some(response)
            {
                break;
            }
            if !seen.insert(node) {
                return None;
            }
            match (event.role, event.kind) {
                (Role::Assistant, EventKind::ToolInvocation) => {
                    let call = event.tool.as_ref()?.call_id.as_ref()?;
                    if !calls.insert(call.clone()) {
                        return None;
                    }
                }
                (Role::Assistant, EventKind::Message) => {}
                _ if carries_no_conversation(event) && event.text.as_str().is_empty() => {}
                _ => break,
            }
            current = self.parent(event).ok()?;
        }
        (!calls.is_empty()).then_some(calls)
    }

    /// A result-only side batch answering calls from a proven physical tail.
    /// It may contain projected result carriers, but never another invocation,
    /// user instruction, assistant continuation, or lifecycle event.
    fn carrier_result_batch(
        &self,
        head: EventKey<'a>,
        fork: EventKey<'a>,
        calls: &BTreeSet<ToolCallId>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> Option<Vec<EventKey<'a>>> {
        let mut batch = vec![head];
        let mut seen = BTreeSet::new();
        let mut answers = BTreeSet::new();
        let mut position = 0;
        while let Some(&node) = batch.get(position) {
            position += 1;
            if (node.0, node.1) != (fork.0, fork.1) || !seen.insert(node) {
                return None;
            }
            let event = self.events.get(&node).copied()?;
            if event.kind == EventKind::ToolResult {
                let call = event.tool.as_ref()?.call_id.as_ref()?;
                if !calls.contains(call) || !answers.insert(call.clone()) {
                    return None;
                }
            } else if !carries_no_conversation(event) || !event.text.as_str().is_empty() {
                return None;
            }
            batch.extend(kids.get(&node).into_iter().flatten().copied());
        }
        (!answers.is_empty()).then_some(batch)
    }

    /// A companion return batch is complete evidence only when another child
    /// really continues the conversation. An unmatched result or another empty
    /// carrier is not such a continuation, and physical recency is irrelevant.
    fn carrier_continues(
        &self,
        head: EventKey<'a>,
        fork: EventKey<'a>,
        calls: &BTreeSet<ToolCallId>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> bool {
        let mut pending = vec![head];
        let mut seen = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if (node.0, node.1) != (fork.0, fork.1) || !seen.insert(node) {
                return false;
            }
            let Some(event) = self.events.get(&node).copied() else {
                return false;
            };
            if event.kind == EventKind::ToolResult {
                if !event
                    .tool
                    .as_ref()
                    .and_then(|tool| tool.call_id.as_ref())
                    .is_some_and(|call| calls.contains(call))
                {
                    return false;
                }
            } else if !carries_no_conversation(event) {
                return true;
            }
            pending.extend(kids.get(&node).into_iter().flatten().copied());
        }
        false
    }

    /// Answers before the next actual conversation/lifecycle boundary. This
    /// includes a continuing child's result prefix, but not results from the
    /// new response or turn it reaches. Distinct siblings cannot both prove
    /// they are the unique answer to one call in the source carrier.
    fn carrier_prefix_answers(
        &self,
        head: EventKey<'a>,
        fork: EventKey<'a>,
        calls: &BTreeSet<ToolCallId>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> Option<BTreeSet<ToolCallId>> {
        let mut pending = vec![head];
        let mut seen = BTreeSet::new();
        let mut answers = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if (node.0, node.1) != (fork.0, fork.1) || !seen.insert(node) {
                return None;
            }
            let event = self.events.get(&node).copied()?;
            if event.kind == EventKind::ToolResult {
                let call = event.tool.as_ref()?.call_id.as_ref()?;
                if !calls.contains(call) || !answers.insert(call.clone()) {
                    return None;
                }
            } else if !carries_no_conversation(event) {
                continue;
            }
            pending.extend(kids.get(&node).into_iter().flatten().copied());
        }
        Some(answers)
    }

    fn answered_carrier_results(
        &self,
        fork: EventKey<'a>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> Vec<(EventKey<'a>, Vec<EventKey<'a>>)> {
        let Some(calls) = self.carrier_calls(fork) else {
            return Vec::new();
        };
        let Some(children) = kids.get(&fork) else {
            return Vec::new();
        };
        if children.len() < 2
            || !children
                .iter()
                .any(|&child| self.carrier_continues(child, fork, &calls, kids))
        {
            return Vec::new();
        }
        let mut answered = BTreeSet::new();
        for &child in children {
            let Some(answers) = self.carrier_prefix_answers(child, fork, &calls, kids) else {
                return Vec::new();
            };
            if !answers.into_iter().all(|call| answered.insert(call)) {
                return Vec::new();
            }
        }
        children
            .iter()
            .filter_map(|&child| {
                self.carrier_result_batch(child, fork, &calls, kids)
                    .map(|batch| (child, batch))
            })
            .collect()
    }

    /// Children of `fork` that head an answered batch of parallel tool calls,
    /// with their subtrees, when the response goes on elsewhere. `fork` must be
    /// a tool call of a known response. A sibling that goes on, either another
    /// fragment of that response or the result answering `fork`'s call, must
    /// reach a later response or turn. When every child is a finished batch,
    /// nothing shows which one continues, so the fork stands.
    fn answered_side_batches(
        &self,
        fork: EventKey<'a>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> Vec<(EventKey<'a>, Vec<EventKey<'a>>)> {
        let (Some(fork_event), Some(response), Some(children)) = (
            self.events.get(&fork),
            self.responses.get(fork.2),
            kids.get(&fork),
        ) else {
            return Vec::new();
        };
        if fork_event.kind != EventKind::ToolInvocation || children.len() < 2 {
            return Vec::new();
        }
        let own_call = fork_event.tool.as_ref().and_then(|t| t.call_id.as_ref());
        let batches: Vec<_> = children
            .iter()
            .map(|&child| (child, self.batch(child, response, own_call, kids)))
            .collect();
        let goes_on = batches.iter().any(|(child, batch)| {
            matches!(batch, Batch::Beyond)
                && self.events.get(child).is_some_and(|event| {
                    self.responses.get(child.2) == Some(response)
                        || answers_own_call(event, Some(fork_event))
                })
        });
        if !goes_on {
            return Vec::new();
        }
        batches
            .into_iter()
            .filter_map(|(child, batch)| match batch {
                Batch::Answered(subtree) => Some((child, subtree)),
                Batch::Beyond | Batch::Incomplete => None,
            })
            .collect()
    }

    /// Classify the subtree at `head` below a tool call of `response`.
    fn batch(
        &self,
        head: EventKey<'a>,
        response: &str,
        own_call: Option<&ToolCallId>,
        kids: &BTreeMap<EventKey<'a>, Vec<EventKey<'a>>>,
    ) -> Batch<'a> {
        let mut subtree = vec![head];
        let mut calls = BTreeSet::new();
        let mut answers = Vec::new();
        let mut next = 0;
        while let Some(&key) = subtree.get(next) {
            next += 1;
            let Some(event) = self.events.get(&key) else {
                return Batch::Incomplete;
            };
            let call_id = event.tool.as_ref().and_then(|t| t.call_id.as_ref());
            match (event.role, event.kind) {
                (Role::Assistant, EventKind::ToolInvocation | EventKind::Message)
                    if self.responses.get(key.2).is_some_and(|r| r == response) =>
                {
                    if event.kind == EventKind::ToolInvocation {
                        let Some(call_id) = call_id else {
                            return Batch::Incomplete;
                        };
                        calls.insert(call_id);
                    }
                }
                (_, EventKind::ToolResult) => {
                    let Some(call_id) = call_id else {
                        return Batch::Incomplete;
                    };
                    answers.push(call_id);
                }
                _ if carries_no_conversation(event) => {}
                _ => return Batch::Beyond,
            }
            subtree.extend(kids.get(&key).into_iter().flatten().copied());
        }
        let answered: BTreeSet<_> = answers.iter().copied().collect();
        let complete = calls.iter().all(|call| answered.contains(call))
            && answers
                .iter()
                .all(|answer| calls.contains(answer) || own_call == Some(*answer));
        if complete {
            Batch::Answered(subtree)
        } else {
            Batch::Incomplete
        }
    }

    /// Retain completed fragments that branch selection proved belong to a
    /// response on the chosen ancestry. The batch classifier rejects user
    /// turns, different responses, unmatched results, and unfinished calls.
    /// These records are ordered after their shared fork and before the
    /// continuation, preserving the selected leaf and its lifecycle epoch.
    fn retain_response_evidence(
        &self,
        branch: &mut ActiveBranch,
        source: &'a [NormalizedEvent],
        cutoff: Option<usize>,
    ) -> Result<(), UnresolvedBranchReason> {
        let mut kids: BTreeMap<EventKey<'a>, Vec<EventKey<'a>>> = BTreeMap::new();
        for event in self.events.values() {
            if let (Some(child), Ok(Some(parent))) = (key(event), self.parent(event))
                && let Some(parent) = key(parent)
            {
                kids.entry(parent).or_default().push(child);
            }
        }
        let selected: BTreeSet<EventKey<'a>> = branch
            .events
            .iter()
            .filter_map(|event| {
                let event_key = key(event)?;
                self.events.get(&event_key).and_then(|source| key(*source))
            })
            .collect();
        let permitted: BTreeSet<EventKey<'a>> = source
            .iter()
            .take(cutoff.map_or(source.len(), |last| last + 1))
            .filter_map(key)
            .collect();
        let mut emitted = selected.clone();
        let mut expanded = Vec::with_capacity(branch.events.len());
        for event in &branch.events {
            expanded.push(event.clone());
            let Some(fork) = key(event)
                .and_then(|id| self.events.get(&id))
                .and_then(|e| key(*e))
            else {
                continue;
            };
            let mut pending = BTreeSet::new();
            for (_, batch) in self
                .answered_side_batches(fork, &kids)
                .into_iter()
                .chain(self.answered_carrier_results(fork, &kids))
            {
                if batch
                    .iter()
                    .all(|id| permitted.contains(id) && !selected.contains(id))
                {
                    pending.extend(batch.into_iter().filter(|id| !emitted.contains(id)));
                }
            }
            if let Some(fork_event) = self.events.get(&fork)
                && fork_event.kind == EventKind::ToolInvocation
            {
                let response = self.responses.get(fork.2).map_or("", String::as_str);
                let call = fork_event
                    .tool
                    .as_ref()
                    .and_then(|tool| tool.call_id.as_ref());
                for child in kids.get(&fork).into_iter().flatten() {
                    if self
                        .events
                        .get(child)
                        .is_some_and(|result| answers_own_call(result, Some(fork_event)))
                        && let Batch::Answered(batch) = self.batch(*child, response, call, &kids)
                    {
                        if batch
                            .iter()
                            .all(|id| permitted.contains(id) && !selected.contains(id))
                        {
                            pending.extend(batch.into_iter().filter(|id| !emitted.contains(id)));
                        }
                    }
                }
            }
            // Source order breaks ties only among already-proven companion
            // records. It never chooses between conversation leaves. Parent
            // edges still take precedence for an out-of-order retained record.
            while !pending.is_empty() {
                let before = pending.len();
                for candidate in source {
                    let Some(candidate_key) = key(candidate) else {
                        continue;
                    };
                    if !pending.contains(&candidate_key) {
                        continue;
                    }
                    let parent_pending = self
                        .parent(candidate)?
                        .and_then(key)
                        .is_some_and(|parent| pending.contains(&parent));
                    if !parent_pending {
                        pending.remove(&candidate_key);
                        if emitted.insert(candidate_key) {
                            expanded.push(candidate.clone());
                        }
                    }
                }
                if pending.len() == before {
                    return Err(UnresolvedBranchReason::CycleDetected {
                        at_event: pending
                            .iter()
                            .next()
                            .expect("pending is nonempty")
                            .2
                            .clone(),
                    });
                }
            }
        }
        branch.events = expanded;
        Ok(())
    }

    fn trace(
        &self,
        leaf: &'a NormalizedEvent,
        target: &BranchResolutionTarget,
    ) -> Result<ActiveBranch, UnresolvedBranchReason> {
        let mut lineage = Vec::new();
        let mut visited = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut current = leaf;
        let mut truncated = false;
        loop {
            if let Some(key) = key(current) {
                if self.conflicts.contains(&key) {
                    return Err(UnresolvedBranchReason::ConflictingEventDefinitions {
                        event: key.2.clone(),
                    });
                }
                if !visited.insert(key) {
                    return Err(UnresolvedBranchReason::CycleDetected {
                        at_event: key.2.clone(),
                    });
                }
                // Public lineage cursors and epochs retain bare event IDs.
                // Do not construct a lineage they cannot represent uniquely.
                if !ids.insert(key.2) {
                    return Err(UnresolvedBranchReason::AmbiguousEventIdentity {
                        event: key.2.clone(),
                    });
                }
            }
            if let (Some(expected), Some(observed)) = (&target.target_branch_id, &current.branch_id)
                && expected != observed
            {
                return Err(UnresolvedBranchReason::ConflictingBranchIdentities {
                    expected: expected.clone(),
                    observed: observed.clone(),
                });
            }
            lineage.push(current.clone());
            if current.parent_id.is_none() {
                break;
            }
            match self.parent(current)? {
                Some(parent) => current = parent,
                None => {
                    truncated = true;
                    break;
                }
            }
        }
        lineage.reverse();
        let compaction_count = lineage
            .iter()
            .filter(|e| e.kind == EventKind::Compaction)
            .count();
        let task_boundary_count = lineage
            .iter()
            .filter(|e| e.kind == EventKind::TaskBoundary)
            .count();
        Ok(ActiveBranch {
            branch_id: target.target_branch_id.clone().or_else(|| {
                lineage
                    .iter()
                    .rev()
                    .find_map(|event| event.branch_id.clone())
            }),
            leaf_event_id: leaf.event_id.clone(),
            events: lineage,
            current_epoch: epoch_name(compaction_count as u64),
            compaction_count,
            task_boundary_count,
            ancestor_chain_truncated: truncated,
        })
    }
}

/// A redelivered hook can name a valid historical event. A different user
/// message must continue that event's lineage to supersede it. Wall-clock and
/// file order do not establish that relationship in a native graph.
pub(crate) fn has_subsequent_user_turn(
    events: &[NormalizedEvent],
    prompt_index: usize,
    has_parent_links: bool,
    responses: &BTreeMap<EventId, String>,
) -> bool {
    let prompt = &events[prompt_index];
    let same_scope = |event: &NormalizedEvent| {
        event.agent_id == prompt.agent_id
            && !matches!((&event.branch_id, &prompt.branch_id), (Some(a), Some(b)) if a != b)
    };
    let user_turn = |event: &NormalizedEvent| {
        event.kind == EventKind::Message && event.role == Role::User && same_scope(event)
    };
    if !has_parent_links {
        return events[prompt_index + 1..].iter().any(user_turn);
    }
    let mut other_turns = events
        .iter()
        .filter(|event| !std::ptr::eq(*event, prompt) && user_turn(event))
        .peekable();
    if other_turns.peek().is_none() {
        return false;
    }
    let index = Index::new(events, responses);
    let mut visited = BTreeSet::new();
    for mut event in other_turns {
        while let Ok(Some(parent)) = index.parent(event) {
            if std::ptr::eq(parent, prompt) {
                return true;
            }
            // Shared ancestry is checked only once, including malformed cycles.
            if !same_scope(parent) || !visited.insert(key(parent)) {
                break;
            }
            event = parent;
        }
    }
    false
}

pub(super) fn resolve(
    events: &[NormalizedEvent],
    target: &BranchResolutionTarget,
    responses: &BTreeMap<EventId, String>,
) -> BranchResolution {
    if events.is_empty() {
        return BranchResolution::Unresolved(UnresolvedBranchReason::EmptyHistory);
    }
    let index = Index::new(events, responses);
    match index
        .select(events, target)
        .and_then(|leaf| index.trace(leaf, target))
    {
        Ok(branch) => BranchResolution::Resolved(branch),
        Err(reason) => BranchResolution::Unresolved(reason),
    }
}

/// The native projection keeps proven answered side batches as evidence while
/// preserving the same uniquely selected ancestry and logical leaf.
pub(super) fn resolve_with_evidence(
    events: &[NormalizedEvent],
    target: &BranchResolutionTarget,
    responses: &BTreeMap<EventId, String>,
) -> BranchResolution {
    if events.is_empty() {
        return BranchResolution::Unresolved(UnresolvedBranchReason::EmptyHistory);
    }
    let index = Index::new(events, responses);
    let result = index.select(events, target).and_then(|leaf| {
        let cutoff = target
            .target_event_id
            .as_ref()
            .and_then(|_| events.iter().position(|event| std::ptr::eq(event, leaf)));
        index.trace(leaf, target).map(|branch| (branch, cutoff))
    });
    match result {
        Ok((mut branch, cutoff)) => {
            if let Err(reason) = index.retain_response_evidence(&mut branch, events, cutoff) {
                return BranchResolution::Unresolved(reason);
            }
            BranchResolution::Resolved(branch)
        }
        Err(reason) => BranchResolution::Unresolved(reason),
    }
}
