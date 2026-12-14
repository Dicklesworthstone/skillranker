# Changelog

## Unreleased

### Added

- `CLAUDE_CONFIG_DIR` selects one personal Claude profile consistently across
  session discovery, personal skill roots and settings, roster inspection,
  evaluations, and hook installation/removal. Explicit invalid profiles cannot
  fall back to another account's state. Project roots keep their own scope,
  diagnostics identify the profile source, and unrelated harness inputs remain
  independent of Claude profile settings.
- `sr gaps --replay-case FILE` accepts repeated private saved cases and derives
  gap observations from recorded stage measurements, with original capture-time
  expiry, provenance, missing-evidence counts, and synthetic-case exclusion.
  Batch reads preserve replay validation and enforce one aggregate byte budget.
  Opt-in case capture now keeps the redacted request for local retrieval failures
  that exit before the provider stages.
- `sr gaps --examples FILE` connects suspected gap metadata to explicitly supplied,
  expiring request excerpts. Bounded local Quill lookup reports related examples,
  lexical clusters, unclustered cases, and optional current skill neighbors from
  an authorized `--roster FILE`. Full-field redaction precedes indexing and
  excerpts; missing, expired, unmatched and degraded evidence remain visible.
  The analysis makes no provider calls and retains no text by default.
- `sr eval --online --complete-stages` collects real rerank evidence below the
  production gate under the existing request and runtime caps. Reports separate
  measurement completeness from the gated decision, retain supplemental costs
  and failures, and stop scheduling after authentication or consent failures.
  Opt-in replay archives support lower-threshold calibration without inventing
  missing responses; original low-need replay remains complete when an optional
  supplemental response is absent. Ordinary ranking and hooks keep their
  existing call pattern and deadline behavior.
- Bare `sr` and `sr rank` can explicitly select among this workspace's local
  sessions through a foreground terminal. The bounded chooser supports pages,
  cancellation, and the existing invocation deadline while keeping source stdin
  and machine-readable output separate; hooks and library calls remain noninteractive.
- Self-contained Codex paginated rollouts now support canonical user requests,
  native turn/item ownership, assistant and tool context, defensive status
  updates, late completions, and readable compaction. Exact repeated snapshots
  preserve ranking and observation identity. Canonical tool success is recorded
  separately from unknown model-consumed revision and temporal adoption. Legacy
  lifecycle boundaries and late receipt handling also protect attribution.
  The manual source contract is `rollout-jsonl-2`; configured roster authority,
  complete source history, and explicit unsupported-history refusals remain.
- Claude native records now preserve every tool invocation/result block and
  associated prose with stable projected identities. Snapshot and hook readers
  share the projection, admit whole physical records within event bounds, and
  keep parallel call associations through their source carriers. Parser-5
  observation/cursor namespaces preserve older rows without reinterpreting
  partial tool evidence; source-record watermarks advance through metadata-only
  stretches without skipping unprocessed blocks.
- Native observation attribution now ends at the next user/task/lifecycle
  boundary and requires ordered source invocation and confirmation evidence.
  Loads remain observable when adoption is unknown. Delayed confirmation cannot
  credit an earlier turn, provisional credit is cleared if its proof no longer
  holds, and equal-time emissions cannot choose an arbitrary winner.

- Explicit self-contained Codex legacy rollout input for ranking and observation
  with `--harness codex --transcript FILE --roster FILE`. The reader uses canonical
  user events, replays supported rollback and compaction, preserves tool
  namespaces, and requires exact durable MCP receipts for successful load proof.
  Configured-root roster authorization, complete-history admission, separate
  native identities, and idempotent observation upgrades are enforced.
  Externally based, inherited, and unsupported lifecycle histories are refused;
  this manual contract does not claim discovery, hooks, or native qualification.
- Native Claude transcript selection retains proven parallel tool results and
  resolves the main continuation before deriving the current request. Task
  anchoring, rendering, load evidence, and hooks reuse that resolved branch and
  compaction epoch. Sidechains cannot replace the main request, ambiguous forks
  are refused, and bounded ranking reads retain the newest complete records.
  Observation preserves its physical cursor independently of filtered context.
- Opt-in replay capture freezes the complete learned-prior aggregate used by a
  ranking before inference. Calibration export now carries this evidence into
  schema-3 baselines, validates each scored revision and delta, and rejects mixed
  snapshots without reconstructing priors from rounded scores or the mutable
  active store. Legacy captures remain replayable. Prior evidence stays local
  and is excluded from provider requests.
- Calibration input schema 3 freezes the active baseline policy and, when used,
  its complete learned-prior snapshot. Successive promotions compare against
  that baseline, keep new training evidence separate, and can retain baseline
  priors for threshold changes or promote a prior-only improvement. Apply checks
  both active settings and the exact baseline prior digest. Replay export freezes
  a unanimous recorded scalar baseline and rejects mixed or unreconstructable
  learned baselines; schema-1/2 inputs retain their default-baseline semantics.
- Explicit Pi Rust JSONL v3 input for ranking and observation through
  `--harness pi_agent_rust --transcript FILE --roster FILE`. The reader follows
  selected native ancestry, joins tool calls/results, handles compaction and
  durable rewind, and omits thinking/media/advisory text. Complete snapshot proof,
  explicit configured-root roster authorization, and separate native ledger
  identities preserve workspace, session, branch, and lifecycle scope. Observation
  rereads bounded snapshots to detect header-only branch switches; incomplete
  attribution is refused. The manual reader does not claim hook or live-harness
  qualification.
- `sr eval --description-overlay FILE` compares source-hash-bound description
  edits against original descriptions on a fixed independently judged cohort.
  Both arms receive disclosure previews and fresh, separately fingerprinted
  requests under the shared budget. Reports retain failed attempts and unknown
  arms and expose coverage, false suggestions, cost, disclosure, and full-cohort
  loss differences. Skill files remain immutable; the experiment does not alter
  normal ranking, hooks, or promotion gates.
- Schema-2 sequential monitors bind each prospective epoch to its endpoint,
  task-family unit, rubric, baseline, candidate policy, learned-prior evidence,
  model, population, schedule, and adjudication policy. Changes require a fresh
  epoch and alpha allocation; policy promotion checks the actual baseline,
  candidate, and canonical trained-prior identities. Legacy histories remain
  replayable as unmonitored evidence and upgrade only through an explicit bound
  restart, preserving their original traces, spent alpha, and alarms.
- `sr eval --calibration-output` prepares a directly consumable calibration artifact
  from a complete independently labeled frame and frozen replay evidence. The
  export verifies original candidate sets, roster revisions, outcomes, and source
  events; preserves unknown measurements and operational failures; and publishes
  a private file without clobbering another export. Preparation never tunes a
  policy or scores the holdout. Corpus frame exports retain explicit near-miss
  annotations for this workflow.
- Ranking retains validated need, phase, context completeness, and all measured
  rerank fits for coverage analysis, including low-fit abstentions. `sr gaps`
  consumes those measurements and counts missing evidence by field. Ledger
  schema 3 captures the evidence atomically with its outcome, preserves the first
  completed delivery, replaces failed retries as a unit, and retires evidence
  with its event. New ledgers start at the current schema; existing ledgers use
  explicit migration with the existing backup and generation checks. Historical
  unknowns are never backfilled from a ranking decision.
- An optional FrankenTUI viewer opens on the controlling terminal, keeps JSON
  output separate, and supports bounded historical refresh, five-second watch,
  resize, evidence inspection, and terminal restoration on exit or interruption.
  Refreshes remain pinned to the chosen workspace, session, and agent branch.
- An offline corpus-to-frame exporter connects validated adjudicated primary
  cases and explicitly recorded outcomes to `sr eval`. It preserves failures
  and unknown judgments, checks case/roster/split bindings, and publishes private
  files without overwriting existing targets. Export integrity is separately
  verifiable; preparing a frame does not establish a relevance or rollout gate.

### Fixed

- Pi and Claude observation writes now retain source-generation checks through
  the ledger transaction. Claude verifies its attribution head and consumed
  historical delta while allowing later appends; Pi retains active-generation
  semantics. Changed captured bytes or replaced files roll back observations
  and cursor advancement together. Ranking freshness behavior is unchanged.
- Shadow and advisory-hook outcomes now have distinct stable identities for
  the same source turn, preserving existing CLI feedback IDs and TUI identities.
  Emission recording verifies the exact retained decision and every candidate's
  revision, scores, rank, and exclusion evidence; conflicting retries retain
  paid attempts but report the new outcome as unrecorded. Delivery proof
  uniqueness is scoped by channel, with conservative legacy-proof checks.
- Calibration promotion now checks the effective managed policy across user,
  project, and environment precedence. Masked selected values and incompatible
  effective baselines are refused before policy or prior publication; previews
  disclose configuration compatibility separately from statistical eligibility.
  Project-file changes invalidate publication, retries recheck current masks,
  and rollback preserves original user values while reporting their effective
  result under the current overrides.
- Hook installation and removal verify private backup paths and keep writes
  bound to the admitted directory descriptor. Unsafe ownership, permissions,
  symlink components, and absent backup roots fail before settings replacement.
  Lock acquisition is nonblocking and rejects nonregular, symlinked, hardlinked,
  or shared-writable files while preserving safe older locks.
- Independent Fits questions now receive the same bounded, redacted skill body
  or selected passage as the detailed comparison. Body-only capabilities and
  restrictions reach the eligibility gate; request-budget trimming keeps both
  questions consistent. The rerank question policy advances to v2 so earlier
  cached answers cannot stand in for the expanded evidence.
- Enabled learned scoring now requires usable, private, current-policy prior
  evidence that predates the invocation. Corrupt, empty, inaccessible, linked,
  or future-dated snapshots cannot revive stale legacy evidence or silently
  substitute neutral scores. Bounded reads use the invocation's filesystem
  worker and deadline; final publication rechecks both contents and source.
  Explicit/local decisions and intentionally stateless modes remain available.
- Calibration promotion requires complete inference evidence and checks the
  current provider and requested model, including environment overrides, before
  installing policy settings or priors. Missing evidence remains previewable
  without promising promotion. Revision receipts bind subsequent retries to the
  original inference evidence while older receipts remain usable for rollback.
- Overflow retrieval retains and indexes frontmatter aliases, allowing a skill
  to enter a large-roster candidate set when the request uses its metadata alias.
  Search aliases remain separate from authorized callable names and exact skill
  resolution, stay within the shared indexing bounds, and remain private in debug output.
- Legacy combined tool messages retain validated diagnostics through overflow
  retrieval. Conflicting call IDs now carry unknown status into provider context,
  including mixed legacy and dedicated records, while raw message copies remain
  excluded from tool disclosure. Regression coverage checks the actual production
  and evaluation request as well as privacy, excerpts, and scope isolation.
- Ranking reads cached wide and rerank responses from one SQLite snapshot,
  avoiding unnecessary provider refreshes after unrelated session or lease writes.
  Cached pairs must agree on requested and returned model identities as well as
  the exact shortlist fingerprint and freshness. Incompatible pairs produce an
  offline cache miss or refresh both stages together; generation and clock fences
  remain in force.
- Overflow retrieval now associates tool events before filtering diagnostic
  history. Real user turns retire name-only pairs even with missing or reused
  turn labels; active-leaf inputs preserve the current prompt as a local barrier.
  Exact call-ID collisions survive windowing until compaction, while user and
  lifecycle payloads cannot become diagnostics. Valid completed pairs retain
  their existing recency, privacy, and lifecycle limits.
- Completed single-flight leases now preserve a rival refresher's live
  ownership. A follower that loses refresh joins the normal bounded wait and
  exact-cache lookup instead of issuing duplicate paid provider requests.
- Native Claude, Codex, and Pi ranking now revalidates its captured transcript
  generation before publishing a decision. New completed activity, rewritten or
  replaced input, compaction, and changed native branch/rollback state supersede
  stale ranked, abstained, explicit, and cached results while retaining provider
  usage. Bounded unfinished writes and one identity-proven Claude hook prompt
  flush remain supported under the original deadline; private source witnesses
  never enter provider input or persisted context.
- Evaluation metrics now retain operationally unavailable cases in their
  independently judged advisory cohorts. Positive/no-match membership no longer
  depends on provider success; explicit and unjudged cases keep their separate
  denominators, and failed requests cannot inflate positive suggestion rates.
- Tool completions with an explicit name must match the invocation associated
  with their call ID. Conflicting receipts retain unknown status and cannot
  establish skill loads or reusable-reference availability. Genuine unnamed
  Claude results remain supported; Pi rejects missing or conflicting tool names.
- Ranking requests now include proven loaded-reference summaries and resolved
  active-task/configuration exclusions through the existing bounded, redacted
  session renderer. Native, supplied, and unknown load evidence keep their
  provenance, including with no-tools/minimal profiles and partial histories.
- `--why-not` now reports already-loaded exclusions only for references that
  admission actually suppressed. Repeatable workflows and stale, unversioned,
  dynamic, or compacted loads retain their real ranking-stage explanations.
- Configured exclusions now use the shared exact binding resolver once. A skill
  with a colliding display title remains eligible, while exclusions by callable
  name or opaque ID still cover every alias of the same physical skill.

- Explicit skill directives preserve case-sensitive invocation names and opaque
  IDs when checking conflicts, including instructions inherited from the active
  task. Distinct names such as `Build` and `build` no longer block one another;
  contradictory instructions for the same exact binding still fail locally.

- Corrective feedback now uses event-specific exclusions, snoozes, and proven
  reusable loads from the full historical roster. Snapshot identities include
  eligibility, and aliases preserve their individual invocation restrictions
  while resolving to one physical skill for judgments. Same-file aliases cannot
  form a correction pair. Legacy snapshots remain readable.
- Explicit alias requests retain their real source revision in output and replay
  capture. Manual-only requests carry their restriction through JSON, table, and
  hook output, omit autonomous load paths, and report malformed output as a typed
  failure instead of panicking.
- Explicit prompt directives ignore Markdown blockquotes, indented code, variable
  length code fences and spans, escaped quotations, and unfinished examples.
  Removing quoted text cannot synthesize a new target. References by both name
  and opaque ID resolve once per binding while preserving conflicting exclusions
  and distinct alias restrictions.
- Historical named skill loads no longer inherit today's roster hash from an
  acknowledgment or an incomplete/stale result. Ranking and observation share
  result-aware resolution: exact historical content can establish the version,
  while unversioned successes retain adoption evidence and remain eligible.
  Complete matched references may contain diagnostic examples without being
  mislabeled as failed loads; actual failed responses remain unsuccessful.
  Diagnostic retrieval also recognizes native dedicated tool invocations while
  excluding user/system records that claim to be invocations. Legacy inline
  message envelopes require both call arguments and a result; an orphan result
  cannot manufacture an invocation, while explicit zero-argument calls remain valid.
- Ranking revalidates the content of references suppressed as already loaded,
  including local all-loaded abstentions and provider-backed outcomes. A changed
  reference body or usage declaration cannot leave the old suppression in force;
  unchanged loaded references still avoid redundant recommendations.
- Overflow retrieval and evaluation's lexical baseline now include recent tool
  diagnostics, allowing terse follow-up requests to find specialized skills from
  actual failures. Selection follows active history and lifecycle boundaries,
  requires completed unambiguous calls, redacts before excerpting, and honors
  no-tools/minimal profiles. Fourteen tests cover selection boundaries and both
  real pipeline query paths without live provider calls.
- Sequential monitoring preserves durable cumulative history across CLI runs,
  retries, corrections, and fresh epochs. It refuses rewinds, changed allocations,
  reused task families, corrupt history, and lost registered state; retains spent
  alpha and historical alarms; and serializes updates with policy promotion.
  Independent tests cover concurrent writers, recovery, state tampering, and
  finite persisted evidence after long harmful sequences.
- Historical inspection reads the selected event's measured need gate, phase,
  and context completeness in the same ledger snapshot as its candidates. The
  terminal and JSON views preserve missing measurements as unknown, reject
  corrupt evidence, and read older compatible ledgers without migrating them.
- Calibration refuses a new promotion when the active managed policy differs
  from the baseline actually evaluated, preserving existing revision retries and
  recovery. A result that only beats the default cannot silently replace a
  superior active policy.
- Calibration preserves missing gate and rerank-sentinel measurements as unknown.
  Actual operational failures still receive loss 2; unobserved successful stages
  remain non-estimable. Export and calibration share the same cohort validation
  without evaluating holdout outcomes during preparation.
- Calibration schema 2 binds every prior judgment to a declared training case,
  family, captured skill revision, policy, label, and optional phase. Evaluation
  cases, future labels, unused bindings, and duplicate source contributions are
  rejected before fitting. Training judgments recorded after their source case
  are included only before the first validation or holdout observation. Reports
  disclose the evidence actually used. Legacy schema-1 artifacts retain threshold
  tuning with detached judgments ignored and nonzero prior weights refused.
- Ranking rechecks the active prior snapshot after final asynchronous roster
  revalidation, then enforces the publication deadline again. A calibration
  change during that final read cannot silently publish an older prior result.
- Historical TUI inspection reads one bounded, retained ledger snapshot and
  requires explicit event selection when sessions or branches are ambiguous.
  It preserves unknown measurements and binds selectable names to the recorded
  skill revision. Empty and abstained results never become sample recommendations.
  Headless inspection requires explicit keys and reports that it leaves terminal
  state unchanged; it cannot pretend to refresh or watch history.
- Learned priors canonicalize bare and `blake3:`-prefixed BLAKE3 digests
  across training, snapshots, and live lookup. Equivalent spellings cannot hide
  duplicate judgments or cells; opaque legacy revision keys and policy isolation
  remain intact.
- Calibration apply preserves immutable original revision and backup files on
  retry. Managed-policy fingerprints retain exact scalar values, and rollback
  still reads legacy receipts while detecting small conflicting edits. Apply and
  rollback serialize cooperating writers, check configuration conflicts before
  prior changes, and recover known interrupted states without accepting unrelated
  policy or prior changes. The two files remain separate crash boundaries.
- Claude hook redelivery recognizes a recorded prompt through native `promptId`
  even when its transcript UUID differs. The bounded in-memory context retains one
  stable prompt identity without rewriting the transcript; ambiguous associations,
  malformed IDs, and tool/injected metadata cannot impersonate the prompt.
- Coverage-gap reports keep missing need, fit, and context evidence unknown,
  separate prospective proposals from historical outcomes, and exclude conflicting
  negative judgments. Ledger queries use a bounded retained-history snapshot and
  report storage failures and truncation; supplied inputs and output have explicit
  resource limits. Oversized evaluation inputs return the documented input exit code.
- Live ranking applies configured phase weights to the full validated phase mass
  of each skill's distinct declared phases. One pinned prior snapshot supplies
  both live scoring and saved replay inputs; a prior change during inference
  withholds the superseded recommendation while retaining provider usage.
- Calibration validates complete rerank distributions, explicit eligibility and
  stage evidence, numeric bounds, and unique skill/prior identities before policy
  promotion. It uses the production scoring implementation and refuses shortlist
  changes that the recorded answers cannot evaluate. Calibration uses the same
  pooled prior policy as live ranking, rejecting incompatible prior experiments
  while retaining threshold tuning for historical evidence.
- Queued blocking work rechecks cancellation and its work deadline before
  starting filesystem, regex or SQLite callbacks. Work that already started
  still drains, and late results remain withheld.
- Offline corpus, export and paired-cohort preparation reject invalid JSON
  whitespace and escaped unpaired surrogates, including unused metadata and
  object keys. Evaluation case, label and live-case imports also reject non-JSON
  edge whitespace and duplicate keys with equivalent escaped spellings. Their
  decoded-key checks now use the existing shared JSON decoder. Valid JSON
  whitespace and Unicode remain supported.
- Claude's first prompt now reaches ranking even when the harness has not yet
  created its workspace transcript directory. Absence is checked without
  widening transcript-read authority or creating native files.
- Paired-cohort freezes now bind the agent, selector and adjudicator registry.
  Changed participants fail validation; older unbound artifacts retain observed
  counts without a confidence-bound claim.
- A final CLI timeout now discloses when its returned outcome could not be
  reconciled with a prepared ledger success. The diagnostic preserves usage
  and bounded warnings without overwriting another delivery's durable record.
- Product e2e reports reconcile summary counts with individual test results
  and require each target to run tests. Missing result lines, empty targets
  and ambiguous test names can no longer produce a passing complete-suite report.
- Runtime shutdown drives owned cancellation before bounded thread teardown.
  Timely rankings retain their completion timestamp across a delayed CLI
  continuation; genuinely late work remains withheld.
- Product coverage now includes the five recent boundary repairs and references
  current production cache tests. Catalog validation catches undeclared ignored
  tests before execution.
- Successful ranking also reports unconfirmed optional ledger finalization when
  storage is busy or unavailable, preserving advice and measured provider usage.
- Replay keeps missing fits unknown, uses only locally admitted shortlisted fits
  for abstention reasons, and preserves live shortlist order for floating-point
  reductions. Frozen imports validate stage order, rerank size and chosen
  probability projections; each local policy weight is checked independently.
- Success-ledger recording follows fallible result preparation and required case
  export, so export failure records the unavailable outcome with incurred usage.
  Failure finalization uses its existing bounded clock budget and reports
  unconfirmed recording without replacing the original failure or usage.
- Legacy replay preserves declared roster coverage and retrieval provenance; a
  captured Quill subset is no longer reported as a complete roster.
- Private replay capture uses case schema 2 (legacy cases remain readable)
  and retains versioned frozen logical requests, full
  validated responses, final provider wire requests and option maps, complete local binding membership, actual
  eligibility verdicts and numeric adjustments. Replay checks artifact consistency
  and the computation/numeric profile before claiming exact parity. Legacy inputs,
  additional redaction, missing gates/stages and incompatible profiles are explicit.
- JSON import preserves floating-point bits through serialization/deserialization,
  including gate values that otherwise changed by one ULP and invalidated a case.
- Replay rejects duplicate fit definitions and preserves workflow/unknown-kind
  eligibility. Legacy loaded-reference suppression requires an available matching
  revision. A partial policy comparison now reports partial status in its JSON
  envelope; a matching decision label alone no longer passes the parity gate.
- `sr rank --save-case` redacts explicit request text and candidate descriptions
  before retaining them, including before truncating the prompt summary. Both
  explicit and provider-backed cases record wall-clock milliseconds in
  `local_evidence.as_of_unix_ms`; they previously recorded process elapsed time.
  Serialization and export use the invocation's completion checks, withholding
  late success, and reported latency includes export work. Serialized bytes,
  including JSON escaping, are capped before growing the capture buffer.
- `sr rank` preserves measured and unknown provider usage when work or cleanup
  exceeds the deadline. Existing failures keep their complete receipts; late
  successful decisions become timeouts without suggestions.
- `sr rank` reads configured `roster.roots` as `sr roster` does. Their
  skills can be suggested or requested, are reported as unverified, and rank
  below Claude's own directories. Previously a configured skill was listed
  by `sr roster` but invisible to rank. A session from a harness other than
  Claude Code is now refused (`unusable-roster`, exit 5) unless it supplies
  `--roster`, instead of being ranked against Claude's skills.
- The response cache and single-flight leases now also key on where a
  session came from (native transcript, normalized import or cass), its
  producer, its agent and the active native branch. Identical redacted
  requests from different producers, agents or forks of one session could
  share a cached answer; a normalized import can no longer join a native
  session's cache by reusing its IDs.
- `sr rank` accepts Jev Choice distributions whose total is within 0.1 of
  one and renormalizes them, keeping the raw values. The live provider
  returns totals such as 0.99 for large Choices, and the previous 1e-4 bound
  rejected every such answer, so live ranking of large rosters failed.
- `sr rank` on a Claude transcript ranks the latest prompt the user
  submitted. Claude also writes `user` records nobody typed: injected meta
  content, compaction summaries, task notifications, interrupt markers and
  local command output. About one real session in six ended with one, and
  rank took it as the request. Such records are now kept as context only.
- A Claude transcript read only in part now says so. Reading just the
  bounded 2 MiB tail sets `quality.history_windowed`. An unfinished last
  record, unread backlog, oversized or duplicate-key records, or tool results
  whose invocations the read window does not explain set `quality.source_gaps`
  and make `context_quality` `partial`. These were reported as complete, and
  `source_gaps` was never set.
- `sr rank --transcript` no longer gives every native transcript the same
  session identity. Two sessions with identical content could share a cached
  response, and the latest request was sent to Jev twice, once as the request
  and again as history. The current request now keeps its native event
  identity. A transcript that does not attribute itself to a session of this
  workspace keeps its cache and single-flight namespace private to that run.
- `sr rank` honors `--timeout-ms`, `SR_TIMEOUT_MS` and trusted
  `ranking.timeout_ms`. The deadline still runs from process entry. Before
  this fix every rank used the 3,000 ms default, whatever was configured.
- Concurrent identical `sr rank` runs share one provider evaluation even when
  they open a new cache at the same moment. A run that met SQLite busy while
  opening the response cache or the lease store, or while reading the
  leader's lease, used to send its own evaluation. It now retries briefly
  within its budget, and a failed lease read no longer ends a follower's wait.
- User exclusions reach every rank path. "Don't use skill X" in the prompt
  or in an earlier turn now removes X before any provider request. A request
  for a skill that is also excluded, by configuration or directive, is refused
  as a conflicting directive (`unresolved-explicit`, exit 5), not granted.
- `sr rank` retries transient provider failures (429, 5xx, connection errors)
  within one per-invocation allowance of two logical requests and four HTTP
  attempts. It honors `Retry-After` and the entry deadline, and never retries
  authentication or invalid answers. Trusted policy is re-authorized before
  every attempt, retries included. Each rank had made exactly one attempt per
  stage with no allowance.
- A rank failure after its input is admitted is a full `unavailable` decision.
  This covers a superseded policy, withdrawn consent, a roster change, a
  timeout and a provider failure. The decision keeps the stages that ran and
  every request, attempt and token already incurred. An attempt that started
  but returned no usage is counted as unknown usage, not zero.
- `sr rank --offline` with no cached result reports `cache-miss` (exit 11), as
  documented, instead of `network-denied`. Provider admission uses the shared
  admission check for both stages.
- `sr rank` discovers and revalidates Claude user skills in
  `$HOME/.claude/skills`, as `sr roster` does. It had looked under the
  configuration root, so personal skills were invisible to ranking.
- Rank decisions report what actually ran. Abstentions after a wide or rerank
  call carry their real usage, stage estimates and returned models instead of
  zeros and nulls. Ranked output reports real candidate counts, digests of the
  evaluated candidate sets rather than fixed placeholders, and the provider's
  returned model next to the requested alias.
- Withdrawing trusted network consent before a pending send refuses it as
  `network-denied` (exit 8), as documented, rather than `superseded`.
- `sr rank` reads `--context`, stdin and `--roster` as bounded regular files:
  an oversized context is `oversized-input`, and a FIFO, device or symlink
  leaving its directory is refused with a typed error instead of blocking or
  being read. The trusted `context.profile` and configured ranking weights now
  apply (both were hard-coded), every effect restriction comes from the effect
  gate, and the wide request fingerprint binds the exact request bytes and
  effective endpoint under a fresh random key rather than a fixed one.
- Scoped roster authority withholding to affected invocation names and continue
  past per-file read errors during Claude plan resolution (`sr-fzia`). Individual
  malformed or escaping skill files now withhold authority only for the callable
  names they could claim, leaving the remaining valid skills advisory and
  inspectable, while unknowable layouts and root-level failures remain globally
  withheld.
- Several test fixtures keep their temporary trees after the run. They named
  them only by process ID and a counter, so a reused process ID on a build
  worker could pick up an earlier run's tree. The names now include a
  timestamp, and the trees are created exclusively.
- Matrix source-reference validation rejects unittest methods overwritten or
  deleted in the class body instead of counting their earlier declarations as
  test evidence. A surviving method still makes the class reference eligible;
  declaration validation remains distinct from an execution receipt.

### Added
- `sr rank --session PATH` ranks an exact cass session. It needs no setup:
  `sr` finds an installed cass 0.8.0 in the standard bin directories, uses
  cass's own database (or `CASS_DB_PATH`), and computes the binary's digest.
  The path must be a session cass records for this workspace, and its agent
  decides the harness. It was refused as unavailable before.
- Bare `sr rank` discovers the workspace's Claude Code session under
  `$HOME/.claude/projects` and trusted-user `context.transcript_roots`:
  - A transcript counts only when its own records name this workspace as
    their first working directory and carry its file name as the session ID.
  - One session is used and disclosed as `discovered-session`. Several
    sessions need `--latest` (now accepted), which picks the one with the
    latest recorded activity and discloses it as `latest-session`. No session is
    `missing-session`.
  - An explicit `--transcript` with the same attribution gets a durable
    session identity, so its exact repeats are served from the cache.
  - An unreadable or unresolved transcript makes discovery incomplete rather
    than being skipped. A stub Claude leaves with only session metadata and no
    working directory, read in full, is not a session and blocks nothing.
- `sr rank --dry-run` prints a non-actionable `preview` artifact:
  - the exact redacted wide request a matching `--no-persist` run would send,
    with its byte count, disclosure receipt and effect receipt; or
  - the local decision (explicit, abstain or unavailable) that ends the run
    before any request.
  `--dry-run --shortlist-ids ID,...` also previews the rerank request for a
  supplied shortlist. Dry runs were reported as an `abstain` decision carrying
  only the request size.
- `sr rank` keeps an exact response cache in the owner-only platform cache
  directory. An identical request in the same session is answered without
  contacting Jev, with zero new usage, for up to ten minutes; `--offline` can
  serve a complete cached pair. Fingerprints use a random key kept in the
  store. The cache never crosses sessions, and a cached wide answer is never
  paired with a fresh rerank. `--no-cache`, `--no-persist` and `--dry-run`
  never touch it. The cache store schema is now version 2; a version 1 store
  is refused and ranking continues uncached.
- `sr capabilities --json` prints this build's capability registry
  (`sr.capabilities.v1`): every command as implemented or planned, flags
  refused until their phase, adapter evidence, schema versions, features,
  limits and exit codes. The foundation document and `limits`/`ErrorKind`
  supply it. Planned commands are refused, `rank --save-case` is refused until
  P5, and bare `sr` now ranks as documented.
- A catalog-driven product e2e runner, `scripts/e2e/product.sh`, runs any
  suite in `scripts/e2e/product/`. A complete run may leave ignored only opt-in
  tests the catalog declares with a reason. A test's own `--exact` child run
  neither counts as a target nor rescues a failure. The roster suite now uses
  the same runner.
- Product e2e case evidence. `scripts/e2e/product/roster.json` maps each P2
  e2e case to the real Rust tests that establish it. `scripts/e2e/product_cases.py`
  checks the mapping against the sources and the contract matrix, and evaluates
  each case from the actual test log. The roster suite now runs Quill-query,
  local-inspection and P2 gate targets too, and it passes only if every case
  passes. `tests/p2_gate.rs` checks that every admitted option maps to a
  currently authorized file whose bytes match the record. An import test shows
  that importing a roster changes nothing on disk. Stale P2 matrix test
  references now name the tests that exist.
- `sr doctor` readiness report: configuration validity with a policy
  fingerprint, roster counts and causes, key presence (never "verified"),
  network consent, transport evidence state, ledger and hook mode. Each is
  reported separately, with one next step per failed check and no request,
  installation, migration or state write. `sr doctor --config` now includes the
  policy fingerprint. Only a valid configuration has one. Historical transport
  evidence is invalidated by any change in version, runtime, endpoint, model or
  timeout. No live check writes it yet.
- Central `effects::EffectGate`. One validated set of effect flags now derives
  the context source policy, response-cache, ledger and runtime-state access,
  history availability, network consent and a printable effective-mode
  receipt. A disabled ledger reports history as withheld (unknown), not empty.
  Tests observe cache files, cass child starts and loopback provider sockets
  for every valid flag combination. No shipped command consumes the gate yet.
- Shared bounded configuration loading and effective-policy file refresh through
  `cli::ConfigFiles`, retaining invocation CLI/environment overrides and typed
  receipt comparisons. CLI precedence and real-file refresh cases are exercised;
  rank admission/publication integration remains pending.
- Optional local `context::signals` collection: bounded allowlisted filenames
  and trusted executable presence, safe Git 2.36+ status with fsmonitor disabled,
  private relative paths, omission counts, and a 250 ms stage budget. No tool
  probing, network calls, or provider/CLI integration is added.
- Pure `context::parse_normalized_context` decoding with a 1 MiB input bound,
  depth-64 JSON validation, duplicate-key and definition rejection, and fixed
  diagnostics. Parsed identities and paths remain local declarations, not
  filesystem, network, or native-observation authority.
- Owned bounded subprocess execution under `subprocess`: trusted-resolved
  argv executables with canonical-path authority grants, empty-by-default
  environments that reject provider/proxy/loader variables, independently
  bounded pipes, deadline cancellation with Unix process-group kill and
  reaping, and no shell interpolation or detached workers. Requires `nix`
  signal/process support on Linux/macOS; other platforms refuse before spawn.
- Pure TypeSafe Jev Choice/Noul codecs with bounded JSON, duplicate-key
  rejection, exact question/option matching, validated usage and distributions,
  and separate raw versus rounding-normalized probabilities. One consented
  synthetic-content live capture (model jev-1.13.0 at capture time) is recorded
  with provenance; it is a time-bounded wire observation, not a model pin, and
  establishes no transport readiness or ranking gate.
- Standalone bounded secret redaction under `privacy::redaction`, with
  whole-field-before-excerpt scanning, merged-match counts and final JSON
  payload inspection. Pattern/test provenance is recorded in
  [third-party notices](THIRD_PARTY_NOTICES.md). This library boundary does
  not yet establish live ranking or hook integration.

- Rust 2024 package with a pinned toolchain/lockfile, help/version bootstrap CLI,
  identity/provenance types, bounded resource accounting, and frozen evaluation
  fixtures. [Initial verification](docs/verification-p0.md) and the
  [foundation audit](docs/verification-foundation-audit.md) identify the exact
  source and focused checks; they do not certify product ranking.
- Versioned [adapter/capability contracts](docs/adapter-contract.md) and
  [decision, error, trace and report contracts](docs/output-contract.md), with
  synthetic examples kept separate from real-harness or live-provider evidence.
- Pure [configuration and authority contracts](docs/config-contract.md) for
  trusted layers, disclosure restrictions, consent, persistence modes and
  effective-policy revalidation. Filesystem loading and runtime effects retain
  their separate integration gates.
- Bounded offline test runner, sanitized evidence records and phase-specific
  contract coverage scaffolding. These validate the test infrastructure;
  future product cases remain planned until their own execution evidence exists.
- Comprehensive SkillRanker design: live-session context, two-pass Jev ranking,
  local calibration, hook integration, and an inline terminal interface.
- Product and CLI documentation, repository engineering rules, and development
  file conventions.
- MIT License with the OpenAI/Anthropic Rider.
