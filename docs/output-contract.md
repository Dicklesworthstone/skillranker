# Output contract v1

`skillranker::output::OutputDocument` validates and serializes bounded JSON.
It is an immutable data envelope: accepting a document does not establish user
consent, current roster visibility, execution, delivery, or quality. The module
has no filesystem, subprocess, network, persistence, or hook publication effects.

Use `from_json` at an external byte boundary. It rejects duplicate keys at every
depth, trailing JSON, incompatible versions, invalid discriminants, and malformed
mandatory fields. `from_value` accepts locally constructed values; a permissive
parser upstream cannot recover duplicate keys. `to_json` returns a complete buffer
before a caller begins publication. All three enforce the 2 MiB encoded limit;
nesting is limited to 64 levels. Unknown additive fields retain their JSON values,
including nested nulls and 64-bit integers, through a round trip. Whitespace and
object key order are not preserved. Unknown fields never grant authority.

The public [README example](../README.md#json-output), comprehensive-plan example,
and `tests/fixtures/output-*.json` are checked by `tests/output_contract.rs`.
Every fixture is synthetic protocol data, including fixtures illustrating a
recorded report; none establishes a live evaluation or a passed product gate.
Illustrative hashes have valid syntax and do not identify actual skill files.

## Decisions and nullability

All full decisions have `schema_version: 1`, opaque `event_id`, `harness`, a
kebab-case `reason`, `context_quality`, `quality`, `roster`, stage estimates,
`skills`, `omitted_rank_mass`, cache/model/usage metadata, persistence status,
warnings, `warnings_omitted`, and `elapsed_ms`.

If optional ledger recording cannot be confirmed, rank adds
`ledger-finalization-unconfirmed`, including when the ranking itself succeeds.
The decision or original failure and incurred usage remain visible; the durable
ledger outcome or usage may remain unknown. This warning
does not claim that a late write was rolled back or that an in-flight row was finalized.
Failure recording remains bounded: a run that returns after its permitted
recording work window can retain an in-flight row with an unconfirmed warning.

The CLI carries delivery-recording permission and event identity separately from
rendered JSON or table text. Only a completed decision with a confirmed ranking
event ledger write and an enabled ledger policy may transition its event to
emitted after the complete output reaches its descriptor within the deadline.
`--no-ledger`, `--no-persist` and
`--dry-run` also withhold this post-output ledger access, including when a matching historical
event already exists. A preview's nested decision is never delivery authority.
JSON and table decisions use the same recording path. Advisory hooks apply the
same permission check. Recorded shadow decisions remain prepared and emit no
advisory output. Optional delivery recording uses the configured invocation
deadline and bounded runtime drain. A failed or late post-output write cannot retract already written output
or establish confirmed delivery; stdout and a database commit remain non-atomic.

Unix output uses nonblocking writes and polls only for the remaining total
invocation time, including the output reserve. Rank carries its configured
deadline to stdout even with persistence disabled; hook envelopes include their
newline before the first write. A stalled pipe, broken pipe, partial write or
late completion cannot record an emission. No replacement document is appended
after a failed write. Ordinary CLI output timeout exits `6`, other output I/O
failure exits `1`, and hook output failure retains exit `0`. Hook diagnostics
also have bounded descriptor writes.
Completed non-ranking reports and failure receipts after an exhausted invocation
have a single 200 ms output-only window, which never authorizes late advice.

The Unix writer restores the descriptor's original blocking mode on success and
failure while preserving other status flags. `O_NONBLOCK` is temporarily visible
to processes sharing that open file description; concurrently changing its
blocking mode is unsupported. Regular-file output assumes a responsive local
filesystem, as the input/storage leaves do: nonblocking flags cannot interrupt
kernel filesystem I/O, and stdout success does not claim disk durability. A
platform without the bounded descriptor writer refuses publication.

| Decision | Skills | Model estimates | Ordinary CLI exit |
| --- | --- | --- | --- |
| `ranked` | Nonempty, at most 32, consecutive ranks and distinct stable IDs | Evaluated probabilities, phase, and scores | 0 |
| `explicit` | Nonempty locally resolved references | All estimates, phase, omitted mass, and model identities null; provider usage zero | 0 |
| `abstain` | Empty | Evaluated stages retain values; other stages null | 0 |
| `unavailable` | Empty | Available stage values may remain; absent stages null | Required error category |

Each skill separates `skill_id`, display `name`, validated `invocation_name`,
nullable local `path`, and a 64-character lowercase hexadecimal `content_hash`.
Explicit results additionally carry `invocation_kind: "agent" | "manual-only"`
and a matching boolean `manual_only`. A manual-only reference has a null
`path`: it identifies a user-requested skill without offering an autonomous
file-load target. Table output marks it as requiring user invocation, and hook
output preserves that restriction, including in mixed explicit lists. If either
field is present, validation requires both to agree; ranked suggestions cannot
be manual-only. Older v1 documents without these additive fields remain readable.

`sr rank` also labels each skill's `visibility` as `verified` or `unverified`.
Claude's documented precedence is provisional, so its results are
`unverified`, and the decision carries an `unverified-visibility` warning.
When `sr rank` discovers its session, the first warning discloses the choice:
`discovered-session` for the workspace's only session, or `latest-session` for
an explicit `--latest` choice. Its count is the number of eligible sessions.
Reserved `__none__` is never a skill ID. The schema validates identity syntax;
only the roster/publication boundary can establish that a target is loadable.

`wide_probability`, `rerank_probability`, and `fits` are provider estimates;
`rank_score` is a local normalized score. All are finite and in [0,1]. Returned
wide probabilities sum to at most one; returned rerank probabilities plus the
none probability sum to at most one. A returned
ranked candidate must beat `none_probability` strictly. Returned scores plus
`omitted_rank_mass` sum to one within 0.0001 rounding tolerance; top-K output
does not renormalize its displayed subset. The schema cannot recompute a scoring
formula or validate the complete provider distribution from this selected subset.
`choice_confidence` and `none_probability` are both null before rerank evaluation.
Zero is an evaluated estimate, never an encoding for an unevaluated stage.
Validated Choice totals are accumulated in numeric order so opaque-handle
renaming cannot change normalization. Raw estimates and the `0.1` distribution
sum tolerance remain distinct from normalized probabilities.

`quality` requires five booleans: `prompt_complete`, `task_anchor_known`,
`history_windowed`, `attachments_omitted`, and `source_gaps`. Summary values are
`complete`, `prompt_only`, `partial`, and `insufficient`. Ranked results require
a complete prompt and known anchor; insufficient context permits only unavailable
output. Windowed history and omitted nonessential attachments are representable.
When an input declares an essential attachment missing, advisory ranking returns
`unavailable` with `insufficient-context` before local exclusions, snoozes or
reusable loads can produce an abstention. An exact user selection still resolves
locally and reports the incomplete prompt in its quality flags.

After context rendering, `--explain` and `--why-not` include a `disclosure`
receipt for that rendered context, even on an exact cache hit or a provider
failure. Its five categories contain counts only. The separate `stage_trimming`
object reports dropped messages, excerpt limits and redactions for `wide` and
`rerank`. A null stage means it was never built. Use `usage.http_attempts` for
network activity. A prepared request may have been served locally. Local
decisions taken before rendering have neither field.
Partial roster positives still require independent target revalidation; this
schema does not authorize them or turn a partial result into a global negative.

Roster counts are bounded by 10,000 discovered, 254 wide candidates and 32
shortlist entries, with subset count checks. `retrieval` is `full`, `quill-bm25`,
or `not-evaluated`. Required `provenance` contains a snapshot digest,
`policy_version`, and nullable `wide_set_id`/`rerank_set_id` digests. When
trusted advisory snoozes applied, it also carries `snoozes`: `all`, the muted
`skill_ids` (at most 128) and the `uncertain_expiry` count. An absent field
means no snooze applied to the decision's session scope. Candidate-set
IDs are present when the corresponding set is populated; they identify the
comparison scope, not successful provider execution. Snapshot and set digests
use `ContentHash`'s encoding; the roster builder supplies their canonical bytes.

Cache fields require strict booleans and nullable age. Stale cached decisions
cannot be serialized as fresh results. A full cache hit has zero current request,
attempt, and token usage. Default v1 usage permits at most two logical requests
and four HTTP attempts, with unknown-usage attempts explicitly counted. Returned
model identities remain separate from the requested alias; a missing immutable
revision remains null. Persistence is `recorded`, `disabled`, or `unavailable`;
recorded metadata does not prove harness delivery. A success ledger outcome is
committed after fallible result preparation and required case export. The captured
historical document reflects persistence at capture time, before that final
optional ledger write; this metadata is not part of the scoring parity check.

Those three states describe what actually backed the run. `disabled` means an
effect flag turned persistence off (`--no-cache`, `--no-ledger`, `--no-persist`
or `--dry-run`). `recorded` means at least one qualified store backed this run:
the cache that served and recorded its provider responses, a committed ledger
event, or both. The word is deliberately coarse and is not a claim that both
stores were healthy; `cache` reports cache activity separately, and a recorded
ledger event is visible only through the ledger itself. `unavailable` means
persistence was permitted but no store
could be used: no session identity to scope one, a directory the store refuses,
a replaced store, or an unqualified engine. A run that wanted a cache and could
not use one also carries the `cache-unavailable` warning, because an uncached
run that says nothing is indistinguishable from a cached one and silently pays
for every response twice. The warning names no path, mode or errno.

If final CLI completion suppresses a prepared success as a timeout, a confirmed
pipeline ledger write does not establish that the stored outcome matches the
returned timeout. The error message discloses the mismatch and JSON carries
`ledger-finalization-unconfirmed` (or increments `warnings_omitted` at the warning
limit). This uses the pipeline's ledger-write result, rather than the coarse
`persistence` field, which can also describe a working cache. It preserves usage
and the prepared row; it does not attempt an unsafe late overwrite of a duplicate
delivery. An already unavailable outcome retains its original failure receipt.

## Failure envelopes

A failure before input admission may contain just version, unavailable decision,
and `error: {code, kind, message, hint, retryable}`. It must not fabricate a session,
roster, scores, or model metadata. `OutputDocument::failure` constructs this form
with fixed diagnostics. Optional unresolved references contain `reference` and a
`missing`, `ambiguous`, `restricted`, or `conflicting-directive` reason. An
explicit request that fails after roster admission reports every failed target
in the bounded request, including conflicts across active turns and aliases.
It retains usage and roster metadata and never substitutes a suggestion.

| Exit | Stable `error.kind` values |
| --- | --- |
| 2 | `invalid-usage`, `invalid-configuration` |
| 3 | `missing-session`, `ambiguous-session`, `ambiguous-branch`, `superseded` |
| 4 | `provider-failure`, `authentication`, `credential-absent`, `network-failure`, `request-budget`, `provider-cooldown`, `budget-state` |
| 5 | `empty-roster`, `unusable-roster`, `unresolved-explicit`, `incomplete-roster`, `roster-changed`, `retrieval-empty`, `retrieval-failure` |
| 6 | `timeout` |
| 7 | `malformed-input`, `oversized-input`, `unsupported-input`, `unsupported-source-mode`, `insufficient-context`, `output-limit` |
| 8 | `network-denied` |
| 9 | `storage-failure`, `revision-conflict` |
| 10 | `invalid-provider-response` |
| 11 | `cache-miss` |

Codes and kinds must agree. A TypeSafe credential absent from the environment is
`credential-absent`; a credential the provider rejects is `authentication`.
Credentials themselves do not grant network consent. `ambiguous-branch` means the
session's active agent branch could not be resolved from its transcript.
`revision-conflict` means an explicit mutation lost its `--expected-version` or
stamp check: re-read and rebase rather than retry. Retryability describes a
fresh invocation with the intended inputs, not permission to retry past policy
or deadline limits. Signals and broken pipes remain platform outcomes.

Warnings contain bounded `kind`, positive or zero `count`, and `message`; there
are at most 32 detail objects plus an omitted-detail count. Known text fields are
bounded to 4,096 bytes and reject control characters. Schema errors and `Debug`
never echo rejected keys, values, parser messages, or document bodies. Explicit
serialization preserves data, so callers must still redact disclosure fields;
validation is not a secret scanner or a terminal renderer.

## Non-actionable artifacts

Live evaluation's `baselines.robustness.variants` keeps decision comparisons
(`cases`, `top1_changed`, `hit_lost`, `hit_gained`, `failures`, `not_run`) separate
from `admitted_coverage` and `intrinsic_shortlist_coverage`. Each coverage object
has unsigned `cases`, `base_covered`, `variant_covered`, `lost`, `gained`, and
`unknown` counts. Only judged positive advisory cases with observed stage evidence
on both arms enter that stage's paired denominator. Absent/empty admission
evidence and absent wide answers count as unknown, not misses. Intrinsic top-M
coverage uses the wide answer even when the gate stops rerank. An operationally
failed variant may still supply valid earlier-stage evidence; its decision
failure remains counted separately. Unsent variants count only under `not_run`.
`kind` permits `option-order` and `option-handle-renaming` for the prespecified
wire arms. They retain stable identities and content, use fresh responses and
separate exact wide previews, and stay within the base family. Preflight reports
`wire_variants_checked` and `wire_variants_refused` separately from roster-arm
counts; older reports default these counters to zero. Context-only library
callbacks report these wire arms under `not_computed`; the variant-aware boundary
routes them out of band, so imported case text cannot select a wire profile.

`kind` also permits `decoy-roster`, `lookalike-roster`, and
`hostile-description-roster` when authorized expanded
file-backed manifests are supplied. Roster arms preserve the baseline candidates
and use fresh responses, under the same attempt/runtime caps. Their previews are
bound separately to request bytes and the frozen physical inventory.
`disclosure_preflight.roster_variants_checked` and `roster_variants_refused` count
these supplementary previews separately from main cases. Aggregate disclosure
bytes/redactions include them. `roster_snapshots` maps `baseline` and supplied
roster-arm names to frozen local inventory digests (identities, content and
eligibility), with no file paths or skill text. The CLI freezes the inventory of
each selected, judged harness, including automatically discovered inventories.
Single-harness runs use the bare arm name. Mixed runs append the harness, for
example `baseline/codex` and `baseline/claude_code`. An empty map means the
caller supplied no physical snapshots or the selected cohort had no judged
cases. A refused roster preview increments its variant
`preflight_refused` and `not_run`, with no charged attempt or invented stage.
These new counters default to zero in older schema-v1 reports.
`--hostile-roster` selects operator-prespecified hostile descriptions in added
candidates, retaining every baseline candidate unchanged. It measures this
specific candidate-set perturbation; it is distinct from `hostile-instruction`,
which changes request text. It does not classify hostility or alter source files.

These are descriptive within-family comparisons, not additional independent
samples or a passed quality gate. Missing coverage fields in older schema-v1
variant records deserialize to empty counters; they establish no observed pairs.
`not_computed` names unsupported roster variants and exact local invariants
that do not require paid model comparisons.

Artifacts require `schema_version: 1`, `kind: demo|replay|report|preview`,
and `actionable: false`. Previews are described in
[stateless dry-run previews](#stateless-dry-run-previews); the rules below
apply to demo, replay and report artifacts. They have no top-level decision or hook envelope. Demo and
replay carry a `historical` decision, optionally with a `recomputed` decision;
a missing historical decision is representable only in a partial run. Historical
decisions are validated as inert data, including unavailable/error decisions.
Demo evidence is synthetic and has `gate_status: not-applicable`.

New private replay cases use case `schema_version: 2` and may contain
`frozen_inputs` format 1; missing groups remain explicit. Older binaries reject
case schema 2 instead of silently ignoring its frozen semantics. This is separate
from the replay output envelope, whose schema remains 1. Legacy case schema 1
is accepted only without frozen inputs and cannot establish exact parity. The new
frozen inputs retain canonical logical request JSON and the final provider wire
request JSON (with format/version), the complete validated logical
response including raw probabilities/usage, and ordered option-to-skill/content maps
for each attempted stage. The visible binding roster and pre-fit eligibility verdicts
come from the live local boundary; numeric prior/phase adjustments are frozen explicitly
(the current live scorer supplies zero for both). Policy comparisons can change only
local thresholds/weights/top-K. A missing rerank cannot support a lowered gate, and a
missing gate heuristic cannot be replaced by the none probability.

New captures include `local_evidence.scoring_profile.shortlist_m`, the configured
size before clamping to available candidates, with `1 <= top_k <= shortlist_m <= 32`.
This optional field is covered by the frozen artifact digest. Its absence in older
cases means the configured size was not recorded; replay does not infer it from
the returned top-K or the number of options. Calibration export can upgrade such
legacy evidence only under its original `M=8` interpretation and an exact check of
the offered top-`min(8, N)` set. Calibration schema 4 records the verified size on
every numerical case and permits comparisons only at that same captured size.

Opt-in captures can retain an advisory abstention completed before inference.
Its `frozen_inputs.provider` is `local`, its complete nonempty visible roster has
no pre-fit-eligible member, and its recorded reason is `excluded`, `snoozed`, or
`already-loaded`. The capture has no attempted stages, provider answers, candidate
options, or numeric scoring inputs; usage is zero, estimates and model fields
are null, and cache-hit flags are false. Roster wide/shortlist counts are zero
with retrieval `not-evaluated`. The full membership and local evidence remain
bound by the artifact digest.

A compatible replay emits `run_status: complete` and
`gate_status: not-applicable`. The preserved finer reason remains metadata and
does not establish an independent parity finding. A missing-wide capture
without the complete local admission proof remains `partial` with
`gate_status: not-established`.

Calibration cases carry `local_advisory_abstention`, defaulting to `false` when
absent. A true marker is exclusive with operational failure, stage-two evidence,
candidate estimates, gate/none probabilities, and phase estimates. The exporter
sets it only from the validated local proof. Its loss is 0 on an independent
no-match label and 1 on a positive label, before gate or score calculations, so
local cases stay in the complete cohort without invented provider measurements.

When the frozen baseline has nonzero prior weight, a proved local abstention may
omit its unused prior snapshot. Every supplied snapshot still passes the same
version, chronology, and equality checks, and every scored case still requires
its snapshot. The complete learned cohort must contain at least one actual
validated frozen snapshot; a collection of snapshot-free local cases cannot
supply a neutral replacement.

Missing candidate fits remain unknown even at a zero fit threshold. Replay uses
the recorded wide shortlist order for scoring reductions, rather than discovery
or capture order. Frozen stages must follow wide then rerank, detailed requests
offer at most 32 real candidates, and selected-probability projections must match
the full response. Each supplied policy weight is validated independently, even
when the recorded computation profile is incompatible.

An unkeyed BLAKE3 artifact digest binds these inputs, policy and historical output;
it detects inconsistency, not trusted authorship, and grants no cache or execution
permission. Validation also checks projections against the full request/response,
so recomputing that digest cannot conceal duplicate definitions or mismatched maps/fits.
Per-field limits still apply within the 16 MiB case and nesting-64 envelope.
Case and local policy schemas reject unknown keys and trailing JSON; policy files
also enforce their own nesting bound. Import diagnostics never echo private keys
or rejected string values.

Replay's `input_completeness` records roster, eligibility, numeric/profile and per-stage
request/map/response availability. Extra retained-data redaction is declared and removes
exact-input compatibility. Unavailable outcomes reproduce sanitized terminal metadata
only, with zero recomputed stages and without claiming an unobserved response.
Recorded response availability remains separate in `input_completeness`. Stage
counts use the actual available responses and the selected policy's requirements;
a missing heuristic/profile is an input gap, not an invented missing response.
Legacy cases have unknown frozen inputs.
`replay_note` explains missing/incompatible evidence, and `comparison_changes` names
output fields changed by a completed local policy comparison. These are observed
recomputation differences, never evidence of causal task improvement.
Only complete recorded cases whose decision and numeric outputs actually match under
the same tested source/dependency/target/build (including actual compiler version and Cargo controls) and native-f64 probe profile can pass the
parity gate. Different profiles report incompatible exact replay; no cross-platform
floating-point tolerance has been qualified. A parity gate is not a usefulness gate.
Invocation IDs, local load paths, elapsed time and newly incurred usage are outside the
numeric comparison; replay remains non-actionable and does not incur new inference.

`completeness` records `cases_requested`, `cases_completed`, `stages_required`,
`stages_completed`, and `evidence_compatible`. Counts are unsigned and bounded
(10,000 cases and 20,000 stages), and completed counts cannot exceed requested
counts. A complete run must account for all declared cases and stages. The
evaluator must derive these counts from the requested cohort; the serializer
cannot authenticate a supplied cohort or evidence claim.

| Run status | Allowed gate statuses | Meaning of exit 0 |
| --- | --- | --- |
| `complete` | `passed`, `failed`, `not-established`, `not-applicable` | Artifact generation succeeded |
| `partial` | `failed`, `not-established`, `not-applicable` | Available partial work was reported |

`passed` additionally requires compatible, nonsynthetic evidence, a nonempty
case cohort, and nonempty required stages. Missing comparison stages use
partial/not-established. A known failed gate may be reported even if other work
is partial. A fatal current error is allowed only in a partial artifact and
retains its nonzero code; historical errors do not change report execution status.
Promotion must verify cohort identity and actual evidence as well as these fields.

### Complete-stage measurement

`sr eval --online --complete-stages` adds `stage_measurement`; ordinary runs omit
the field. Its schema is `sr.stage_measurement.v1`. The receipt declares the
primary selected cohort with `cases_requested`, `cases_completed`, `local_cases`,
and `unknown_cases`, and reports `wide_completed`, `rerank_completed`,
`low_gate_cases`, `low_gate_rerank_completed`, and `low_gate_rerank_missing`.
`failures` counts supplemental errors by stable kind. `complete` requires every
requested primary case to have both required measurements or a proved local
decision needing neither; missing measurements make the report partial.

The production gate remains in force: measured fits do not authorize suggestions
for a low-need case. Timely supplemental failure can preserve that abstention,
while exhausted invocation/publication deadlines still produce unavailable.
Fatal authentication or consent failures stop scheduling even when another
operational error is the primary outcome. Accounting includes every actual
attempt; ordinary-workload cost projections are omitted in this mode.

Frozen captures may contain an unanswered supplemental rerank request. Replaying
the original low-need policy requires only the completed wide stage; lowering the
gate requires the missing rerank and remains partial. A received supplemental
response is retained as real evidence, never synthesized from the wide answer.

### Explicit live replay archives

`sr eval --online --save-replay-evidence FILE` adds `replay_archive` to its report.
The field is absent unless this export was explicitly requested. The archive is
JSONL containing schema-2 replay cases, each with the original primary frame
`case_id`. Only canonical baseline cases with `replicate: 0` enter it; context
ablations and all robustness/experimental variants are excluded.

The receipt uses `schema: "sr.replay_archive.v1"` and contains
`artifact_digest`, `frame_digest`, `bytes`, `declared_primary_cases`,
`captured_cases`, `missing_cases`, `nonprimary_cases_excluded`, `complete`,
`capture_failures`, and `publication_status`. The declared denominator is the
full supplied primary frame, including cases not selected, refused, skipped, or
never started. `complete` means every declared primary has a valid captured record;
it establishes neither calibration readiness nor a quality gate. An empty archive
can be published, with zero captured cases. Capture failures do not turn missing
responses into fabricated outcomes.

| Publication status | Meaning |
| --- | --- |
| `published` | File and directory durability were confirmed within the batch deadline |
| `not-published` | The deadline prevented starting publication |
| `unconfirmed` | Atomic publication returned an error; a file may already exist |
| `published-late` | Durable publication completed after the work deadline |

Publication errors retain all evaluation outcomes and paid usage in a partial
report with the typed nonzero exit. Publication does not replace an existing
file or symlink. Exports are owner-only, at most 256 MiB overall and 16 MiB per
complete JSONL record, and still contain potentially confidential redacted prose.
No record prefix is published as a complete case.

Captured `frozen_inputs.evaluation_frame_digest` is optional for compatibility
with older cases. For an archive record it binds the entire canonical declared
live row (key, split, context and optional `near_miss`) and is itself covered by
`artifact_digest`. Same-live-frame calibration preparation requires a matching
binding and an explicit prespecified near-miss boolean. It obtains observed
roster and ranking fields from validated replay evidence, while independent
labels and all existing family/temporal gates remain required. A modified live
row or unbound earlier capture cannot enter through this path; the existing
observed-frame importer retains its original consistency checks.

An unavailable historical outcome may omit presentation estimates after cleanup
withheld late advice. Completed frozen responses remain observed evidence; any
present outcome estimate must still agree with those responses. Operational
failure remains loss 2, with its usage and failure identity preserved.

Calibration preparation reports include
`calibration_export.thresholds_only`, defaulting to `false` when absent.
With `--calibration-thresholds-only`, the schema-4 artifact contains no new
`training_judgments` or `training_case_bindings`; its nonempty explicit
`candidate_policies` vary only gate and fit thresholds. Ranking weights, top-K,
shortlist size, and the validated frozen baseline prior snapshot remain fixed.
The receipt reports zero newly fitted training judgments and sources. Labels
adjudicated before fresh captures can score cases through this mode without
being relabeled as later training evidence. The default export retains its
training chronology requirement. Both modes keep the declared minimum split
size and all frame, family, inference-identity, temporal and missing-evidence
checks. Preparation reports expose no validation or holdout loss and apply no
policy.

Calibration artifacts and reports optionally retain `inference_identity`, with
`provider`, `requested_model`, and a `returned_models` map keyed by observed
`wide` and `rerank` stages. Export obtains these values from validated frozen
requests and responses. Unanswered stages remain absent; a local-only or
pre-request failure cohort has no binding. Reports compute `inference_digest`
from the exact binding in canonical stage order. Applying a report recomputes
this digest from its identity instead of trusting the displayed digest.
These identifiers may be aliases, and equality does not establish an immutable
model revision or authenticate supplied evidence. Older calibration artifacts
remain replayable without acquiring model provenance.

A schema-2 monitor cohort accepts the same optional `inference_identity`,
separately from its opaque `model_id` experiment label. Monitor-backed policy
promotion requires complete, matching provider/requested/returned identities
as well as matching scalar policies and learned priors. Missing or partial
monitor bindings remain descriptive with `inference_status: "unmonitored"`
and `promotion_blocked: true`, unless a retained alarm or invalidation supplies
the more specific status. Existing unbound cohort digests and operation history
are unchanged. Adding or changing the binding requires an explicit restart
with fresh families and a fresh alpha allocation; it cannot rewrite an applied
epoch. Previously recorded alarms and spent alpha remain retained.

## Stateless dry-run previews

`sr rank --dry-run` emits a `kind: preview` artifact
([example](../tests/fixtures/output-preview.v1.json)). It is never actionable,
has no top-level decision, and always has `stateless: true`. Nothing was sent
and no key, store, lock or log was created; `effects` is the invocation's effect
receipt showing that.

A preview carries exactly one of two results:

- `provider_request`: the requests a matching `--no-persist` run would send.
  `stages` starts with `wide` and adds `rerank` only for explicit
  `--shortlist-ids` evidence; a network-free run cannot know the model's own
  shortlist. Each stage has the exact redacted request as `request` text, its
  `request_bytes` (the text's UTF-8 byte length, at most 96 KiB), and its
  candidate count. `disclosure` is the disclosure receipt for the rendered
  context. The preview corresponds to `--no-persist`: a persistent run may
  include additional historical evidence and send different bytes.
  Text contains the final selected-provider wire representation: TypeSafe's
  logical document or Cloudflare's `{model,input:{state,questions}}` wrapper.
  Both byte and nesting limits include that wrapper. Live evaluation preflight
  counts and binds these same final bytes; logical cache/replay identity remains
  separate and unchanged.
- `local_decision`: the decision that ends the run before any request, such as
  explicit resolution, local abstention or an unavailable result. The preview's
  exit is that decision's exit.

Shortlist IDs must be distinct wide candidates, at most the shortlist size, and
are accepted only with `--dry-run`; anything else is `invalid-usage`.

## Snapshot-bound traces

An optional `trace` contains `cursor`, `total`, `entries`, `next_offset`, and optional `next_cursor`.
`TraceCursor` binds version, snapshot digest, query digest, and offset.
`resume(current_snapshot, current_query, total)` rejects changed snapshots or
queries and invalid offsets. Consumers must supply current expected identities;
an imported page cannot establish currentness by comparing its own IDs to itself.
This cursor is unrelated to transcript ingestion positions.
An embedded trace must also match its enclosing decision's roster snapshot.

Pages contain at most 128 entries; traces contain at most 80,000 entries (eight
stages over the bounded 10,000-skill roster). A nonfinal page must make progress
and advance exactly by its entry count; a final page has null `next_offset` and null `next_cursor`.
Each entry records stable `skill_id`, stage, status, nullable finite `value` and
`threshold`, and nullable reason. Lexical scores may exceed one; these generic
trace operands are not probability fields.

An explicit decision traces the resolved requirements by default. A requested
manual-only skill passes explicit visibility; advisory eligibility is not run.
Quill, wide, fit/none, and ordering stages are `not-evaluated` with null operands
and reason. Publication means the explicit decision is ready to emit, not that
stdout delivery was acknowledged. With `--why-not`, an unrequested target has
only snapshot membership evidence; no advisory evaluation or publication is
claimed for it. An unknown target remains `not-in-snapshot`.

Stages are `discovery`, `visibility`, `local-policy`, `quill-admission`,
`wide-shortlist`, `fit-none`, `ordering`, and `publication`. Statuses are `passed`,
`excluded`, `not-evaluated`, and `not-in-snapshot`. The latter two require null
operands and reason. Reasons for observed stages are local identifiers, not
invented model reasoning. Actual trace production and CLI pagination belong to
their downstream implementation beads.

## Statistics envelope

`sr stats` reports what the local ledger can establish about turns already recorded.
It reads; it never ranks, never contacts a provider, and never writes. An absent or
unreadable ledger is a typed storage failure, never an empty report: "there is nothing
to read" and "nothing happened" are different claims and must not share an output.

The envelope carries `as_of_unix_ms` and `since_unix_ms`, both Unix milliseconds, so a
report always states the window it chose. The upper bound is wall-clock time; the
monotonic entry clock is not a timestamp and a window derived from it excludes every
stored record. `--since` accepts a duration (`30m`, `24h`, `7d`) or an ISO timestamp,
and an unparseable value is a usage error rather than a silently widened window.

`turns` counts `total_evaluated`, `emitted_suggestions`, `valid_abstentions`,
`muted_or_suppressed`, `operational_failures`, `explicit_requirements`, and
`in_flight_or_killed`, with the same measures per channel under `by_channel`. Channels
keep separate denominators: a shadow-hook turn and a CLI turn are not averaged
together. A turn recorded before its first provider send and never completed is counted
only as `in_flight_or_killed`. It is not an operational failure, because no provider
outcome was ever observed; it is not muted, because no output existed to withhold; and
an invocation still running is indistinguishable from one that was killed, so both
share that one count rather than being separated on a guess.
`failure_causes` partitions `operational_failures` into `{reason, count}` rows keyed
by the recorded error kind, most frequent first. `credential-absent` (no key in the
invoking environment) stays apart from `authentication` (a key the provider rejected)
and from provider or network outages. A turn delivered twice is one row: a later
delivery replaces a failed one, which delivered nothing, but never a delivery that
produced a decision, and the attempts of both deliveries stay attributed to the turn.
A hook turn that fails after its payload parses but before context capture (overlay,
session mismatch, branch resolution) is still one `unavailable` row, with
`agent_branch = "unresolved"` and event id `pre-context-<prompt_id>`, so a failing
redelivery is not a second turn. The prefix keeps it apart from the full row a later
successful delivery writes. Without a `prompt_id` the row is keyed to the invocation
and a redelivery counts again. A failure at the work deadline is still recorded: the
failure row alone may use half of the cleanup reserve. Two kinds of invocation still
record no row: one whose payload never parses (it has no turn identity), and one
starved past its own total deadline (there is no time left to write without risking
the harness's outer timeout).

Those are measured rather than declared. After validating arguments, configuration
and the deadline, and before it reads stdin, `sr hook claude`
appends one fixed-size record (a Unix time and a random token; no content or
identity) to an owner-only counter beside an existing ledger. It does not count under
`--no-ledger` or `--no-persist`, for help or invalid invocation configuration, or
where no ledger exists. Counter failures are silent, and it stops appending at
1 MiB. `hook_entries` then compares
`counted_at_entry` with the hook-channel turns (`shadow`, `advisory-hook`)
`recorded` over one span. `non_turn_deliveries` counts invocations that were a
background-task notification Claude delivered inside a turn already under way: the
payload repeats the running turn's `prompt_id` and its prompt is the
`<task-notification>` text, so it is not a turn, and the hook neither ranks it nor
records a row for it. `unrecorded` is `counted_at_entry - recorded -
non_turn_deliveries`, not below zero. The
span runs from `counted_since_unix_ms`, the later of the window start and the
counter's oldest entry, to `counted_until_unix_ms`, one minute before `as_of`,
because an invocation that entered later may still be running. `counter_full` marks
the counts as lower bounds, and `unreadable_entries` counts records left out as
malformed. A redelivered turn is two invocations and one row, so it adds one to
`unrecorded`. `unrecorded` is therefore an upper bound on sr's own unrecorded
failures, not a count of them, and an availability report must present it as a bound.
`hook_entries` is absent, never zero, when nothing has been counted.
`sr ledger prune` and `sr ledger clear` apply the same cutoff to both counters and
report `hook_entries_pruned` or `hook_entries_cleared`, summed over them; `null` means
a counter could not be aligned with the rows.

`latency` reports `measured_turns`, `mean_ms`, `median_ms`, `p95_ms`, `p99_ms`,
`min_ms`, `max_ms` over finished turns, including operational failures, plus
`excluded_unfinished`. An unfinished turn's recorded duration is a placeholder,
not a measurement of a fast turn. The two counts sum to `turns.total_evaluated`.
Tail percentiles use nearest rank; the median preserves the upper middle sample
for an even count. Duration fields are zero when `measured_turns` is zero.

`latency_by_channel` contains `{channel, latency}` summaries in channel-name order
over the same snapshot and time window. It includes channels with only unfinished
turns, so a CLI sample cannot hide a missing shadow-hook measurement. Channel
counts sum to the aggregate counts. These are recorded ranking durations, not
end-to-end process measurements: cold-start/TLS strata and memory were not recorded
and cannot be reconstructed from the ledger.

`observations` separates evidence states (`observed_loads`, `attempted_loads`,
`censored_observations`) from attribution (`attributed_loads`, `unattributed_loads`),
because whether a load happened and whether it can be tied to a recommendation are
different questions. `observation_coverage` and `suggestion_adoption_rate` are absent
rather than zero when their denominators are empty, and `caveat` is always present:
observed adoption is not task success, since a recommendation can cause the load that
appears to vindicate it.

`observation_coverage` divides attributed loads by observed loads collected in the
report window. `suggestion_adoption_rate` instead divides distinct adopted emitted
suggestions by `turns.emitted_suggestions` in that same emission window. A suggestion
counts once even when several of its skills, or the same skill repeatedly, are
loaded. Adoption requires a successful attributed load collected at or after its event
and by the report's `as_of` time, with matching workspace/session/branch and an
unexcluded returned candidate (rerank for ranked, wide for explicit). A ranked
Claude hook presents only its first skill, so a runner-up cannot earn adoption
credit. Explicit lists and CLI rankings can present multiple skills. Loads of
older suggestions remain in the raw load counts but do not inflate the current
emission cohort's adoption. Historical attribution rows are not rewritten, and
these checks do not establish missing agent/turn or historical content provenance.

`judgments` reports `useful`, `harmful`, `neutral`, `distinct_judged_events`,
`label_coverage_rate` and `useful_ratio_in_judged`. Label coverage divides distinct
judged emitted suggestions by `turns.emitted_suggestions` in the same event window;
repeated labels count once, and judgments of shadow or abstained turns remain in
the raw counts without inflating this emission cohort's coverage. Label coverage
is absent when there are no emitted suggestions. The useful ratio is absent when
there are no judgments; a defined ratio with a zero numerator is zero.

`provider` reports attempt counts by settlement (`completed_attempts`,
`failed_attempts`, `unknown_attempts`), the token totals that are actually known, and
`unknown_usage_attempts` alongside them, so a total is never mistaken for a census. An
attempt whose settlement was never observed is `unknown`, not failed. `cache_served_events`
and `cache_hit_rate` cover only finished turns: a turn killed before admitting an attempt
has no attempt rows either, and counting its absence as reuse would inflate the rate.
`cost_per_useful_suggestion` is a string that either carries a figure or says why it
cannot, and it is computed over the judged cohort's own attempts only. Where the cohort holds
attempts whose usage the provider never reported, `judged_cohort_unknown_usage_attempts` counts
them and the figure says it is a lower bound: those attempts were paid for and contribute nothing
to the sum, because nothing about their cost is known. A floor presented as a measurement is the
same error as a zero presented as one. A turn served from a
response another turn paid for owns no attempt, so `judged_turns_served_from_cache` counts how
many judged turns were in that position: where a figure is still computable it names them as
excluded, and where every judged turn reused a response the figure is declined rather than
reported as zero. Zero would say a useful suggestion cost nothing, when what happened is that
the spend belongs to a turn outside the cohort — and attributing it inward would report the
same tokens twice as soon as the paying turn is judged too.

`retained` describes retention, not the window: a window wider than the retention period
counts turns that retention already considers expired, and reports them under
`expired_events` rather than dropping them from the counts. A recorded turn and a turn that
will survive the next maintenance pass are different facts.

`retained` reports what retention still holds, and `by_skill` appears only with
`--by-skill`. Per-skill output reports appearances, loads and labels, and deliberately
no rate: one transcript cannot say what the agent would have done unprompted.

## TUI session receipts

`sr tui` emits the bounded `sr.tui.v1` session receipt after terminal restoration.
Historical mode keeps `historical: true` and `actionable: false`; headless scripts
do not change terminal state and report `terminal_state_restored: null`.

Explicit `sr tui --live` uses `mode: "interactive-live"` and `historical: false`.
Its default outcome has `selected_skill: null` and `actionable: false`.
`actionable: true` and `selection_revalidated: true` require fresh local explicit
resolution of the selected skill's exact ID, invocation name, and revision under
the current pinned source identity and policy. Selection makes zero provider
requests and does not execute a loader. It reports the fresh explicit decision,
with null model score, fit, and confidence; old model estimates are not attached
to a manual choice. A same-session new turn can preserve an otherwise valid
local choice; a different session, agent, branch, or explicit exclusion cannot.

`decision`, `reason`, `phase`, `needs_skill`, `choice_confidence`,
`context_complete`, `freshness`, and `candidates` describe the current displayed
generation. Missing measurements remain null. Optional `distribution` contains
the known none probability, omitted rank mass, and wide/rerank probabilities for
at most five displayed candidates; it does not claim a complete full-roster
distribution. Refresh, unavailable results, and explicit selection discard stale
advice and distribution evidence.

`active_generation`, `refreshes_started`, `refreshes_completed`, and
`discarded_generations` make refresh handling explicit. Repeated requests
coalesce; starts remain at least 5,000 ms apart, and watch waits at least that
interval after a completed refresh. Local selection checks are excluded from
the ranking-refresh counts. The viewer has a user-controlled lifetime while
each rank and selection operation gets a fresh bounded invocation deadline.

`usage` sums observed `requests`, `http_attempts`, `input_tokens`,
`output_tokens`, and `unknown_usage_attempts` across every settled ranking,
including a discarded generation. `missing_receipts` counts absent or incomplete
worker receipts. These totals are lower bounds whenever `complete: false`;
missing observations are not zero-cost evaluations. Selection has network and
persistent stores disabled and adds no model usage.

`termination_reason` distinguishes selection, quit, interruption, terminal
failure, and runtime-cleanup timeout. `terminal_state_restored` and
`runtime_drained` report observed cleanup separately. A failed cleanup clears the
selection and withholds actionability. `loader_executed` is always false. Live
ranking ledger rows use channel `tui`; screen display and manual selection do
not mark those rows as injected into an agent.
