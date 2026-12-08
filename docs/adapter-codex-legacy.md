# Codex rollout JSONL transcript input

`--harness codex --transcript ROLLOUT.jsonl` selects a Codex legacy or paginated
rollout. A paginated same-thread revert also requires its predecessor files.
Ranking and observation require an
explicit file-backed roster and the independently selected workspace. This is
the manual input contract `rollout-jsonl-4` on Unix platforms.

## Configure and supply the roster

Add the skill roots actually used by the target session to the workspace's
existing `.sr/config.toml`, preserving its other settings:

```toml
[roster]
roots = ["skills"]
```

This authorizes the direct layout `skills/<invocation>/SKILL.md`. A path mentioned
only inside a transcript does not grant filesystem access. Prepare the
file-backed manifest from those roots:

```bash
sr roster --export-manifest codex-roster.json --harness codex
```

Review the manifest and retain only the skills visible to that Codex session.
The exporter reads only configured roots. Repeat `--include-skill NAME` to select
exact invocations from those roots. Ranking and observation independently check
the file-backed manifest when they use it. The reviewed manifest declares which
skills the session can see.

Run from the workspace named by the rollout's session metadata:

```bash
sr rank --harness codex --transcript rollout.jsonl \
  --roster codex-roster.json --dry-run --json

# With the configured provider credential and network consent:
sr rank --harness codex --transcript rollout.jsonl \
  --roster codex-roster.json --allow-network --json

sr ledger init
sr observe --harness codex --transcript rollout.jsonl \
  --roster codex-roster.json --json
```

A foreign manifest harness, a path outside the configured roots, or a transcript
workspace mismatch is refused. Observation requires an initialized ledger and
does not contact a provider.

## Pinned source contract

The reader was independently implemented from
[openai/codex revision f7184ab](https://github.com/openai/codex/tree/f7184ab8493eee998df5920d8f27d4c204e04536).
The implementation and synthetic fixtures do not copy upstream implementation
or fixture text.

| Primary source at the pinned revision | Contract inspected |
| --- | --- |
| [protocol/src/protocol.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/protocol.rs) | Session metadata, history modes, inherited/external history, durable event shapes |
| [history/src/rollout_payload.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/history/src/rollout_payload.rs) | Persisted rollout envelopes and payloads |
| [rollout/src/policy.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/rollout/src/policy.rs) | Canonical legacy events, paginated item completions, and durable tool persistence |
| [protocol/src/models.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/models.rs) and [items.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/items.rs) | Response items, content blocks, tool calls, and serialized outputs |
| [protocol/src/user_input.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/user_input.rs) | Canonical typed skill selections with a name and exact `SKILL.md` path; distinct connector/plugin mentions |
| [core/src/context_manager/history.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/core/src/context_manager/history.rs) and [session/rollout_reconstruction.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/core/src/session/rollout_reconstruction.rs) | Effective history and compaction reconstruction |
| [rollback.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/thread-store/src/local/rollout_migration/rollback.rs) and [rollback_plan.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/thread-store/src/local/rollout_migration/rollback_plan.rs) | User-turn rollback boundaries and paired legacy representations |
| [thread_history_projection.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/app-server-protocol/src/protocol/thread_history_projection.rs) | Canonical paginated turn and item projection |
| [thread_history.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/thread-store/src/local/thread_history.rs) | Turn/item ownership, stable ordering, and defensive item snapshot upserts |
| [mcp_tool_call.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/core/src/mcp_tool_call.rs) | Event output truncation and the separate model-facing MCP result path |

This provenance identifies a bounded manual file format. Installed-harness
qualification, automatic hooks, discovery, and live inventory visibility require
separate support records.

## User authority and effective history

The first complete line must be `session_meta` with a bounded native session ID
and an absolute `cwd` matching the independently selected workspace. Explicit
`history_mode` must be `legacy` or `paginated`; an absent mode selects the legacy
shape. Explicit root sources are limited to `cli`, `vscode`, `exec`, and `mcp`;
an explicit `thread_source` must be `user`.

In legacy histories, canonical `event_msg.user_message` events supply submitted
user instructions. In paginated histories, the canonical `UserMessage` item in
`event_msg.item_completed` supplies them, with exact session/thread, turn, and
item ownership. A late completion for an older turn cannot replace the newest
surviving actual user request.

Raw model-facing `response_item` user, system, and developer messages can contain
environment context or other injected material, so they never become the current
request. Repeated equal user text remains distinct source evidence. Thinking,
encrypted reasoning, media payloads, and earlier non-user SkillRanker advice are
omitted by the normal context filters. User attachments are marked essential;
this text-only reader cannot establish that the missing attachment is immaterial.

Legacy source event IDs bind the native session, absolute byte position, and
original record digest. Paginated logical item IDs bind the session, native turn,
and item identity. Defensive snapshots retain the item's first position and may
upgrade a running tool to a consistent terminal result. Changed user text, tool
identity/arguments, or contradictory terminal outcomes under the same item key
are refused. A separate source marker makes appended late completions visible
to ranking identity even when their logical item belongs to an older turn.

Ordinary appends preserve existing event IDs. Native session storage includes
workspace, adapter, contract version, and source session. Earlier-version rows remain
historical; the version-4 reader uses its own observation and session namespace.
Ranking additionally binds the current user, selected leaf, derived branch, and
context epoch. Codex identities cannot collide with Claude or normalized imports.

### Execution turns and continued tasks

Codex's `TurnStarted` event uses the legacy wire name `task_started`, with
`turn_started` as an alias. Both mark an execution turn. The legacy reader
normalizes them as `turn_boundary`, which preserves the preceding user objective
for a follow-up such as "continue" after a completed turn. Standard and minimal
provider context retain that objective as the essential task anchor, and active
explicit skill requirements still resolve locally.

Execution boundaries continue to divide native load-attribution and recent-error
windows. A later turn cannot credit a previous emission or borrow its completion
clock. An independent workflow boundary remains `task_boundary` and stops task
anchor recovery. A turn start without an earlier substantive user instruction
does not invent one. Paginated histories retain their existing canonical
turn/item ownership and continuation behavior.

### Legacy rollback

A supported `thread_rolled_back` record removes the abandoned canonical user
turns before normalization. Adjacent raw user mirrors are removed with their
canonical turn. The latest surviving canonical user becomes the current request;
discarded instructions and tool output are unavailable to ranking.

A rollback changes the conservative adapter-derived branch scope and resets
tool-call identity. An older receipt cannot prove a later reused call, and a
later receipt cannot upgrade a retained call from before the reset. Re-observing
the resulting branch can retain evidence under its new scope; this does not
claim that a native tool executed twice.

Rollback across compaction checkpoints, causal `user_input_order` mutations,
and unmatched raw user boundaries require history the reader cannot reconstruct
unambiguously. The reader refuses those cases and paginated in-file rollback markers.

### Paginated same-thread reverts

After a revert, pass the replacement rollout as `--transcript`. Repeat
`--history-base` for its immediate predecessor, then the predecessor of that
file, until the chain reaches a self-contained root. Use the original Codex
rollout filenames. With the paths in shell variables, run:

```bash
sr rank --harness codex --roster codex-roster.json --transcript "$replacement" \
  --history-base "$previous" --history-base "$root" --dry-run --no-persist --json
sr observe --harness codex --roster codex-roster.json --transcript "$replacement" \
  --history-base "$previous" --history-base "$root" --json
```

The reader checks each file's workspace and stable thread ID. Each replacement
header must name the preceding physical rollout and specify an exclusive byte
offset and record ordinal that agree on a complete JSONL boundary. Only the
retained prefixes and the replacement contribute requests, tool evidence, and
branch identity. An old ranking or load from the discarded suffix cannot suppress
a recommendation on the replacement branch.

Up to 32 predecessor files share the command's existing byte and record limits.
Missing, extra, repeated, or out-of-order predecessors fail admission. The
operator supplies every path explicitly. An append to a discarded suffix leaves
the retained prefix valid. A change to retained bytes invalidates the snapshot.

### Compaction

Readable compaction preserves the actual current request and the durable summary
while retiring earlier message bodies and loaded-skill evidence. A companion
`context_compacted` notification does not erase the new summary. The context
epoch changes, so a reference loaded before compaction can become eligible again.
Model-facing replacement-history text is never promoted into a new user request.
Compaction without a readable summary and non-array replacement histories are
refused. In paginated histories, pre-checkpoint items stay retired and a late
completion from an older turn cannot revive old loaded-reference proof. A new
turn explicitly started after the checkpoint can establish fresh tool evidence.

## Tool evidence and observation

### User-selected skills

A paginated `UserMessage` can contain a typed `skill` selection, including a
message consisting only of that selection. The reader preserves its name,
exact absolute `SKILL.md` path, and canonical user-event identity. It does not
open or canonicalize the path. The normalized text describes the selection with
a quoted name; private selected paths never enter provider context.

Ranking resolves selections from the current request, or from its proven task
anchor when the current request is a terse continuation. A new substantive task
does not inherit an earlier task's picker selections. The selected file and
invocation must both match the independently authorized supplied roster. There
is no same-name fallback to another file. Declared aliases retain their actual
binding restrictions after physical-file deduplication.

Successful selection returns the existing local `explicit` decision without a
Jev request, including in offline mode. Missing, mismatched, shadowed, ambiguous,
or forbidden selections produce `unavailable / explicit-resolution` (exit 5).
Multiple selections resolve together: one failure withholds the entire result.
User exclusions still conflict with required selections, and manual-only skills
remain manual-only references without actionable file paths. Current content,
roster precedence, and restrictions are revalidated before publication.

Each user item permits at most 32 distinct selected file paths; malformed paths,
duplicate paths, and excess selections are refused before roster resolution.
Selections are user requirements, not successful-load evidence. `observe` may
process these transcripts but never records a load merely because a skill was
selected. Compaction retires selections with their old user messages while
preserving the current request's selection.

Paginated user items also accept Codex app and plugin picker mentions alongside
text, media, or a typed skill. The adapter recognizes `app://<connector-id>` and
`plugin://<plugin>@<marketplace>`. Picker labels and URIs are omitted from
normalized and provider text. A mention cannot resolve a skill or record a load.
A user item containing only mentions lacks a task and returns insufficient
context. Unknown mention target families remain unsupported.

### Legacy response items

Deferred tool discovery (`tool_search_call` / `tool_search_output`) contributes
a tool-activity summary and the count of returned entries. Query arguments,
tool definitions, and encrypted fields stay out of normalized and provider
text. `--no-tools` hides these summaries. Discovery supplies no skill load or
roster entry. Explicit search IDs share collision checks with normal tool calls
and expire on compaction or rollback. A receipt with a missing identified call
retains the existing incomplete-counterpart behavior.

The persisted generic `function_call_output.output` body does not serialize the
upstream success flag. Such a result remains `Unknown`; full-looking output,
an empty error list, or a familiar tool name cannot establish success.

A durable `mcp_tool_call_end` can prove success or failure only when its call ID,
qualified tool name, arguments, source order, and lifecycle segment exactly
match. Tool namespaces are retained. A qualified tool is not silently treated
as an unrelated unqualified `Read` or `Skill` tool.

Native task starts and terminal events are retained as attribution boundaries.
A terminal event explicitly owned by an older turn cannot close a newer turn.
When the success receipt arrives after the raw output, the load remains proven
but its temporal adoption stays unknown: a late receipt cannot borrow the
earlier result timestamp to cross a new prompt or the 30-minute limit.

An explicitly registered skill tool whose invocation exactly matches that
qualified MCP tool can produce load observations. For example, a configured
`mcp__skills__rust_review/SKILL.md` binds that direct tool name; its completion
must identify server `skills`, tool `rust_review`, and matching arguments.
Unrelated MCP file-read names are not automatically classified as skill loads.

Observation replays the complete bounded effective snapshot. Native source keys
deduplicate retries, and an exact later completion can upgrade the same
observation from attempted to loaded. A content-free event retains the durable
receipt's source identity, advancing the selected leaf and subsequent ranking
identity without exposing the private receipt payload.

Already-loaded suppression still needs the existing exact revision/body proof,
a reference usage kind, current branch and epoch, and a non-dynamic invocation.
Successful invocation evidence alone does not prove that the current revision's
full reusable reference remains present.

### Paginated canonical items

The reader retains canonical user text, agent messages, plans, command execution,
dynamic and MCP tool calls, file changes, and web-search context. Native tool
namespaces and explicit terminal statuses determine successful versus attempted
loads. Thinking and hook payloads are omitted, and image-only context is marked
as omitted. Structured native user `Skill` selections use the exact supplied-roster
resolution above. App and plugin picker metadata can accompany that request.

A canonical tool result is a durable UI snapshot. It can establish successful
execution, but its full body need not equal the bytes actually delivered into
model context. The reader keeps useful output as a separate tool-context message
and leaves the consumed revision unknown. Even when UI output equals today's
complete skill file, it cannot authorize already-loaded suppression.
`--no-tools` removes this tool-context output from provider disclosure.

Completed-only canonical tool items also lack an independently projected
invocation/completion boundary. They remain valid load observations with unknown
temporal adoption; their completion timestamp cannot credit a recommendation
emitted while the tool was already running. Repeated identical snapshots stay
idempotent, and a consistent running-to-completed update upgrades the same load.

## Admission limits

Both commands require complete source and branch attribution; temporal adoption
is a separate proof. Bounded byte/record windows, unfinished final lines, and
unpaired legacy results cannot authorize native ranking,
observation writes, cache reuse, or stored loaded-state suppression. No path
named by a rollout is opened to recover missing history.

The reader refuses unresolved `history_base` references, cross-thread or forked history,
subagent/realtime histories, unsupported source variants, retained-context
mutations, paginated in-file rollback markers, terminal events with undeclared
or missing native turn ownership, and unmodeled response/event forms. Use an independently prepared normalized
context when those formats need their own history reconstruction. Native hooks,
automatic discovery, RPC streams, skill inventory inference, and broad Codex
conformance remain outside this manual contract.
