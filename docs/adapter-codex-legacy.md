# Codex legacy JSONL transcript input

`--harness codex --transcript ROLLOUT.jsonl` selects an explicit, self-contained
Codex legacy rollout. Ranking and observation require an explicit file-backed
roster and the independently selected workspace. This is a manual input
contract, `legacy-jsonl-1`, on Unix platforms.

## Configure and supply the roster

Add the skill roots actually used by the target session to the workspace's
existing `.sr/config.toml`, preserving its other settings:

```toml
[roster]
roots = ["skills"]
```

This authorizes the direct layout `skills/<invocation>/SKILL.md`. A path mentioned
only inside a transcript does not grant filesystem access. Export the configured
source identities and build a minimal manifest:

```bash
sr roster --snapshot configured-roster.json
python3 - <<'PY'
import json
from pathlib import Path

snapshot = json.loads(Path("configured-roster.json").read_text())
skills = [
    {"source": record["source"], "path": record["invocation_name"] + "/SKILL.md"}
    for record in snapshot["records"]
    if record["source"].startswith("configured.")
]
if not skills:
    raise SystemExit("No skills found in the configured roots")
manifest = {
    "schema": "sr.roster.v1",
    "harness": "codex",
    "mode": "authorized_files",
    "skills": skills,
}
Path("codex-roster.json").write_text(json.dumps(manifest, indent=2) + "\n")
PY
```

Review the manifest and retain only the skills visible to that Codex session.
The export command can inspect the usual Claude roots; the conversion selects
only explicitly configured sources. Native Codex ranking and observation load
only the supplied authorized inventory. The manifest declares visibility; it
does not prove that an installed Codex instance exposes those files.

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
| [protocol/src/protocol.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/protocol.rs) | Session metadata, legacy history mode, inherited/external history, durable event shapes |
| [history/src/rollout_payload.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/history/src/rollout_payload.rs) | Persisted rollout envelopes and payloads |
| [rollout/src/policy.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/rollout/src/policy.rs) | Canonical legacy user events and durable MCP completion persistence |
| [protocol/src/models.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/models.rs) and [items.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/protocol/src/items.rs) | Response items, content blocks, tool calls, and serialized outputs |
| [core/src/context_manager/history.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/core/src/context_manager/history.rs) and [session/rollout_reconstruction.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/core/src/session/rollout_reconstruction.rs) | Effective history and compaction reconstruction |
| [rollback.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/thread-store/src/local/rollout_migration/rollback.rs) and [rollback_plan.rs](https://github.com/openai/codex/blob/f7184ab8493eee998df5920d8f27d4c204e04536/codex-rs/thread-store/src/local/rollout_migration/rollback_plan.rs) | User-turn rollback boundaries and paired legacy representations |

This provenance identifies a bounded manual file format. Installed-harness
qualification, automatic hooks, discovery, and live inventory visibility require
separate support records.

## User authority and effective history

The first complete line must be `session_meta` with a bounded native session ID
and an absolute `cwd` matching the independently selected workspace. Explicit
`history_mode` must be `legacy`. An absent mode follows the supported legacy
shape. Explicit root sources are limited to `cli`, `vscode`, `exec`, and `mcp`;
an explicit `thread_source` must be `user`.

Canonical `event_msg.user_message` events supply submitted user instructions.
Raw model-facing `response_item` user, system, and developer messages can contain
environment context or other injected material, so they never become the current
request. Repeated equal user text remains distinct source evidence. Thinking,
encrypted reasoning, media payloads, and earlier non-user SkillRanker advice are
omitted by the normal context filters. User attachments are marked essential;
this text-only reader cannot establish that the missing attachment is immaterial.

Source event IDs bind the native session, absolute byte position, and original
record digest. Ordinary appends preserve existing event IDs. Native session
storage includes workspace, adapter, contract version, and source session.
Ranking additionally binds the current user, selected leaf, derived branch, and
context epoch. Codex identities cannot collide with Claude or normalized imports.

### Rollback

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
unambiguously. Those cases are refused.

### Compaction

Readable compaction preserves the actual current request and the durable summary
while retiring earlier message bodies and loaded-skill evidence. A companion
`context_compacted` notification does not erase the new summary. The context
epoch changes, so a reference loaded before compaction can become eligible again.
Model-facing replacement-history text is never promoted into a new user request.
Compaction without a readable summary and non-array replacement histories are
refused.

## Tool evidence and observation

The persisted generic `function_call_output.output` body does not serialize the
upstream success flag. Such a result remains `Unknown`; full-looking output,
an empty error list, or a familiar tool name cannot establish success.

A durable `mcp_tool_call_end` can prove success or failure only when its call ID,
qualified tool name, arguments, source order, and lifecycle segment exactly
match. Tool namespaces are retained. A qualified tool is not silently treated
as an unrelated unqualified `Read` or `Skill` tool.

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

## Admission limits

Both commands require complete attribution. Bounded byte/record windows,
unfinished final lines, and unpaired results cannot authorize native ranking,
observation writes, cache reuse, or stored loaded-state suppression. No path
named by a rollout is opened to recover missing history.

The reader refuses paginated rollouts, external `history_base`, inherited or
forked root history, subagent/realtime histories, unsupported source variants,
and unmodeled response/event forms. Use an independently prepared normalized
context when those formats need their own history reconstruction. Native hooks,
automatic discovery, RPC streams, skill inventory inference, and broad Codex
conformance remain outside this manual contract.
