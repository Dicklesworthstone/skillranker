# Pi Rust JSONL v3 transcript input

`--harness pi_agent_rust --transcript SESSION.jsonl` selects an exact Pi Rust
session file. This input requires an explicitly supplied skill roster. It does
not discover Pi sessions, infer which skills Pi exposes, install hooks, consume
the Pi RPC stream, read binary session-store sidecars, or claim compatibility
with `pi-mono`, `omp`, or other programs named Pi. The `pi_agent_rust` harness
name deliberately identifies the implementation whose persisted schema was
checked.

## Configure and supply the roster

Add the skill directories that the Pi session actually uses to the workspace's
existing `.sr/config.toml`. Merge this example with existing settings:

```toml
[roster]
roots = ["skills"]
```

This authorizes the direct layout `skills/<name>/SKILL.md`. It does not grant
access to paths named only inside a transcript or manifest. To obtain the source
identities without calculating internal hashes, export the configured files:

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
    "harness": "pi_agent_rust",
    "mode": "authorized_files",
    "skills": skills,
}
Path("pi-roster.json").write_text(json.dumps(manifest, indent=2) + "\n")
PY
```

The export command also inspects its usual Claude roots; the conversion above
selects only explicitly configured sources. Review `pi-roster.json` and retain
only the skills visible to the target Pi session. The manifest is the supplied
visibility declaration. Skill IDs, invocation names, and content digests are
optional claims, so the minimal records need only the exported source and
relative file path; import independently derives and validates the rest.

Run from the workspace named by the Pi session header:

```bash
sr rank --harness pi_agent_rust --transcript session.jsonl \
  --roster pi-roster.json --dry-run --json

# With the configured provider credential and network consent:
sr rank --harness pi_agent_rust --transcript session.jsonl \
  --roster pi-roster.json --allow-network --json

sr ledger init
sr observe --harness pi_agent_rust --transcript session.jsonl \
  --roster pi-roster.json --json
```

Neither ranking nor observation adds candidates from Claude roots. A manifest
declaring another harness or a source outside the configured roots fails. Both
commands currently require complete branch attribution; oversized history
windows or unfinished tails return insufficient context before durable writes.

## Verified source

The decoder was independently implemented from these primary sources, retrieved
through the GitHub connector on 2026-11-30 UTC:

| Source | Pinned revision or blob | Relevant contract |
| --- | --- | --- |
| [Pi Rust repository](https://github.com/Dicklesworthstone/pi_agent_rust/tree/d5aa51f923a48037f294cd2071fb665c7515fb5e) | `d5aa51f923a48037f294cd2071fb665c7515fb5e` | Source revision inspected |
| [src/session.rs](https://github.com/Dicklesworthstone/pi_agent_rust/blob/d5aa51f923a48037f294cd2071fb665c7515fb5e/src/session.rs) | Git blob `7a74cd51140d0ddf7a40559629dc317aa5ed79da` | `SESSION_VERSION`, `SessionHeader`, `SessionEntry`, `SessionMessage`, `EntryBase`, `CompactionEntry`, `BranchSummaryEntry`; loader and active-path semantics |
| [src/model.rs](https://github.com/Dicklesworthstone/pi_agent_rust/blob/d5aa51f923a48037f294cd2071fb665c7515fb5e/src/model.rs) | Git blob `ee59ac157e01722cb60ff8634e4f8b3c93b042b8` | `UserContent`, `ContentBlock`, `ToolCall`, assistant and tool-result messages |
| [src/resources.rs](https://github.com/Dicklesworthstone/pi_agent_rust/blob/d5aa51f923a48037f294cd2071fb665c7515fb5e/src/resources.rs) | Git blob `ddc07fbb65091e4cf6d8f5c9ecd608f51b748ecf` | `ResourceLoader::expand_input` and the exact `/skill:name` expansion framing |
| [src/main.rs](https://github.com/Dicklesworthstone/pi_agent_rust/blob/d5aa51f923a48037f294cd2071fb665c7515fb5e/src/main.rs) and [src/interactive/agent.rs](https://github.com/Dicklesworthstone/pi_agent_rust/blob/d5aa51f923a48037f294cd2071fb665c7515fb5e/src/interactive/agent.rs) | Same pinned revision | Expanded text becomes the submitted user content; the authored keyword source remains separate |

The load behavior was checked in `open_jsonl_blocking_with_entry_limit`,
`finalize_normalized_loaded_entries`, `resolve_loaded_leaf_id`, and
`entries_for_current_path`, rather than inferred from field names. Context
changes were checked in `rebuild_from_path` and `PathRebuildState::apply_rewind`.
No upstream implementation or fixture text was copied. The local fixtures are
synthetic examples of the published fields.

This provenance establishes the manual file-input contract. It is not an
installed-harness or live-hook qualification receipt.

## Identity and selected history

The first complete line must be a `session` header with numeric `version: 3`, a
nonempty `id`, an absolute `cwd` matching the independently selected workspace,
and a valid RFC 3339 timestamp. Versions requiring migration and records lacking
durable IDs are rejected rather than assigned guessed native identities.

Each entry carries its own `id`, optional `parentId`, and timestamp. IDs and
parent references are bounded opaque identities. Duplicate IDs, cycles, and
unexplained missing parents in a full snapshot are errors. Timestamps never
choose the branch or reorder its ancestry.

An existing header `leafId` selects that exact entry. The empty-string override
selects the session root, which has no user request and therefore cannot be
ranked. Without an override, the final physical entry is the natural leaf. As in
the verified loader, a stale override falls back to the natural leaf when the
complete source proves the named entry is absent. An override missing from a
bounded or unfinished snapshot cannot make that distinction, so it fails with
insufficient context instead of selecting a potentially unrelated branch.

Only the selected leaf's parent path is normalized. A newer user request on a
sibling branch is never substituted. Metadata-only records retain their IDs and
parent edges so they cannot break otherwise complete ancestry. The most recent
retained native `user` message supplies the current request. Shell output,
extension messages, branch summaries, and compaction summaries have no user
instruction authority in SkillRanker.

### Conservative derived branch scope

Pi JSONL does not provide a stable branch-label field. For a fully decoded,
complete snapshot, SkillRanker derives `pi-branch-<BLAKE3 digest>` from the root
entry and each selected child at an actual fork in the entire decoded DAG.
The hash input has a versioned domain and length-framed native IDs. Ordinary
appends on one branch preserve the scope. Selecting siblings produces different
scopes. Discovering a new fork changes the previously unsplit scope, invalidating
older matching state conservatively rather than moving it onto both branches.
Re-observation after that scope change can retain an additional observation
under the new derived identity; these are scoped evidence records, not a claim
that the native tool ran twice or that lifetime observation totals are unique
native executions.

This is adapter-derived provenance under native adapter `pi_agent_rust`, version
`jsonl-v3-3`; it is not a Pi-authored branch label. Session identity and workspace
remain independent parts of the durable identity. An arbitrary `--branch` value
cannot repair missing source proof.

Earlier contract-version rows remain historical. The version-3 parser uses its
own native observation and session namespace. This prevents earlier
interpretations of expanded user text or unpaired tool results from being
reused as current selection or loaded-state proof.

`PiSnapshot.attribution_complete` is false for a byte/record window or incomplete
final line. Such snapshots carry no derived branch ID. Callers must refuse native
observation, durable rank/session writes, cache reuse, and loaded-state
suppression from stored evidence when this flag is false. A caller may expose a
partial manual preview only if it enforces those restrictions; otherwise it must
return insufficient context.

Rank and observe also share a framed Pi ledger-session namespace, containing
workspace, adapter, contract version, and native session identity. Ranking event
identity additionally binds the real current-user event, selected native leaf,
derived branch, and context epoch. Appended tool results or a later compaction
therefore produce a distinct retained ranking, while an unchanged snapshot
retains its retry identity. Claude and normalized-input records keep their own
namespaces.

## Messages, tools, and context changes

Text blocks are normalized as text. Thinking, redacted thinking, signatures,
image payloads, and media payloads are omitted. Current-user attachment flags
distinguish an omitted attachment from a text-only request; an attachment-only
request is insufficient for ordinary text ranking. Prior SkillRanker advisory
text is removed from non-user messages through the shared sanitizer. Shared
provider rendering still applies its normal redaction and disclosure policy.
Textual tool results retain exact bytes privately for historical file-version
verification, including trailing whitespace. Before provider summaries, recent
diagnostics, or captured provider request text, the shared disclosure boundary
removes thinking/advisory blocks and media data, then redacts and bounds text.
For this verified native source, a successful `read` of an authorized skill path
can establish the reference's version only when its complete historical result
exactly hashes to the supplied file's current bytes. Path-only, partial, stale,
and failed reads never establish reusable-reference presence. A later compaction
invalidates that presence even when the historical read remains in the DAG.
Other input contracts retain their existing conservative file-read behavior.

Assistant `toolCall` blocks retain their call IDs, names, and object arguments.
Each call becomes a separate invocation. Tool results preserve `toolCallId`,
`toolName`, textual content, and `isError`, enabling successful reads to be
associated with their actual invocation while failed reads remain failures.
An explicit result tool name must exactly match its invocation. Conflicting
names retain unknown evidence and report a missing counterpart; neither tool
receives successful-load or reusable-reference credit. Empty native result
names are invalid. A later receipt cannot repair a conflicting call identity.
Deterministic fragment IDs expand a multi-block record into one chain; its final
fragment retains the native entry ID so child records continue to name the
native parent. Duplicate normalized IDs remain an error. Tool results lacking a
retained invocation expose an incomplete-tool flag and retain their output with
unknown status. They cannot confirm a skill load. Other uniquely paired calls
on that path still contribute their own evidence.

An included `bashExecution` becomes a combined tool invocation/result with its
exit status. `excludeFromContext: true` omits the command and output entirely.
No command is run, and no attachment or path named in the transcript is opened.

The latest compaction keeps the declared retained suffix and its summary;
earlier omitted bodies become empty system placeholders preserving native parent
links and epoch boundaries. A missing retained-cut entry uses the verified
loader's conservative post-compaction fallback. Previous compaction summaries
are not resurrected. The adapter does not restore extension-specific stream
reminders from before the retained cut.

Durable `custom` checkpoint/rewind records collapse a known retained span,
remove its prompts and tool evidence, and preserve the native parent chain.
A successful rewind introduces a local context-epoch boundary so references
from the removed context cannot continue suppressing recommendations. Its
summary is system context. Legacy rewinds without a retained checkpoint are
inert, matching the checked upstream replay rule.

Ranking uses the header-selected leaf even when the last genuine user message
precedes tool calls or compaction. This same explicit leaf bounds task-anchor
history, local diagnostic retrieval, provider rendering, load eligibility,
cache identity, and retained ranking identity. Compaction summaries are system
context in the provider projection while their original local events retain
epoch-boundary semantics.

### Explicit native skill commands

Pi expands `/skill:name args` into a leading `<skill name="..." location="...">`
wrapper containing the skill body, followed by the user's arguments. SkillRanker
recognizes that exact bounded expansion on a native user message. Its normalized
user text contains a quoted selection label and the trailing user arguments;
the imported skill body and private wrapper paths are omitted. Consequently,
`/require-skill` or `/exclude-skill` lines inside the skill body do not acquire
user authority, while the same directives in trailing user arguments retain
their normal meaning.

The selected invocation name and exact absolute `SKILL.md` path stay in a local
sidecar tied to the native user event. Parsing never opens or canonicalizes the
selected path. Ranking matches both values against the independently authorized
supplied roster and uses the existing local explicit-resolution path, including
offline mode. It never substitutes another same-named file. Missing or mismatched
selections withhold the whole explicit result, even when another CLI requirement
resolves. Manual-only restrictions, user exclusions, and final roster/content
revalidation still apply.

A selection applies to its current request or proven terse-continuation anchor.
A new substantive task does not inherit it. Sibling branches, compaction, and
rewinds cannot retain selection authority from retired user events. The wrapper
is a user requirement, not independent successful-load or rendered-version
evidence; `observe` does not record a load merely because an expansion appeared.

Only a leading, completely framed expansion is recognized. Quoted or fenced
examples and non-user messages do not select a skill. The native wrapper does
not escape skill bodies or arguments, so embedded or multiple `</skill>` markers
are ambiguous and refused. Malformed headers, mismatched reference directories,
relative or traversing paths, and oversized names or paths are also refused.
The decoder does not search arbitrary surrounding text or attachment content
for embedded selection wrappers.

## Bounds and file consistency

Ranking reads the header plus at most a 2 MiB native transcript window;
observation reads the header plus at most an 8 MiB window. Native records and
expanded normalized events are capped at 2,000. Each JSON record is bounded at
256 KiB and checked for duplicate keys and excessive depth before projection.
An explicit old leaf outside the window is insufficient context. Unknown
selected record or content-block types fail explicitly.

Only regular files are accepted. Final symlinks, devices, FIFOs, and parent
traversal are rejected. The file is opened without following a final symlink
and without blocking on a raced FIFO. The reader captures file length, processes
complete newline-terminated records, and defers an incomplete final record.
After reading, it compares the captured header and file metadata again;
concurrent append or rewrite invalidates the snapshot. It never changes the
transcript.

Both read modes replay a bounded snapshot. Pi can switch its selected leaf by
rewriting only the header, so an append-only cursor cannot establish its active
branch. Observation uses complete-snapshot proof and existing native event-key
idempotence; the returned cursor is diagnostic provenance, not authorization to
skip an unread prefix. Oversized or unfinished observation snapshots are
censored instead of pretending that every historical event was observed.

`tests/pi_transcript.rs` covers leaf selection, physical versus parent order,
fork-scoped identity and invalidation, multiple tool calls/results, omitted
thinking/media, compaction, durable rewind, non-user message authority,
unfinished tails, malformed identities/graphs, workspace binding, limits,
header-only branch switches, safe-file opening, and exact source selection.
`tests/pi_native_workflow.rs` exercises the actual CLI through snapshot-to-roster
conversion, selected-branch previews, post-user tool privacy, native/Claude
storage isolation, same-leaf retries, later-leaf rank identity, repeated
observation, exact-content reference reuse, compaction epochs, fail-closed
inputs, and normalized Pi compatibility. Native skill-command cases cover exact
private selections, inert skill-body directives, retained user arguments,
offline and manual-only resolution, conflicting exclusions, wrong names/paths,
continuations, new tasks, and the absence of invented load observations.
