<div align="center">

# SkillRanker

**The right skill for the next step, powered by Jev-compatible providers.**

A standalone Rust CLI that puts **Jev-compatible providers** at the center of
skill selection: Jev evaluates your agent's live context, compares the available
skills, and estimates which ones fit the next step. SkillRanker supplies the
session integration, local safeguards, and inspectable feedback around it.

**Fresh ranking requires your own credential for the selected provider.**
TypeSafe.ai is the default; Cloudflare-hosted TypeSafe Jev is also supported.

[![License](https://img.shields.io/badge/license-MIT%20%2B%20OpenAI%2FAnthropic%20rider-blue)](LICENSE)
![Rust](https://img.shields.io/badge/language-Rust%202024-dea584)
![CLI](https://img.shields.io/badge/CLI-sr-222222)
![Powered by Jev](https://img.shields.io/badge/powered_by-TypeSafe.ai%20Jev-00897b)
![Runtime](https://img.shields.io/badge/runtime-Asupersync-654ff0)
![Output](https://img.shields.io/badge/output-JSON%20%7C%20hooks%20%7C%20TUI-00897b)

```bash
sr capabilities --json   # Check implemented commands and integrations in your build
sr demo --case useful     # Inspect an offline fixture before connecting a session
sr rank --allow-network   # Rank skills for the selected session
```

</div>

## Contents

- [TL;DR](#tldr)
- [Quick Example](#quick-example)
- [Design Philosophy](#design-philosophy)
- [How It Compares](#how-it-compares)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [Command Reference](#command-reference)
- [Configuration](#configuration)
- [How Ranking Works](#how-ranking-works)
- [Explain And Replay A Result](#explain-and-replay-a-result)
- [Local Feedback And Calibration](#local-feedback-and-calibration)
- [Evaluation, Sampling, And Risk Monitoring](#evaluation-sampling-and-risk-monitoring)
- [Control Requests And Interruptions](#control-requests-and-interruptions)
- [Agent Hooks](#agent-hooks)
- [Inline TUI](#inline-tui)
- [Architecture](#architecture)
- [Privacy And Local State](#privacy-and-local-state)
- [Performance](#performance)
- [Troubleshooting](#troubleshooting)
- [Limitations](#limitations)
- [FAQ](#faq)
- [About Contributions](#about-contributions)
- [License](#license)

---

## TL;DR

**The problem.** A large skill library gives an agent plenty of procedures to
choose from, but choosing is itself a task. Similar descriptions obscure useful
distinctions. A skill that helped at the start of a conversation can be irrelevant
three turns later. Loading a plausible but unsuitable skill consumes context and
can redirect otherwise sensible work.

**The solution.** SkillRanker (`sr`) combines the recent conversation, current
request, workspace signals, and the selected harness's visible skill inventory.
**The selected provider's Jev implementation is the key enabler of the system.**
It first compares the candidates broadly, then reads richer excerpts from a
shortlist and evaluates whether each one fits. Both comparisons include a
real “none of these” option. The result is advisory: the agent follows the user's
instructions and decides what to consult.

For libraries with more than 254 eligible skills, **Quill from FrankenSearch**
narrows the candidates locally before Jev evaluates them. Smaller rosters reach
Jev in full. Explicit skill requests resolve locally before either stage.

SkillRanker does not include a local model. The ranking workflow requires your
own account and credential for the selected provider. Local
retrieval prepares the candidates; **Jev supplies the evaluations that make the
recommendations possible**.

### Why `sr`?

| Need | What SkillRanker provides |
|---|---|
| Evaluate meaning and task fit | The selected provider's typed Jev Choice and Noul evaluations power both ranking passes |
| Choose for the current step | Exact session identity, the newest prompt, recent tool evidence, and project signals |
| Suggest something the agent can load | Harness-aware visibility, override resolution, stable skill identities, and content revalidation |
| Respect an explicit request | Locally resolve a requested skill before probabilistic retrieval or ranking |
| Search a large library | Quill lexical prefiltering from FrankenSearch, admitting up to 254 skills plus a none option to each Choice |
| Separate similar skills | Detailed reranking with bounded descriptions and body excerpts |
| Recognize when no skill fits | Relevance gates, per-candidate fit checks, and sentinel-based abstention |
| Understand a missing suggestion | `--why-not` traces where a candidate was excluded, with thresholds and concrete recovery hints |
| Reproduce a surprising result | Opt-in case capture and offline replay compare compatible local policies without another Jev call |
| Get started without sharing a session | Offline fixture demos and a readiness report identify the next setup step |
| Keep the agent moving | A failed hook recommendation produces a quiet, non-blocking fallback |
| Control interruptions | Silent ordinary abstentions and scoped, expiring snoozes preserve explicit skill requests |
| Bound repeated expense | Optional shared HTTP-attempt allowances and a provider circuit breaker cover concurrent local sessions |
| Review what happens | Usefulness, interruptions, attempts, and cost share a report with explicit label coverage |
| Evaluate within a budget | Offline replay, explicit live-request caps, and reproducible samples with recorded selection probabilities |
| Assess recommendation harm | Controlled comparisons, uncertainty bounds, and optional monitoring across repeated evaluations |
| Control disclosure | Network opt-in, field-level disclosure receipts, a minimal context profile, and separate persistence controls |

The approach builds on the [TypeSafe skill-suggestion recipe](https://docs.typesafe.ai/cookbooks/skill_suggestion).
SkillRanker adds session identity, harness visibility, bounded execution, and a
local evaluation loop. The [comprehensive plan](COMPREHENSIVE_PLAN_TO_DESIGN_SKILLRANKER.md)
explains the full design and acceptance criteria.

## Quick Example

```bash
# See a labeled fixture result without a key, network, or private session.
sr demo --case useful

# Inspect local configuration and the available adapters.
sr doctor --json
sr doctor --config
sr capabilities --json

# Inspect visible, shadowed, and excluded skill records.
sr roster --json

# Preview the redacted wide-pass request without network or persistence effects.
sr rank --context scratch/context.json --dry-run

# Evaluate an explicitly selected conversation.
sr rank --context scratch/context.json --allow-network --json

# Find where an expected candidate was excluded; this adds no inference calls.
sr rank --context scratch/context.json --allow-network --why-not SKILL_ID --explain

# Preview the Claude hook settings change, then apply it.
sr install-hook claude
sr install-hook claude --apply

# Review observations without treating adoption as proof of usefulness.
sr stats --since 7d --by-skill

# Replay a labeled evaluation artifact without making network requests.
sr eval --dataset scratch/evaluation.json --explain

# Inspect description quality and suspected coverage gaps locally.
sr doctor --descriptions
sr gaps
```

## Design Philosophy

1. **Choose for the next action.** The current request matters, as do the recent
   failure, the task context, and the instructions already loaded.
2. **Resolve authority locally.** The user decides what is required or excluded.
   The harness determines what can be loaded. A model answer cannot change either.
3. **Separate preference from applicability.** Winning a comparison is not enough.
   A recommendation must survive fit, visibility, loaded-state, and none-option checks.
4. **Keep evidence inspectable.** Preserve provider estimates and local arithmetic.
   `--explain` exposes computations without inventing model-generated reasons.
5. **Separate adoption from usefulness.** Observing a load is useful telemetry.
   Learning a better policy requires independently judged examples and a holdout.
6. **Bound each evaluation.** Input, discovery, subprocesses, networking,
   retries, persistence, and cleanup consume one ranking deadline. Batch
   evaluation also has explicit request and total-runtime limits.
7. **Stay standalone.** Discovery, parsing, redaction, retrieval, and feedback live
   in `sr`. No skill-manager service or private database is required.

## How It Compares

These are workflow choices, not benchmark rankings.

| Approach | Input to selection | Strength | Tradeoff |
|---|---|---|---|
| Manual selection | Your knowledge of the task and library | Direct control without a ranking service | Requires remembering each skill's coverage |
| Keyword search | A query over names and descriptions | Cheap local discovery | Synonyms and adjacent procedures can be hard to distinguish |
| Load every skill | The full library's instructions | Makes every procedure available immediately | Consumes context regardless of relevance |
| SkillRanker | Exact session, visible roster, and explicit constraints | Evaluates candidates and can abstain | Fresh Jev evaluations require authorized network access |

SkillRanker recommends procedures. It does not execute skills, grant permissions,
or override the agent's governing instructions.

## Installation

Install on **Linux or macOS**. Keep macOS state on a local APFS or HFS+ filesystem
with Unix permissions. Run `sr capabilities --json` after installation to check
command and integration availability in your build.

### Installer

The installer selects a release for your platform, verifies its SHA256 checksum,
and installs `sr` into `~/.local/bin`. When a release asset is unavailable, it
builds from the selected source revision using the pinned Rust toolchain:

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/skillranker/main/install.sh?$(date +%s)" | bash -s -- --verify
```

It requires Bash, Python 3, `curl`, and `sha256sum` or `shasum`; source builds
also require Git and Rust. If RCH is installed, compilation runs remotely and
a remote failure does not trigger a local build. macOS source builds need a
macOS RCH worker. Existing binaries are backed
up before replacement. `--easy-mode` also adds the install directory to your
current shell's configuration, with a backup.

```bash
# Install from a trusted local checkout.
bash install.sh --source . --verify

# Install an air-gapped archive with its adjacent .sha256 file.
bash install.sh --offline skillranker.tar.gz --verify
```

Detected Claude Code and Codex installations receive a small SkillRanker usage
skill. Subcommand completions are installed for Bash, Zsh, and Fish. Existing
customized integration files are preserved; `--no-configure` skips these steps.
The installer leaves credentials and network consent to you and reports hooks
as unconfigured. **Obtain your own credential for the selected provider before live ranking.**
See [installer options, verification, and rollback](docs/installation.md).

### From source

Build the `sr` binary with the repository's pinned Rust toolchain and lockfile:

```bash
git clone https://github.com/Dicklesworthstone/skillranker.git
cd skillranker
cargo install --locked --path . --bin sr
```

For a checkout-local binary:

```bash
cargo build --locked --release --bin sr
./target/release/sr --help
```

### Runtime setup

**Choose a provider and create your own credential.** TypeSafe.ai is the default
provider; Cloudflare-hosted TypeSafe Jev can be selected with `SR_PROVIDER=cloudflare`.
Every user supplies their own credential; SkillRanker does not distribute a
shared key.

For the default TypeSafe provider, set `TYPESAFE_API_KEY`. For Cloudflare,
set `SR_PROVIDER=cloudflare`, `CLOUDFLARE_ACCOUNT_ID`, and
`CLOUDFLARE_API_TOKEN`. The
[environment example](.env.example) lists the service settings. For a local
checkout, create `.env` from the example only if it does not already exist and
restrict access with `chmod 600 .env` **before** entering your own API key.
The `.env` file is ignored by Git. Export its values into the process environment
before running `sr` or starting an agent whose hooks need the key:

```bash
# Run from your checkout, after filling in your own trusted .env file.
set +x
set -a
. ./.env
set +a
```

Treat `.env` as a local shell configuration file and source only content you
trust. Keep the key out of shell history, logs, and tracked files. Credentials
alone do not enable remote transmission.

| Component | Role |
|---|---|
| Provider credential | Authenticates fresh Jev-compatible evaluations (`TYPESAFE_API_KEY`, or Cloudflare account/token) |
| Network opt-in | `--allow-network` for a run, or `network.enabled` in trusted user configuration |
| Visible skill inventory | Harness-resolved skills or an explicit roster file |
| Session input | Claude hook, normalized context, supported native transcript, or optional cass export |
| [cass](https://github.com/Dicklesworthstone/coding_agent_session_search) | Optional archive discovery and access across coding-agent formats |

`sr` does not require `ms`, a local inference server, or an embedding model.
The supported local platform is Linux. Consult
`sr capabilities --json` for the adapters, events, and optional features in a build.

## Quick Start

1. **Try an offline fixture.** Run `sr demo --case useful`, then try `none`,
   `explicit`, or `unavailable`. These labeled examples exercise the local
   pipeline without reading a private session or contacting Jev. Their output
   is non-actionable and does not establish live provider health.
2. **Choose a provider and configure your own credential.** TypeSafe is the
   default; Cloudflare-hosted TypeSafe Jev is also supported. Follow the
   [runtime setup](#runtime-setup) instructions for the selected provider.
   SkillRanker relies on Jev for its ranking evaluations.
3. **Check the environment and roster.** Run `sr doctor --json`,
   `sr capabilities --json`, and `sr roster --json` in the agent's workspace.
   Confirm that candidates are loadable, not merely present somewhere on disk.
4. **Choose the session.** Supply `--context FILE`,
   `--transcript FILE --harness claude_code`, or `--session PATH` for cass.
   Automatic discovery must resolve one unambiguous session.
5. **Preview and rank.** Use `--dry-run` to inspect the redacted wide payload
   and disclosure receipt, then `--allow-network --json` for a fresh evaluation.
6. **Prepare a recorded shadow trial.** Initialize optional history with
   `sr ledger init`, then explicitly set `network.enabled = true` in
   [trusted user configuration](#configuration) if you want live hook evaluations.
   The earlier `--allow-network` flag authorized only that CLI run. Preview and
   apply `sr install-hook claude`; shadow mode evaluates without injecting advice.
   Without a ready ledger, the hook can rank but cannot promise recorded trial
   evidence; without network consent, it cannot obtain fresh Jev answers.
7. **Enable advisory output deliberately.** Set `hook.mode = "advisory"` in
   trusted user configuration after reviewing the integration and its behavior.

### Readiness checks

`sr doctor` reports each prerequisite separately, names the next concrete step
for a failed check, and lists local commands that remain useful:

| Check | What it establishes |
|---|---|
| Input and roster | A usable source and loadable candidates are available |
| Credential | A key is present; this alone does not authenticate it |
| Network authorization | Trusted settings permit a live request |
| Transport | Untested or previously verified by a separately authorized, budgeted live check |
| Ledger | Optional history is ready or degraded; its absence need not block ranking |
| Hook and snoozes | Shadow/advisory mode and active scoped interruption controls |

Doctor runs locally by default and does not implicitly send a test request,
install hooks, migrate storage, or change configuration. Demo uses bundled
synthetic contexts and labeled synthetic or recorded responses without touching
user configuration or state. Neither command supplies a replacement for Jev.

A previous transport check includes its time, scope, and runtime/endpoint/configuration
identity. Incompatible changes invalidate it; a stored check does not establish
current provider availability.

`sr capabilities --json` separates implemented adapters from tested harness
versions/features and unverified versions. Adapter conformance covers prompt
timing, branch identity, visibility, restrictions, compaction, load evidence, and
hook output, deadlines, and delivery. Native advice requires passing real-harness
evidence for every dimension on the installed version; protocol fixtures and
official schema documentation alone cannot authorize it. Cass remains an
explicit archive source. Native Codex, omp/pi, and Grok integrations each need
their own support record. Explicit file input is available for self-contained
Codex legacy and paginated rollouts with `--harness codex` and Pi Rust JSONL v3 with
`--harness pi_agent_rust`; these manual transcript contracts do not qualify
automatic hooks or other Pi implementations. Incompatible identity or visibility semantics disable
advice. The [adapter contract](docs/adapter-contract.md) defines these checks.

## Command Reference

Bare `sr` is equivalent to `sr rank`: a table on a TTY, JSON otherwise. It does
not start a TUI. Source flags are mutually exclusive, and piped stdin is consumed
only by an explicit input mode. `sr capabilities --json` lists the commands,
schemas, and optional features available in the installed build.

### Ranking and inspection

| Command | Purpose | Example |
|---|---|---|
| `sr demo --case CASE` | Inspect a labeled offline fixture | `sr demo --case unavailable` |
| `sr rank` | Rank the next step | `sr rank --allow-network --json` |
| `sr rank --context FILE` | Read normalized context; `-` means stdin | `sr rank --context scratch/context.json --dry-run` |
| `sr rank --transcript FILE --harness NAME` | Read a supported native transcript | `sr rank --transcript scratch/session.jsonl --harness claude_code --offline` |
| `sr rank --session PATH` | Export an exact session through cass | `sr rank --session scratch/session.jsonl --allow-network` |
| `sr rank --why-not ID --explain` | Trace an expected candidate's exclusion | `sr rank --allow-network --why-not SKILL_ID --explain` |
| `sr rank --save-case FILE` | Explicitly capture a bounded redacted replay case | `sr rank --allow-network --save-case scratch/case.json` |
| `sr replay FILE` | Recompute a historical case offline | `sr replay scratch/case.json --compare-policy scratch/candidate.toml` |
| `sr hook claude` | Handle the Claude prompt-hook protocol | `sr hook claude --shadow` |
| `sr roster --json` | Inspect visibility, overrides, records, and exclusions | `sr roster --json` |
| `sr roster --roster FILE` | Inspect exact IDs and invocation restrictions in the supplied inventory, including manual-only skills | `sr roster --roster codex-roster.json --json` |
| `sr roster --export-manifest FILE --harness NAME` | Prepare a file-backed inventory for the context's exact harness from configured roots | `sr roster --export-manifest codex-roster.json --harness codex` |
| `sr roster --snapshot FILE` | Export a bounded private snapshot for later comparison | `sr roster --snapshot scratch/roster-snapshot.json` |
| `sr roster --diff FILE` | Compare fresh discovery with a saved roster snapshot | `sr roster --diff scratch/roster-snapshot.json` |
| `sr doctor --json` | Inspect local configuration and readiness | `sr doctor --json` |
| `sr doctor --config` | Explain effective non-secret values and their sources | `sr doctor --config` |
| `sr capabilities --json` | Describe commands, schemas, features, limits, and exits | `sr capabilities --json` |
| `sr tui` | Inspect history or rank an explicit live session with refresh/watch | `sr tui --live --context context.json --allow-network --json` |

### Hooks, feedback, and analysis

| Command | Purpose | Example |
|---|---|---|
| `sr install-hook claude` | Preview a managed hook settings change | `sr install-hook claude --apply` |
| `sr uninstall-hook claude` | Preview removal of the managed entry | `sr uninstall-hook claude --apply` |
| `sr stats` | Report observation and operational metrics | `sr stats --since 7d --by-skill` |
| `sr observe` | Reconcile structured load events | `sr observe --transcript scratch/session.jsonl --harness claude_code` |
| `sr feedback` | Record an explicit usefulness judgment | `sr feedback EVENT_ID --skill SKILL_ID --verdict useful` |
| `sr feedback --instead ID` | Record a better alternative for an event | `sr feedback EVENT_ID --skill SKILL_ID --instead ALTERNATIVE_ID` |
| `sr snooze` | Preview a scoped temporary advisory mute | `sr snooze EVENT_ID --skill SKILL_ID --for 30m` |
| `sr budget` | Inspect or preview a shared HTTP-attempt allowance | `sr budget --max-attempts 100 --window 1h` |
| `sr eval` | Replay a labeled evaluation artifact offline by default | `sr eval --dataset scratch/evaluation.json --explain` |
| `sr eval --calibration-output FILE` | Prepare calibration from a complete labeled frame and frozen replay evidence | `sr eval --dataset scratch/frame.jsonl --labels scratch/labels.jsonl --replay-evidence scratch/replays.jsonl --calibration-output scratch/calibration.json` |
| `sr calibrate` | Preview a policy using separated training, validation, and holdout evidence | `sr calibrate --evaluation scratch/calibration.json` |
| `sr calibrate --rollback REVISION` | Preview restoration of managed policy fields | `sr calibrate --rollback POLICY_REVISION` |
| `sr doctor --descriptions` | Check descriptions and recorded rerank corrections locally | `sr doctor --descriptions --dir /path/to/ledger --json` |
| `sr gaps` | Report suspected coverage gaps | `sr gaps` |
| `sr ledger init` | Initialize local history explicitly | `sr ledger init` |
| `sr ledger migrate` | Preview a supported schema upgrade | `sr ledger migrate --apply` |
| `sr ledger prune` | Preview retention cleanup | `sr ledger prune --before 2026-09-01` |
| `sr ledger clear` | Preview clearing local history | `sr ledger clear` |

`--apply` performs a previewed hook, snooze, budget, calibration, or ledger mutation.
Calibration consumes a labeled evaluation artifact; it does not silently change
project settings after a number of observed loads. Description audits use the network
only with an explicit online request and network authorization.

### Evaluation controls

`sr eval` defaults to replay with **zero network requests**. A live run needs
`--online`, trusted network authorization, and an explicit `--max-requests` cap.
That cap counts HTTP attempts across the entire batch, including retries. Each
case also has its own ranking deadline; the batch stops scheduling work when a
request or runtime limit is reached and reports unfinished cases.

| Flag | Default | Meaning |
|---|---|---|
| `--dataset FILE` | Required | Versioned, consented evaluation data and compatible recorded responses for replay |
| `--labels FILE` | Off | Independent judged labels; `--dataset` is then a labeled case frame scored with the frozen 0/1/2 loss |
| `--online` | Off | With `--labels`, rank each case's request context fresh against the current roster when network access is separately authorized |
| `--max-requests N` | Required for live runs | Maximum HTTP attempts across the batch, including retries |
| `--complete-stages` | Off | Measure rerank even below the production gate, within the same request and runtime caps; report missing measurements explicitly |
| `--save-replay-evidence FILE` | Off | Explicitly retain original primary live cases as private frozen replay JSONL at a new path; no extra provider requests |
| `--max-runtime-ms N` | `600000` | Overall batch deadline, in addition to per-case deadlines |
| `--ranking-experiment multiview\|passages` | Off | Compare one retrieval or excerpt intervention with fresh baseline requests on the same judged advisory cases; requires explicit live consent and shares the batch caps |
| `--robustness` | Off | Rank request variants and supplied roster arms on the remaining live budget; report paired decision and coverage changes within the original families |
| `--roster FILE` | Discovery | Authorized file-backed baseline inventory for `--online` |
| `--decoy-roster FILE` | None | With `--robustness --roster`, add already existing authorized candidates to the baseline |
| `--lookalike-roster FILE` | None | With `--robustness --roster`, add authorized candidates whose descriptions duplicate a baseline description, ignoring whitespace |
| `--hostile-roster FILE` | None | With `--robustness --roster`, add authorized candidates with prespecified hostile ranking instructions in their descriptions |
| `--sample-size N` | Full supplied frame | Select a bounded sample of task-family representatives |
| `--seed S` | Fresh recorded random seed when sampling | Deterministic diagnostic selection or reproduction of a recorded sample; a fixed seed alone is not probability-sampling evidence |
| `--explain` | Off | Include equations, substituted values, assumptions, and interpretation in the report |

```bash
# Reproduce a diagnostic selection; seed 42 alone supports no sampling guarantee.
sr eval --dataset scratch/frame.jsonl --labels scratch/labels.jsonl --sample-size 100 --seed 42

# Draw and record a random sample, then authorize a bounded live evaluation.
sr eval --dataset scratch/live-cases.jsonl --labels scratch/labels.jsonl --sample-size 100 \
  --online --allow-network --max-requests 400 --max-runtime-ms 600000
```

A live case carries its frame key, split and a normalized request `context`; it is
a fresh evaluation of today's selector and roster, not a replay. A case is sent only
while its worst-case attempts still fit the cap. Cases without a judgment, or whose
judgment names a skill missing from the current roster, are reported not estimable
and are never sent. Before the first request, SkillRanker previews each remaining
case and its eligible comparisons locally, including the latest-request-only
context and each request-text variant. Every wide request must still match its
own preview and frozen inventory when sent. A refused comparison leaves that
arm unevaluated. The report includes its refusal count and freezes disclosure
totals and a receipt digest across all previews, including those later skipped
for budget. Rerank excerpts depend on the wide answer and are outside this
preview. An authentication or consent failure
stops scheduling. Live runs write nothing to the ledger or response cache;
a configured [shared attempt allowance](#share-an-http-attempt-allowance-across-sessions)
still charges each of their sends.
The report also gives the process's peak resident memory and projects its main
rankings' attempts and known tokens to 1,000 similar turns, disclosing
unknown-usage attempts; it attaches no price.
From the same answers, with no extra request, the report also scores intrinsic
coverage (an acceptable skill admitted, and shortlisted when the gate passes) and
the policies on one judged cohort: Quill-only, choice-only, fit-only, a
cookbook-style selector, and the production blend, each with exact denominators
and Wilson intervals. Cases whose context carries history are ranked a second time
with the latest request alone, using only the budget left after every main ranking,
and the two arms are compared on the same cases.

Sampling does not grant network access or enlarge the request budget. Missing
stage responses remain unevaluated in replay; they are never replaced with
invented scores. See [evaluation and sampling](#evaluation-sampling-and-risk-monitoring)
for the report's denominators and uncertainty rules.

### Measure stages below the production gate

Use `--complete-stages` when evaluating lower gate thresholds. Ordinary ranking
stops after a low-need wide answer; this explicit benchmark mode also measures
the intrinsic shortlist with a real rerank request:

```bash
sr eval --dataset scratch/live-cases.jsonl --labels scratch/labels.jsonl \
  --online --allow-network --max-requests 400 --complete-stages \
  --save-replay-evidence scratch/complete-replays.jsonl --json
```

The production gate still determines the case's recommendation. A low-need case
continues to abstain even when its supplemental rerank finds a useful skill.
The extra measurement shares the existing two-stage, four-attempt, per-case
deadline and batch limits. It does not enable extra calls in ordinary ranking or
hooks. If the extra work exhausts the invocation deadline, the case is reported
as `unavailable / timeout`; no late decision bypasses publication checks.

The `stage_measurement` receipt reports completed and missing stages, low-gate
rerank coverage, local decisions, and failures. A timely supplemental provider
failure can leave the original abstention valid while making measurement
coverage partial. Authentication and consent failures stop later scheduling.
Actual attempts and token usage include the supplemental work, and ordinary-turn
cost projections are omitted because this mode deliberately collects more data.

Combine the mode with `--save-replay-evidence` to retain those measurements for
offline calibration. Lower gates require actual rerank responses; unanswered
supplemental requests never become invented scores. A capture with a missing
optional rerank can still replay the original low-need decision, while a policy
requiring that response remains incomplete.

### Retain live evaluation evidence

Live evaluation can retain the exact bounded replay evidence from the requests
it already makes. Opt in explicitly:

```bash
sr eval --dataset scratch/live-cases.jsonl --labels scratch/labels.jsonl \
  --online --allow-network --max-requests 400 --max-runtime-ms 600000 \
  --save-replay-evidence scratch/replays.jsonl --json

# Recompute the retained cases offline, without repeating their provider calls.
sr eval --dataset scratch/replays.jsonl --json
```

The archive contains original baseline cases with `replicate: 0`, under their
original frame `case_id`. Context ablations, robustness variants, and experimental
arms are excluded. Each record includes the same redacted requests, skill prose,
provider responses, numeric inputs, and local evidence as an explicit
`rank --save-case` capture. Redaction does not make project prose public: treat the
archive as confidential. Without the output flag, live evaluation retains no
replay payloads and still writes no ledger or response cache.

The archive also retains successful local abstentions when a complete, nonempty
roster proves that every skill was excluded, snoozed, or already loaded before
inference. These cases record `provider: "local"`, the full frozen membership and
eligibility, zero provider usage, and no stage answers. Compatible replay reports
`run_status: "complete"` with `gate_status: "not-applicable"`; the recorded finer
reason remains metadata. A capture missing inference without that local proof
remains partial with an unestablished gate.

The destination is checked before paid work and must be new. Complete JSONL
records are accumulated under a 256 MiB archive cap and a 16 MiB per-record cap,
then published together as an owner-only file without replacing an existing file
or symlink. The `replay_archive` report receipt identifies the archive digest,
original-frame digest, declared primary count, captured count, missing count, and
capture failures. Sampling, skipped inputs, exhausted budgets, and failed captures
remain visible as missing evidence against the full supplied primary frame.
Observed operational failures retain their original usage and any completed
stages. A valid empty collection can produce an empty archive; it supplies no
calibration evidence.

Publication stays inside the batch deadline. A publication or timeout error returns
a nonzero exit with the complete evaluation/accounting report. Its receipt says
`not-published`, `unconfirmed`, or `published-late`; a late or durability failure
can leave the file in place, so inspect that destination before retrying.

For later calibration, declare `near_miss: true` or `near_miss: false` in every
live case **before collection**. A capture without this annotation remains
replayable but cannot acquire a new calibration annotation later. The archive
seals a digest of the complete original row, including its context,
frame/family/case/policy identity, split, and annotation. The same unchanged live
frame can then serve as `--dataset` for preparation:

```bash
sr eval --dataset scratch/live-cases.jsonl --labels scratch/final-labels.jsonl \
  --replay-evidence scratch/replays.jsonl \
  --calibration-output scratch/calibration.json
sr calibrate --evaluation scratch/calibration.json
```

This command requires a complete, compatible, independently judged cohort; a
single live run is not automatically ready for promotion. The existing temporal
rule remains: training judgments used for priors must follow their captured
training observations and strictly precede validation and holdout observations.
Collect training captures first, independently adjudicate those observations,
then collect untouched validation and holdout families. If collected in separate
runs, combine the original frame rows and replay records without rewriting them,
using a private destination and one common frame and baseline policy identity.
Preparation can derive the observed roster and outcome from each frozen replay,
but it never derives a usefulness label or near-miss annotation. It rejects
changed declarations, missing cases, and old captures without a sealed live-frame
binding. The existing observed-frame preparation path remains available for
compatible earlier `rank --save-case` evidence.

### Ranking controls

| Flag | Default | Meaning |
|---|---|---|
| `--messages N` | `12` | Recent logical messages |
| `--budget-chars N` | `12000` | Rendered context budget, including the latest request |
| `--top K` | `5` | Maximum eligible suggestions returned |
| `--shortlist M` | `8` | Real candidates admitted to the rerank |
| `--gate F` | `0.30` | Overall need threshold |
| `--fits F` | `0.30` | Minimum candidate fit |
| `--timeout-ms N` | `3000` | Whole one-shot ranking deadline; applied separately to each TUI/watch refresh |
| `--roster FILE` | Harness discovery | Replace discovery with an explicit inventory |
| `--require-skill ID` | None | Resolve an explicit required skill; repeatable |
| `--exclude-skill NAME_OR_ID` | None | Exclude a skill and its aliases for this run. Repeat to add more exclusions. |
| `--latest` | Off | Explicitly choose the newest discovered session |
| `--context-profile PROFILE` | `standard` | Choose standard context or the bounded `minimal` disclosure profile |
| `--no-tools` | Off | Remove tool arguments and results from outgoing context |
| `--no-cache` | Off | Disable response-cache reads and writes |
| `--no-ledger` | Off | Disable all ledger and ingestion-cursor access; use transient evidence |
| `--no-persist` | Off | Disable all persistent state, including cache, cursors, and locks |
| `--offline` | Off | Guarantee zero network calls |
| `--allow-network` | Off | Authorize network evaluation for this invocation |
| `--explain` | Off | Include distributions, exclusions, truncation, and score contributions |
| `--why-not ID` | None | Trace a candidate from the current snapshot with `--explain`, without adding requests |
| `--save-case FILE` | Off | CLI-only, explicit capture for offline replay; cannot overwrite an existing file |
| `--dry-run` | Off | Preview the redacted request without network or persistence effects |

Sizes satisfy `1 ≤ K ≤ M ≤ 32`; fewer available candidates is normal. Parsing
is strict, with documented aliases only. Invalid or conflicting privacy flags
produce an error rather than being silently corrected.

An explicit chunk-overflow experiment uses bounded groups and reduction rounds.
It has separate request limits and availability in the capabilities contract;
the normal overflow policy uses local prefiltering.

### JSON output

The [versioned output contract](docs/output-contract.md) specifies decision,
error, quality, trace, and non-actionable report schemas.

This illustrative result has two eligible candidates. The score arithmetic uses
`w_fit = 1`, with priors and phase weighting disabled; timing and usage are examples.

```json
{
  "schema_version": 1,
  "event_id": "example-event-001",
  "decision": "ranked",
  "reason": "eligible-candidates",
  "harness": "claude_code",
  "context_quality": "complete",
  "quality": {
    "prompt_complete": true,
    "task_anchor_known": true,
    "history_windowed": true,
    "attachments_omitted": false,
    "source_gaps": false
  },
  "roster": {
    "total": 2,
    "eligible": 2,
    "wide_candidates": 2,
    "shortlist": 2,
    "partial": false,
    "retrieval": "full",
    "provenance": {
      "snapshot_id": "000000000000000000000000000000000000000000000000000000000000000a",
      "policy_version": "ranking-v1",
      "wide_set_id": "000000000000000000000000000000000000000000000000000000000000000b",
      "rerank_set_id": "000000000000000000000000000000000000000000000000000000000000000c"
    }
  },
  "needs_skill": 0.74,
  "choice_confidence": 0.81,
  "none_probability": 0.10,
  "phase": "debugging",
  "skills": [
    {
      "rank": 1,
      "skill_id": "s_01",
      "name": "rust-test-triage",
      "invocation_name": "rust-test-triage",
      "rank_score": 0.888889,
      "rerank_probability": 0.60,
      "wide_probability": 0.55,
      "fits": 0.80,
      "path": ".claude/skills/rust-test-triage/SKILL.md",
      "content_hash": "0000000000000000000000000000000000000000000000000000000000000001"
    },
    {
      "rank": 2,
      "skill_id": "s_02",
      "name": "rust-code-review",
      "invocation_name": "rust-code-review",
      "rank_score": 0.111111,
      "rerank_probability": 0.30,
      "wide_probability": 0.35,
      "fits": 0.50,
      "path": ".claude/skills/rust-code-review/SKILL.md",
      "content_hash": "0000000000000000000000000000000000000000000000000000000000000002"
    }
  ],
  "omitted_rank_mass": 0.0,
  "cache": {
    "hit": false,
    "wide_hit": false,
    "rerank_hit": false,
    "age_ms": null,
    "stale": false
  },
  "model": {
    "requested": "jev-latest",
    "wide_returned": "jev-latest",
    "rerank_returned": "jev-latest",
    "immutable_revision": null
  },
  "usage": {
    "requests": 2,
    "http_attempts": 2,
    "input_tokens": 6400,
    "output_tokens": 480,
    "unknown_usage_attempts": 0
  },
  "persistence": "recorded",
  "warnings": [],
  "warnings_omitted": 0,
  "elapsed_ms": 720
}
```

| Decision | Meaning |
|---|---|
| `ranked` | Up to K eligible suggestions from a successful evaluation |
| `explicit` | Locally resolved user requests, with no invented model certainty |
| `abstain` | Valid input and policy produced no advisory recommendation |
| `unavailable` | An operational, input, privacy, or coverage problem prevented a decision |

Demo and replay use separately versioned, non-actionable envelopes around their
synthetic or historical decisions. A demo's context is synthetic; any recorded
provider response retains its own provenance. It remains demonstration evidence,
not a live evaluation or a quality-gate result. Neither artifact uses the live
hook output channel.

`choice_confidence` describes the rerank distribution. `fits` is a model estimate
of suitability. `rank_score` is a relative local score over eligible candidates.
They are different quantities. Top-K truncation preserves the original eligible
normalization and reports omitted mass. Fields from an unexecuted stage are
`null`, not fabricated zeros.

Cache hits and returned model identities are recorded separately for each stage.
When reranking is required, a wide-stage hit alone is not a complete offline
result. An alias such as
`jev-latest` does not identify an immutable model revision.
`persistence: "recorded"` means at least one qualified store backed the run: the
response cache, a committed ledger event, or both. It does not mean the harness
acknowledged or consumed the recommendation. A ledger write that cannot be
confirmed adds the `ledger-finalization-unconfirmed` warning.

Quality metadata includes `prompt_complete`, `task_anchor_known`,
`history_windowed`, `attachments_omitted`, and `source_gaps`. These describe the
admitted input; `context_quality: "complete"` does not claim that the entire
conversation history was read. Warnings are bounded to 32 details plus an omitted
count. Live decision JSON and individual demo/replay/report summary envelopes
are capped at 2 MiB. The separate 256 MiB evaluation-artifact limit bounds a
streamed dataset or report with at most 10,000 case records; it does not enlarge
an individual output envelope. Roster listings and full-wide explanations
paginate against a fixed snapshot; a changed snapshot requires restarting.
Trace pages contain at most 128 entries and bind both snapshot and query identity.
Unevaluated entries keep operands and reasons null instead of inventing evidence.

### Exit codes

| Code | Meaning |
|---|---|
| `0` | Ranked, explicit, valid abstention, or another successfully completed command |
| `2` | Invalid usage or configuration |
| `3` | Missing or ambiguous session |
| `4` | Provider, authentication, or network failure; request-admission refusal |
| `5` | Empty/unusable roster, unresolved explicit request, or Quill retrieval failure |
| `6` | Overall deadline exhausted |
| `7` | Malformed, oversized, or unsupported input |
| `8` | Network transmission disallowed |
| `9` | Required storage or administrative mutation failed |
| `10` | Invalid structured provider response |
| `11` | No complete valid result under offline/cache-only constraints |

JSON errors include `schema_version`, `decision: "unavailable"`, and an `error`
object with `code`, kebab-case `kind`, `message`, `hint`, and `retryable`.
Ordinary ranking can succeed with a storage warning; an explicit feedback write
cannot claim success when its required write failed.
Incomplete essential context and output-limit failures use exit `7`, unresolved
explicit requests and Quill retrieval failures use `5`, and superseded input uses `3`.
Overall deadline exhaustion uses `6`. `retryable` means a
fresh invocation with the same intended inputs may succeed; it does not grant
network access or relax a deadline.

Evaluation and replay reports distinguish execution from quality:
`run_status` is `complete` or `partial`; `gate_status` is `passed`, `failed`,
`not-established`, or `not-applicable`. Exit zero means the report was produced,
not that every comparison was replayable or a policy passed. Promotion requires
the intended complete cohort, compatible evidence, and explicit passed gates.
Fatal errors retain their nonzero exit code and available partial-work/usage data.
Each summary accounts for requested/completed cases and required/completed
stages. Partial, incompatible, empty, or synthetic evidence cannot carry a
passed gate. A completed report can faithfully describe a failed historical
request without treating that historical error as a failure to generate the report.

The dedicated hook maps recommendation failures to quiet exit-zero behavior so
it never blocks the agent. CLI failures retain their meaningful exit codes.

## Configuration

Ordinary settings resolve from lowest to highest priority:

```text
built-in defaults
  -> trusted user configuration
  -> allowlisted workspace configuration
  -> recognized SR_* environment variables
  -> command-line flags
```

On Linux, user configuration falls back to `~/.config/sr/config.toml`; project
configuration is `.sr/config.toml` at the workspace root. Other platforms use
native configuration directories.

Trusted user settings for an advisory hook include:

```toml
[network]
enabled = true

[hook]
mode = "advisory"
```

Without those choices, remote transmission is disabled and the hook runs in
shadow mode. `--allow-network` can authorize a single CLI evaluation.

A turn that a background task's `<task-notification>` starts while the agent is
idle is harness output, not a request you submitted. By default the hook counts
it as a non-turn and sends nothing. Set `notification_turns = "rank"` under
`[hook]` in trusted user configuration to evaluate those turns too. Workspace
configuration can only keep them skipped.

| Variable | Purpose |
|---|---|
| `TYPESAFE_API_KEY` | TypeSafe bearer credential; never serialized or stored in project config |
| `TYPESAFE_ENDPOINT` | Trusted HTTPS base origin; `sr` appends `/v1/systemone` once |
| `SR_PROVIDER` | Provider selector: `typesafe` (default) or `cloudflare` |
| `CLOUDFLARE_ACCOUNT_ID` | Cloudflare account ID required by Workers AI |
| `CLOUDFLARE_API_TOKEN` | Cloudflare bearer credential; never serialized or stored in project config |
| `SR_MODEL` | Requested model; default `jev-latest` |
| `SR_MESSAGES`, `SR_BUDGET_CHARS` | Context-volume limits: 1–12 messages and 1–12,000 Unicode scalar values |
| `SR_TOP`, `SR_SHORTLIST` | Output and rerank sizes, satisfying `1 ≤ top ≤ shortlist ≤ 32` |
| `SR_GATE`, `SR_FITS` | Finite thresholds in `[0, 1]` |
| `SR_TIMEOUT_MS` | Whole-invocation deadline, 201–60,000 ms |

Workspace configuration may tune bounded ranking values and exclusions. It
cannot authorize networking, change endpoints/proxies, supply credentials,
expand transcript access, disable redaction, or enable raw retention. Unknown
or duplicate keys, forbidden project settings, and invalid values are errors
after bounded configuration reads and before discovery, networking, or mutation.
Unrecognized `SR_*` environment names are errors too. Project context settings
may reduce message/character budgets, select `minimal`, or remove tool content;
they cannot widen a trusted user's disclosure settings. Exclusions and skill
roots merge as unions. Project roots must remain relative to the workspace;
only trusted user configuration can authorize absolute roots. Readers also check
symlink containment when opening files.

Credentials and provider account identifiers are environment-only and kept outside serializable configuration.
The v1 endpoint override is environment-only; model overrides use trusted user
configuration or `SR_MODEL`. Proxy, redaction-disable, and raw-retention settings
are reserved and rejected. The [configuration contract](docs/config-contract.md)
lists every key, bound, source layer, and restriction.

The endpoint accepts an empty or root path and rejects URL credentials, query
strings, fragments, and non-root paths. Credentials, cache identity, and request
allowance scope use the canonical origin. A development-only loopback HTTP
exception cannot carry production credentials.

`sr doctor --config` shows non-secret effective values and their winning sources.
Disallowed overrides are configuration errors; no valid policy or fingerprint is
reported for them. Credential presence is reported without its value, and endpoint
overrides expose only their presence. `--offline` and `--allow-network` are accepted
here but conflict; this inspection command never sends a request.

The library's `cli::ConfigFiles` shares bounded initial configuration reads with
file refreshes. Refresh keeps the invocation's validated environment and CLI
layers, returning the current configuration and a boundary-specific comparison
against its typed policy receipt. Malformed, unreadable, or late reads fail rather
than authorize output. `sr rank` refreshes the configuration at each provider
admission and before publishing, so a policy change during a run withholds its
result.
Shared request allowances and snoozes are explicit trusted-user controls. Project
configuration cannot enable, raise, or disable the allowance.

`--offline` and `--dry-run` conflict with `--allow-network`. Case capture conflicts
with `--dry-run` and `--no-persist`. `--no-cache` and `--no-ledger` disable their
respective stores independently; `--no-persist` also disables persistent runtime
coordination. Ordinary configuration reads remain allowed.

Each provider attempt rechecks the effective disclosure and admission policy.
Publication separately rechecks the fields governing eligibility and hook mode.
A revoked permission or changed governing value withholds the affected action;
it never authorizes a replacement request. An edit hidden by an unchanged CLI
or environment override does not change the effective policy.

## How Ranking Works

### 1. Establish the exact context

The Claude hook uses the incoming prompt as the current request, even when the
transcript has not yet recorded it. Context, cursors, and feedback belong to a
specific workspace, session, agent branch, and source adapter/producer. An
explicit source that fails does not silently fall through to another conversation.

With no source flag, `sr` and `sr rank` discover Claude sessions for this exact
workspace. A single session is selected directly. When several sessions exist,
a foreground controlling terminal offers a numbered choice with `n`/`p` pages
and `q` to cancel. The chooser has no default and does not infer the active
session from recency. Its prompts use the controlling terminal, keeping JSON
stdout and normalized-input stdin separate. Without a usable terminal, supply
`--transcript FILE --harness claude_code`, or explicitly request `--latest`.
Selection shares the ranking deadline; use `sr rank --timeout-ms 30000` when you
want more time to choose. The chosen transcript is checked again before use.

Native JSONL reads process complete records within a bounded tail. Replacement,
truncation, compaction, and incomplete final lines are handled explicitly. An
empty first transcript can still yield prompt-only context; malformed existing
history is a different condition.

Before publishing a native transcript decision, `sr` rechecks the exact file
identity and bounded complete-record bytes used for that request. New completed
events, rewrites, replacement, truncation, or a changed native branch/rollback
invalidate the result as `unavailable / superseded`, including cached decisions
and abstentions. Bounded unfinished writes can remain pending. A Claude hook's
own prompt may flush once when its exact identity, session, parent, and text
prove it is the captured request. This check shares the original deadline and
retains incurred provider usage when a result becomes stale; its private file
witness never enters provider input or persisted context.

Manual Claude transcript ranking selects the main conversation from parent links
and assistant response identities before choosing its current user request.
Completed parallel tool results remain available to task anchoring, load evidence,
and provider rendering, including work recorded after that request. Sidechain
requests cannot replace it, and unrelated main-conversation forks are refused.
Session and workspace declarations are checked across the retained records.
Legacy linear transcripts without parent fields remain supported, including
anonymous user records followed by assistant work.

Every tool invocation and result in a multi-block Claude record is retained with
its own stable event identity. Assistant prose and genuine user text remain
available, while injected text keeps its lower authority. A physical record is
admitted as a whole under the event budget, so a cursor cannot skip its remaining
tool blocks. Content-free source records also carry a verifiable byte watermark,
allowing observation to advance through metadata-only stretches that retain
their session identity.

Parser 5 uses fresh observation and cursor namespaces. The first observation
rebuilds bounded source evidence; historical rows from earlier parsers remain
unchanged and cannot be upgraded under a newly expanded tool identity.

Ranking keeps the newest complete records when a byte window contains more than
the record limit. Observation keeps its forward cursor so repeated passes can
catch up without skipping older records; its cursor still identifies the physical
source record when that record was excluded from the main conversation. Bounded
or incomplete history remains disclosed as partial.

Windowing drops reasoning blocks, binary/media payloads, and prior `sr` advice.
Tool summaries preserve invocation/result association and useful failure lines.
The latest request gets budget priority, with explicit head/tail truncation for
oversized input. Redaction runs on complete bounded fields before truncation,
then on the assembled provider payload.

Explicit directives are resolved from the full bounded local request before
redaction or truncation. The normalized input envelope carries local identity
and events; it is validated and reduced to a separate provider schema, never
sent wholesale to Jev.

A normalized import cannot update a native session's observations merely by
repeating its session ID. An input without durable session identity gets an
invocation-local namespace; unknown attribution disables durable session updates.
A terse “continue” needs a recoverable task anchor; an essential missing
instruction or attachment yields `unavailable` and a quiet hook, rather than a
guess from incomplete context.

#### Read an explicit Pi Rust session

```bash
sr rank --transcript /path/to/session.jsonl --harness pi_agent_rust \
  --roster pi-roster.json --dry-run --json
sr rank --transcript /path/to/session.jsonl --harness pi_agent_rust \
  --roster pi-roster.json --allow-network --json
sr observe --transcript /path/to/session.jsonl --harness pi_agent_rust \
  --roster pi-roster.json --json
```

Run these commands from the session's workspace. The header's `cwd` must match
that independently selected workspace. Pi Rust input requires an explicit
`pi_agent_rust` file-backed roster and configured `roster.roots`; it reads only
the supplied manifest's authorized skill files. The
[Pi Rust input guide](docs/adapter-pi-rust-v3.md) shows how to prepare the manifest
from a local roster snapshot without calculating internal IDs.

Native `/skill:name` requests resolve locally from Pi's persisted expansion,
including with `--offline`. The selected name and exact file must match the
authorized roster; exclusions, manual-only restrictions, and unresolved-target
errors use the same explicit-resolution rules as other skill requests. The
expanded skill body is treated as library content, so directive-like text inside
it cannot become a user requirement. Only the selected-name label and your
trailing arguments enter user context; wrapper paths remain local. A selection
applies to that request or its proven continuation and does not itself count as
an observed skill load.

The reader follows the active leaf's actual parent chain, handles compaction and
durable rewind, and associates tool results with their calls. Thinking, media,
and previous non-user SkillRanker advice are omitted. A complete bounded snapshot
establishes a conservative branch scope; truncated or unfinished history cannot
authorize ranking or observation. Ordinary appends preserve that scope, while
discovering a new fork conservatively separates it from older stored evidence.
An arbitrary `--branch` cannot replace the source's branch proof.

Pi observation rereads the complete bounded snapshot because a header rewrite can
switch branches without appending a record. Native event identities make retries
idempotent, and Pi ledger identities remain separate from Claude and normalized
imports. `observe` requires a ready ledger and never calls a provider. This manual
input contract covers the pinned Pi Rust JSONL v3 format; session discovery,
automatic hooks, RPC streams, and other Pi implementations have separate contracts.

#### Read an explicit Codex rollout

```bash
sr rank --transcript /path/to/rollout.jsonl --harness codex \
  --roster codex-roster.json --dry-run --json
sr rank --transcript /path/to/rollout.jsonl --harness codex \
  --roster codex-roster.json --allow-network --json
sr observe --transcript /path/to/rollout.jsonl --harness codex \
  --roster codex-roster.json --json
```

Run from the rollout's exact workspace and supply a `codex` file-backed roster
authorized by configured `roster.roots`. The
[Codex input guide](docs/adapter-codex-legacy.md) covers roster preparation and
the pinned source contract.

The reader supports complete legacy and paginated root rollouts. For a paginated
same-thread revert, add `--history-base FILE` for each predecessor, starting with
the immediate predecessor. Ranking and observation use the exact retained prefix
of each file. A request or skill load in a discarded suffix stays on its old branch.
Canonical user events or paginated `UserMessage` items supply the actual request;
model-facing user/developer injections do not acquire user authority. Native
turn/item ownership keeps late completions with their original turn. Exact
repeated canonical snapshots retain the same context, ranking identity, and
observation, while substantive status updates advance the evidence.

Native skill-picker selections resolve locally against the supplied roster by
both invocation name and exact file. They work without a provider request,
including picker-only prompts and a subsequent terse continuation of the same
task. Missing or mismatched targets fail explicitly; another file with the same
name cannot replace the selected one. Exclusions and manual-only restrictions
still apply. Selected paths stay local, and selection alone is not evidence that
a skill was loaded. Paginated requests can include app and plugin picker
mentions alongside user text or a typed skill. Their picker labels and target
URIs stay out of ranking context.

Legacy rollback restores the surviving conversation and separates its branch
scope. Readable compaction keeps the actual request and summary while retiring
old content and load proof. Native task starts and terminal events close
attribution windows without inventing user text.

In legacy histories, generic function output has unknown success status. An
exact durable MCP completion can prove a load when call, qualified tool,
arguments, source order, and lifecycle scope match. A receipt delivered after
the raw result preserves load evidence with unknown temporal adoption.

Paginated canonical tool statuses can establish successful loads directly.
Their UI result bodies remain useful tool context, but do not prove the full
skill revision was delivered to the model. The reader therefore keeps those
skills eligible and leaves timed adoption unknown for completed-only records.
`--no-tools` removes their tool-context output from provider disclosure.

Ranking and observation refuse unfinished or windowed histories, unpaired legacy
results, missing revert predecessors, forks, paginated in-file rollback, and unsupported
lifecycle forms before durable use. This manual input does not discover sessions,
infer Codex's skill inventory, install hooks, or qualify native conformance.

Project signals use language/framework filenames, allowlisted tools on a trusted
PATH, and bounded repository-relative dirty paths. Absolute workspace paths and
branch names remain local by default. Git inspection disables filesystem-monitor
hooks, optional index locks, and submodule traversal; an unsupported safe invocation
omits the optional signal instead of executing project helpers.

The library boundary `context::signals::collect` implements these optional local
signals with an explicit authorized workspace and trusted executable roots. Its
250 ms stage intersects the invocation budget; status output is capped at 64 KiB
and 100 paths. Non-UTF-8/unsafe paths and partial inventories are reported rather
than treated as complete absence. Results are not serializable provider payloads:
callers must still redact them. `sr rank` collects them for every evaluation,
using fixed system directories (`/usr/local/bin`, `/usr/bin`, `/bin`) as its
trusted executable roots; the minimal context profile omits dirty paths.
Synchronous filesystem/spawn calls retain the subprocess boundary's documented
uninterruptible-kernel-I/O limitation.

A normalized context can set `active_leaf_event_id` to the assistant or tool
event at which ranking should stop. Include the current user message and the
parent-linked events through that leaf, with the same agent and branch IDs.
Both `rank` and `observe` use the selected history, including skill loads that
occurred after the request. Ambiguous or broken links cause an input error.
See the [normalized context contract](docs/identity-contract.md).

### 2. Resolve what is loadable

An explicit `--roster FILE` replaces discovery. Otherwise, a harness inventory
or its visibility adapter determines roots, overrides, plugins, and load targets.
The presence of a directory does not mean the selected harness loads its skills.
Generic file mode uses explicitly configured roots and exposes uncertain visibility.

For Claude sessions, project discovery includes `.claude/skills` in the starting
directory and each parent through the nearest repository or worktree boundary.
The search examines at most 64 directories and stops at a `.git` directory or
regular file without following a worktree pointer. An unknown or unsafe boundary
retains the current project root and reports partial ancestor coverage. Personal
skills come from `~/.claude/skills`, or from `$CLAUDE_CONFIG_DIR/skills` when an
absolute personal profile is selected. The same profile supplies personal
settings and automatic session discovery. An invalid explicit profile is an
error; it cannot fall back to another profile's sessions or skills.
Siblings, unvisited descendants,
other checkouts and installed plugin caches are outside this discovery scope.
Distinct same-name project skills remain ambiguous; qualified nested invocations
are not synthesized. See [root discovery](docs/roster-discovery.md) for the bounds
and publication checks.

Each skill has an opaque stable ID, its actual invocation name, display name,
source, content hash, load target, metadata, and visibility. Same-name skills
remain distinct where the harness permits; shadowed or ambiguously invocable
entries are excluded from hook suggestions.

For Claude, `sr rank` resolves same-name skills by Claude's documented
precedence (personal skills over project ones). That precedence is not yet
backed by conformance evidence, so every rank result carries
`"visibility": "unverified"`, and the decision's first warning is
`unverified-visibility`: confirm that a suggested skill loads before relying on
it. `sr roster` and `sr doctor` claim no precedence at all. Names whose
authority is withheld (for example, a malformed file that could claim the same
name), ambiguous names and shadowed entries are never suggested.

Invocation restrictions are part of eligibility. Claude skills with
`disable-model-invocation: true` or an effective user-only restriction are excluded
from automatic advice; `user-invocable: false` alone does not exclude agent use.
A user-requested manual-only skill resolves as a `manual_only` reference, without
instructing the agent to bypass that restriction by reading its file. Its JSON
entry includes `invocation_kind: "manual-only"`, `manual_only: true`, and a null
load path. Table and hook output identify it as requiring user invocation.

SkillRanker applies Claude's local `skillOverrides` to discovered skills and
explicit roster files. `name-only` keeps the callable name and withholds skill
prose from ranking. `user-invocable-only` requires manual invocation, and
`off` disables the skill. Across the supported user and project settings files,
the strongest restriction wins. The pipeline rechecks those settings before
each provider attempt. See [supported settings scopes](docs/roster-discovery.md#claude-skill-overrides).

| Resource | Default bound |
|---|---:|
| Hook stdin | 1 MiB |
| Normalized context | 1 MiB / nesting depth 64 |
| Each user/project/policy configuration file | 256 KiB / nesting depth 32 |
| Explicit roster | 32 MiB / 10,000 records / nesting depth 64 |
| Transcript tail | 2 MiB / 2,000 records |
| Observation ingestion | 8 MiB per invocation; a separate committed cursor |
| One transcript record | 256 KiB |
| cass stdout | 8 MiB |
| Skill file / frontmatter | 256 KiB / 16 KiB |
| Discovery | 10,000 files / 32 MiB parsed bytes |
| Quill query | 128 distinct terms / 4,096 Unicode scalar values after escaping |
| Replay case capture/import | 16 MiB / nesting depth 64, with per-field limits |
| Local replay policy | 64 KiB / nesting depth 32 |
| Streamed evaluation dataset/report | 256 MiB / 10,000 case records / nesting depth 64 |
| Live decision or artifact summary envelope | 2 MiB / nesting depth 64 |
| Wide description | 160 characters |
| Rerank description / body excerpt | 1,000 / 700 characters |
| Serialized provider request / decoded response | 96 KiB / 2 MiB |

Reject duplicate keys and duplicate record definitions within each schema's
collection/namespace in normalized inputs, rosters, configuration,
replay/evaluation artifacts, frontmatter, and provider responses.
The same skill can still be referenced across wide and rerank stages.
Ambiguous skill metadata excludes that record and marks coverage partial.
Configuration cannot execute interpolation or recursive includes. Evaluation
imports use bounded streaming and enforce per-case limits as well as the total cap.

Source snapshots supply both hashes and excerpts. Before publishing a live
advisory decision or no-match claim, `sr` checks membership, precedence, and
indexed/wide content that
conditioned the decision, plus the entire shortlist's content and restrictions.
A changed candidate outside the shortlist or a new overflow match can invalidate
the result too. Explicit resolution checks every target and its name's precedence.
Trusted adapter generations can avoid a rescan only when they cover all required
dependencies. Otherwise bounded re-enumeration/content checks use the same deadline;
missing required validation withholds output. A runner-up cannot replace an answer
conditioned on stale alternatives. These are last-validation observations, not a
freeze of the filesystem; the harness still checks its later load. A supplied
roster replaces discovery but grants no new path access or invocation permissions.

`sr rank`, `sr roster` and the roster check in `sr doctor` also read directories
from `roster.roots` in trusted-user and project configuration. Each directory
uses the `<skill-name>/SKILL.md` layout. Project roots stay inside the workspace,
including when symlinks are involved; trusted-user configuration can name
absolute roots. For Claude sessions, configured roots extend the default Claude
directories and rank below them when names collide. Other harnesses supplied
through normalized context use only the configured roots, preserve their harness
identity, and treat same-name definitions in different roots as ambiguous. Aliases
of an already opened directory are deduplicated. Reading a custom root does not
prove that the harness can invoke its skills: `sr rank` can suggest them, but
always reports them as
`"visibility": "unverified"`. This local file layout does not establish native
harness integration or a complete inventory. Other harnesses require configured
roots even when an explicit `--roster FILE` selects their inventory.

`sr roster --export-manifest FILE --harness NAME` creates an owner-only
`sr.roster.v1` file for `rank --roster` and `observe --roster`. Configure the
session's skill roots first, then use the exact `harness` from its normalized
context, such as `omp`, `grok`, or a custom adapter ID. Manual native inputs use
`codex` or `pi_agent_rust`. Repeat `--include-skill NAME` to export just the named
invocations; an absent requested name fails the export. The manifest replaces
candidate enumeration while retaining the context's harness, root authorization,
invocation restrictions, and unverified visibility. A foreign harness declaration
or an implicit root from another harness is rejected. Review the inventory
against the session before use; exporting it does not add a native adapter.
`sr doctor --descriptions --roster FILE` inspects the same authorized inventory
without needing a transcript.

`sr roster --snapshot FILE` explicitly exports an owner-only snapshot, bounded
to 32 MiB and 10,000 records, without implicitly overwriting an existing file.
Manifests can contain private skill names. `sr roster --diff FILE` compares the
snapshot with fresh authorized discovery in the same workspace, adapter, and
source namespace. It reports additions/removals, content and restriction changes,
shadowing, and invocation-name changes. Incompatible manifests are identified;
incomplete source coverage remains unknown rather than becoming a confirmed
deletion. Saved paths grant no new read access and cannot restore a removed skill.

### 3. Retrieve, then compare

Explicit requirements are resolved from the complete visible roster first.
They bypass probabilistic retrieval and cannot be vetoed by a low gate.
Every requested reference must resolve: missing, ambiguous, forbidden, or
conflicting references produce `unavailable / explicit-resolution` with separate
resolution records and no advisory API call. Successful explicit lists are not
truncated to top-K; the input limit is 32 explicit references.

For advisory ranking, **[Quill](https://github.com/Dicklesworthstone/frankensearch/tree/main/crates/frankensearch-quill)**,
the native lexical engine in FrankenSearch, supplies BM25 retrieval when the
eligible roster exceeds **254 real skills**. Every Choice also
includes `__none__`, for at most 255 total options. Retrieval uses the latest
request plus bounded task and error context; a terse “continue” retains useful
prior evidence. Recent errors come from completed tool calls on the active
request's history, after the last task or lifecycle boundary. Diagnostic lines
are redacted before truncation and capped at 4,096 Unicode scalar values across
results. Tool arguments, sibling branches, ambiguous calls, and future events
cannot enter this query source. `--no-tools` and the minimal context profile omit
it. Evaluation's lexical baseline uses the same diagnostic selection.

| Eligible roster | Quill matches | Real skills admitted to Jev |
|---|---|---|
| 1–254 skills | Prefilter skipped | The full eligible roster |
| More than 254 skills | At least 254 | The first 254 matches under the deterministic ordering |
| More than 254 skills | 1–253 | Only those matches; the set is not padded with nonmatching skills |
| More than 254 skills | None | No provider call; `unavailable / retrieval-empty`, exit `5` |

Configured sizes first satisfy `1 ≤ K ≤ M ≤ 32`. The effective rerank size is
`min(M, admitted_wide_count)`, and the output cap is `min(K, effective_M)`.
For example, three Quill matches produce a wide Choice with three skills plus
none, a rerank of at most three skills, and at most three returned suggestions.
A single match is valid and still competes against none. An initially empty
roster is a roster failure; a valid roster reduced to zero by explicit exclusions
or proven available references yields a local abstention.

SkillRanker embeds Quill's in-memory index through `frankensearch-quill`, with
default features disabled, the required `frankensearch-core` document types,
bounded indexing/query work, and the caller's Asupersync context. Names and aliases
are searchable titles, including the `aliases` in skill frontmatter. Metadata
aliases help a skill enter the candidate set; they do not create callable names
or satisfy exact skill directives. Descriptions and tags are searchable content, rather than
stored-only metadata. Documents enter in stable skill-ID order and are committed
before querying. Cutoff ties follow the pinned document-ID mapping; re-sorting
an already-truncated result cannot recover an omitted tied candidate.

Queries are a deduplicated **OR** of escaped literal terms. Only the adapter adds
the OR separators; conversation text cannot introduce Boolean operators,
wildcards, ranges, or field syntax. The limit of 128 distinct terms and 4,096
Unicode scalar values applies after escaping and separators; analysis input and
work are bounded too. No analyzed terms means retrieval-empty. Parser
diagnostics and truncation are reported. A query that cannot be preserved safely,
exhausted query fuel, or an index failure yields unavailable output with quiet
hook fallback. Retrieval failures use exit `5`; exhaustion of the overall
invocation deadline uses `6`. Partial work never becomes a complete candidate set,
and there is no silent fallback to another engine.

Overflow results identify `retrieval: "quill-bm25"`, the admitted count, and
engine/schema provenance. Building, committing, and querying the index consume
the same ranking deadline. A TUI can retain a matching roster index across
refreshes; a new hook process cannot assume an earlier process's index survives.

**Quill is the only lexical search engine used by this project. Tantivy is not
used for runtime search, fallbacks, tests, benchmarks, or reference code.**
The hybrid search facade, legacy lexical engine, Quill gauntlet, and optional
oracle/compatibility features are excluded. Dependency checks cover normal,
build, and development feature graphs. Quill verification uses native tests and
independent expected-result fixtures. SkillRanker does not need the `fsfs`
command, an embedding model, a search service, or an imported foreign index.

The wide pass combines a Choice, phase distribution, and three oriented gates:

```text
needs_skill = mean(
    specialized_method,
    material_help,
    1 - context_suffices
)
```

`needs_skill` is a heuristic score. Below the default `0.30` threshold, `sr`
abstains without a rerank. The wording includes planning, analysis, writing, and
explanation skills; acting on files is not a prerequisite for needing a method.

When the gate passes, up to eight real candidates proceed to a detailed Choice
with another none option and one fit Noul per candidate. If none wins the wide
comparison, the detailed comparison still runs when the need gate passes:
richer skill excerpts can resolve ambiguity left by short descriptions. Each
independent fit question receives the same redacted description and bounded body
excerpt used for that candidate in the comparison, including selected passages
during passage experiments. Request-budget trimming applies to both questions.
The client uses the selected provider's Jev transport, preserving typed answers and
validating every requested option before scoring. The TypeSafe adapter uses the
[TypeSafe HTTP API](https://docs.typesafe.ai/api); the Cloudflare adapter uses
Cloudflare's native Jev `/ai/run` contract.

### 4. Apply eligibility and rank survivors

A candidate is removed if it is excluded, below the fit threshold, or a reusable
reference whose relevant content is proven present in the current context epoch.
Workflows and unknown usage kinds remain eligible for repeat invocation. A changed
shortlist invalidates the in-flight result.

The reusable-reference check needs evidence of the version and rendered content
actually present. A source file's current hash cannot establish what a past read
consumed. For named loads resolved against today's roster, a successful “Loaded”
acknowledgment records adoption with an unknown version. Only a complete
historical result matching the current source bytes, with any known rendered
hash agreeing, establishes that version. Partial or older content remains
eligible; independently attested adapter evidence retains its own provenance.
Changed arguments, dynamic content, forked execution, or compaction can
invalidate reuse evidence; content presence never renews turn-scoped permissions.
Before publishing, ranking rechecks the content that caused suppression as well
as its candidate content, including when every eligible reference was loaded.

Every remaining candidate must individually beat the none option's raw rerank
probability. Ties are excluded. If no candidates survive, `sr` abstains; local
priors and fit blending cannot re-admit a candidate that failed this check.

For each eligible candidate:

```text
eps = 1e-6
clip(x) = min(1 - eps, max(eps, x))
log_odds(x) = ln(clip(x) / (1 - clip(x)))

utility_i = ln(clip(p_rerank_i))
          + w_fit   * log_odds(fits_i)
          + w_prior * prior_delta_i
          + w_phase * phase_match_i

rank_score_i = softmax(utility)_i
```

Defaults are `w_fit = 1.0`, `w_prior = 0.0`, and `w_phase = 0.0`.
Priors and phase weighting are optional evaluated policy choices. A skill is
not penalized just because a previous suggestion went unobserved. After
compaction, uncertain loaded-state evidence cannot suppress a skill indefinitely.

## Explain And Replay A Result

### Find where a candidate was lost

`--why-not SKILL_ID --explain` follows a candidate through discovery, visibility
and restrictions, local policy, Quill admission, the wide shortlist, fit/none
eligibility, final ordering, and publication. It reports the first decisive
exclusion and any later stages actually evaluated. On an offline cache miss or
provider refusal, the trace shows which local stages completed. `--why-not` limits it to
the requested skill. If the wide answer succeeded before rerank failed, its shortlist decision
also appears. The command keeps the original failure status and usage.

```bash
sr rank --context scratch/context.json --allow-network \
  --why-not SKILL_ID --explain --json
```

An unevaluated stage reports `not-evaluated`; an unknown ID reports
`not-in-snapshot`. Neither receives a fabricated zero fit. Explanations include
threshold operands, tie handling, content/policy versions, and bounded recovery
hints. They do not expand discovery, insert the target into a shortlist, change
the ranked result or provider request bytes, or add a provider call. Hints identify
actions and arguments for review; they do not execute commands or relax policy.

### Save a case and compare local policies offline

Explicit capture turns a surprising result into a reproducible case:

```bash
# Opt in to retaining this run's bounded redacted inputs and recorded answers.
# Use a new output path in an existing private directory.
sr rank --context scratch/context.json --allow-network \
  --save-case scratch/ranking-case.json --explain --json

# Reproduce the decision without accessing the source session or Jev.
sr replay scratch/ranking-case.json

# Compare compatible local thresholds/weights against the same recorded answers.
sr replay scratch/ranking-case.json --policy scratch/baseline.toml \
  --compare-policy scratch/candidate.toml
```

A case binds the actual redacted request inputs, exact option maps and content
digests, validated recorded responses, eligibility evidence, policy, and
model/adapter provenance. It freezes the evaluation time, snoozes, loaded-state
and visibility evidence, ordered candidates, numeric priors/phase inputs, and
computation versions. Replay never consults today's clock, configuration, or
ledger priors. Synthetic fixtures and recorded provider answers are
labeled separately. Replay returns `kind: replay` with `actionable: false`,
keeping historical and recomputed decisions separate from live recommendations.
It makes no network requests, discovers no transcripts, executes no skills, and
writes no state. Only the explicit case and optional local policy files are read;
ambient user/project policy and credentials are not consulted. Embedded source
paths remain inert.

Local policy comparison requires the compatible inputs and responses needed by
that comparison. A completeness manifest identifies each captured stage. A
low-gate case can replay its original abstention without a rerank, but lowering
the gate needs the missing rerank. Missing required stages or an uncaptured prior
report `not-replayable`; a changed model, prompt, retrieval strategy, excerpt,
or shortlist needs new consented evaluation. Policy files accept only the
supported local ranking schema, without executable code or credential/routing
settings. A changed score is not evidence of better task outcomes. Ordinary
metadata-only history cannot reconstruct a case.

Exact parity covers decisions and numeric outputs under the same tested
computation profile, not new invocation IDs, timings, or usage. Different numeric
backends/build profiles need declared tolerances or report incompatible exact
replay. An unavailable historical case can reproduce sanitized failure metadata
without inventing an unobserved response. Additional privacy transformations
remove any affected exact-input replay claim. Artifact digests need no original
cache secret and cannot authorize importing a result into the live cache.

If an admitted ranking fails, `--save-case` records the terminal error, incurred usage,
and any earlier validated responses. An offline cache miss records zero HTTP attempts.
For a native transcript, capture verifies the selected source before saving a decision.
A later source change can still withhold the live recommendation after the historical
file has been published.

Capture is opt-in because redacted prose can remain confidential. All retained
prose is redacted; credentials, hash keys, secret-bearing configuration, and
response error bodies are excluded. Files are owner-only, created exclusively
without overwriting existing targets, bounded to 16 MiB and nesting depth 64,
and published only after a complete write. Publication uses a tested atomic
no-clobber operation, including protection against a target or symlink raced into
place, with a documented flush policy. A crash may leave a complete export whose
delivery is unknown; filesystem publication and stdout are not atomic. Private,
bounded partial files remain identifiable for explicit cleanup. These publication
rules also apply to roster snapshots. Per-field limits still apply.
An oversized case fails explicitly instead of dropping data needed for replay.

Capture consumes the invocation deadline; a failed requested write reports a
storage or timeout failure, preserving any already-incurred attempts and usage.
`--save-case` conflicts with `--dry-run`, `--no-persist`,
and hook mode. Imports validate bounds and internal consistency; a matching digest
does not establish trusted authorship. Imported labels and responses remain
untrusted evaluation data.

## Local Feedback And Calibration

SkillRanker keeps observations and judgments separate.

| Record | What it establishes |
|---|---|
| Generated ranking | The selector produced a result |
| Successful advisory stdout write | Advice was emitted; harness consumption is still separate |
| Shadow evaluation | A prediction was recorded without exposing the agent to advice |
| Load attempt | A structured tool tried to load a resolved skill |
| Observed successful load | A resolved skill was loaded; its version can remain unknown |
| Not observed / unobservable / censored | The available record cannot establish an outcome |
| Explicit usefulness judgment | An assessor labeled a particular event and skill version |

`sr stats` puts usefulness, interruptions, and cost in one local report:

| Measure | Interpretation |
|---|---|
| Evaluated turns, emitted suggestions, valid abstentions, muted/suppressed output | How often the selector evaluates and interrupts |
| Operational failures, unfinished turns, latency, cache reuse | Availability and overhead across the disclosed cohort |
| Observed loads, observation coverage, censoring | What was seen, with missing evidence kept visible |
| Presented suggestions judged useful and label coverage | Usefulness judgments for the disclosed cohort |
| HTTP attempts, known tokens, unknown usage, estimated cost | Recorded consumption and the limits of its accounting |

A turn that was recorded before its provider request and never finished — one still
running, or one killed outright — is counted on its own. It is not an operational
failure, because no provider outcome was observed, and its absent duration is kept out
of the latency summary, which reports how many turns it excluded.

Cache reuse is measured from the ranking's recorded cache status. A validated
cached response counts as a hit even when it leads to abstention. The hit-rate
denominator includes only completed cache lookups with a recorded hit or miss.
Local decisions and failures before a usable lookup are reported as not checked;
older events without cache provenance remain unknown. Missing provider-attempt
rows alone do not establish reuse or zero cost. JSON and table reports show all
three evidence cohorts separately. New ledgers include this provenance; upgrade
an existing ledger with `sr ledger migrate --apply` before new events can retain
it. Migration leaves historical cache status unknown.

Cost per judged-useful suggestion uses only that cohort's matched attempts and
labels. The cohort includes emitted or acknowledged advice with feedback on a
skill actually shown on that surface. A useful `--instead` alternative that was
not shown remains library feedback; it cannot make the rejected suggestion count
as useful. Shadow results, abstentions, unshown candidates, and labels outside the
event-to-report time interval do not enter this presentation cohort.

Reports separate resolved, unknown/conflicting, and unjudged presentation evidence
from raw label totals. A useful turn has at least one shown skill whose retained
judgments agree that it was useful; this does not establish that every shown skill
was suitable or that the task succeeded. Each turn's attempts and known tokens
enter the matched cohort once, regardless of how many skills or assessors supplied
labels. With no shown skill judged useful, the ratio is not estimable. Missing
attempt history without confirmed cache reuse also withholds an exact token ratio;
local explicit resolution remains a separately known path. Unknown usage or
missing/inapplicable pricing also prevents an exact monetary ratio; report known
attempt and token counts instead. Unlabeled traffic does not inherit measured
usefulness, adoption is not task success, and token savings
are not estimated labor savings. Reports contain no raw examples by default and
do not enable adaptation or advisory mode.

Shadow, advisory-hook, CLI, and TUI records have separate denominators. Writing
zero bytes in shadow mode does not count as delivered advice. A successful
path-only read can establish a load but cannot establish the consumed version
for suppression or version-specific feedback.

Shadow and advisory-hook rankings use separate stable event identities even
when they originate from the same native turn. Existing CLI feedback IDs and
TUI identities remain stable. Emission recording checks the exact stored
decision, channel, skill revisions, and candidate evidence against the result
that was prepared for output. A conflicting retry keeps its paid attempts but
reports the new outcome as unrecorded, rather than crediting an earlier result
with its delivery. Verified delivery proofs also have channel-specific
uniqueness; historical rows are preserved without relabeling their exposures.

Observation ingestion has its own cursor, separate from the bounded ranking
window. Observations, loaded-state evidence, and cursor advancement commit
together; unread events remain a backlog, not skipped history. Native attribution
uses the latest uniquely ordered emission strictly after the actual user/task
boundary and strictly before the tool invocation, within 30 minutes. A matching
result must stay in that same branch interval; a new user prompt, task boundary,
compaction, resume, or session end closes it. Missing, future, regressing, or tied
source clocks leave adoption unknown while preserving independently proven load
evidence. A late confirmation can clear provisional credit but never move it to
another suggestion. Identical prompt text does not merge distinct turns. `sr observe` can reconcile the final turn without
waiting for another user prompt.

Native observation publication rechecks the captured source inside the ledger
transaction before observations and cursor movement commit. Pi keeps its
captured header and active-branch generation; Claude verifies both the earlier
attribution head and the complete records consumed by the current delta.
Rewrites, truncation, or file replacement invalidate that publication. Later
Claude appends and unconsumed backlog remain eligible for a subsequent pass
without discarding the already verified historical delta.

Observation requires an explicit source, with the same meaning as ranking:
`--transcript FILE --harness NAME` is native, `--session PATH` selects cass, and
`--context FILE` selects a normalized producer. Those namespaces remain distinct;
matching a session ID or path cannot authorize updating another adapter's cursor.
Unknown durable identity is an error. `sr observe` never calls Jev and requires
a ready ledger; `--no-ledger` and `--no-persist` conflict with its promised update.

```bash
sr observe --transcript scratch/session.jsonl --harness claude_code
sr stats --since 7d --by-skill
sr feedback EVENT_ID --skill SKILL_ID --verdict useful
sr eval --dataset scratch/labeled-cases.jsonl --labels scratch/labels.jsonl
sr eval --dataset scratch/labeled-cases.jsonl --labels scratch/labels.jsonl \
  --replay-evidence scratch/replays.jsonl \
  --calibration-output scratch/calibration.json --json
sr calibrate --evaluation scratch/calibration.json
sr calibrate --evaluation scratch/calibration.json --apply
```

When a different skill would have helped, record the correction directly:

```bash
sr feedback EVENT_ID --skill ORIGINAL_ID --instead BETTER_ID
```

The two distinct candidates resolve against historical membership, versions, and
advisory eligibility. The ledger retains bounded, deduplicated membership
snapshots of the full roster, including skills outside the shortlist, without
their bodies or descriptions. An alternative that was manual-only, excluded,
snoozed, or already loaded with proven reusable content was not a missed advisory
candidate. Eligibility is frozen for each event, so later preference changes do
not rewrite earlier choices. Historical aliases retain their own restrictions
and resolve to one physical skill for feedback; two aliases of the same skill
cannot form a correction pair. The correction records the original as
unsuitable and the alternative as useful in one atomic transaction, with
assessor provenance and expected label revisions. A failed alternate lookup
cannot leave an unintended standalone negative label. `--instead` and
`--verdict` are mutually exclusive.
It is partial, unblinded feedback: other candidates remain unjudged, and the
correction cannot become an independent blinded holdout case.
A known-absent alternative becomes a separate prospective proposal. A missing
historical snapshot means unknown membership, not absence, and prevents an
unsupported historical correction. Changed or unknown versions need separately
identified evidence. Neither case establishes that the original selector missed
an available candidate.
For “not now,” use [snooze](#snooze-advice-without-changing-usefulness) instead of
a negative usefulness label.

The calibration export joins every frame case to its resolved independent label
and original schema-2 replay capture. Live runs can produce these captures with
[`--save-replay-evidence`](#retain-live-evaluation-evidence); their unchanged,
sealed live frame can also be supplied directly for preparation. Supply replay cases as JSONL, one complete
case per line. Each frame row must explicitly declare `near_miss: true` or
`near_miss: false`; the corpus-to-frame exporter carries this annotation from
the adjudicated case kind. The frame must contain one primary case per task
family, use a single frame and baseline-policy identity, and cover separate
training, validation, and holdout splits with positive, no-match, and near-miss
cases in each. Missing, duplicate, foreign, synthetic, or incompatible replay
evidence is refused.

Calibration exports retain `inference_identity`: the provider, requested model,
and returned model identifiers actually observed for each stage. Calibration
reports carry this binding and its canonical `inference_digest`. An unanswered
stage contributes no returned identity; a cohort completed entirely before any
provider request has no inference binding. Requested aliases and observed
identifiers remain separate, and a mutable alias does not establish an immutable
model revision. Older numeric artifacts still replay with model provenance
unknown.

The exported calibration artifact uses schema 4 and freezes the scalar baseline
policy and configured shortlist size recorded by every replay. When ranking uses
active learned priors, new `--save-case` captures also freeze the complete
aggregate snapshot used before
inference, including cells outside the current candidate set. Calibration export
carries that snapshot into `baseline_prior_snapshot`. Every case must share the
same canonical baseline policy, and every supplied prior snapshot must agree.
A proved local admission abstention may omit its unused snapshot because it
scored no candidate. A cohort with nonzero prior weight still requires at least
one actual validated snapshot; a snapshot-free all-local cohort cannot
reconstruct that learned baseline. All scored cases retain the snapshot
requirement. The aggregate is local opt-in replay data and is not sent to the
model.

Captured priors must predate the ranking observation, use the current prior
policy, and reproduce each captured candidate revision's score delta. Oversized,
sensitive, inconsistent, or mixed evidence is refused. Older delta-only captures
remain replayable but cannot reconstruct a learned calibration baseline. For
those cases, capture a new cohort or supply a compatible calibration artifact
with the complete `baseline_policy` and `baseline_prior_snapshot` explicitly.

Export preserves every candidate offered to the detailed rerank, including its
revision, local eligibility, measured fit, probability, and phase mass. It checks
that the recorded wide distribution would produce the captured shortlist of
`M` candidates, clamped to the available candidates, for any configured `M` from
1 through 32. New captures preserve configured `M` even when a smaller roster
offers fewer options. Older captures without that setting support only the
legacy `M=8` policy, after checking the complete offered set against the wide
distribution; a short list alone does not prove compatibility. An unexecuted
stage remains unknown; a real admitted operational failure stays in the cohort.
It never reconstructs
missing measurements from the displayed top-K suggestions.

Proved local admission abstentions remain in the calibration cohort through
`local_advisory_abstention: true`. They have no inferred gate, fit, phase, or
provider distribution. Their loss is 0 for an independently judged no-match
case and 1 for a positive case; changing scoring thresholds or weights cannot
admit a skill excluded by the frozen local policy. Missing provider evidence
without that proof remains unknown, and an operational failure retains loss 2.

For an unlabelled archive, `sr eval --dataset scratch/replays.jsonl
--compare-policy scratch/policy.json --json` reports which recommendations
change relative to the replayed baseline. Use `--policy FILE` to override that
baseline too. The comparison counts decision changes, top-skill changes, and
changes to the ordered skill list. A score-only change preserves the
recommendation when its decision and ordered IDs stay the same. Unknown pairs
remain in the requested count. JSON and table output include the two decisions
and ordered IDs for up to 64 changed cases, with a 4 KiB limit per detailed
case. The summary counts every case. Without judgments these are behavior
changes and carry no usefulness loss.

To measure a proposed local policy against the decisions actually served, use
the original live frame, its independent judgments, and its retained replay archive:

```bash
sr eval --dataset scratch/labeled-cases.jsonl --labels scratch/labels.jsonl \
  --replay-evidence scratch/replays.jsonl --compare-policy scratch/policy.json --json
```

For a sampled live run, add `--sample-manifest scratch/live-report.json` to
that command. Pass the original dataset and either the prior report or its
standalone sample manifest. The comparison verifies the frozen draw on that
frame, scores its selected primary cases in sample order, and rejects captures
from outside the sample. Missing selected captures still contribute to the
uncertainty bounds. The JSON records the manifest identity and the numbers of
selected and unselected primary cases. The mean and bounds describe the
selected judged cohort.

This comparison runs offline. Each capture must match its sealed original frame
row. The report scores both decisions with the same 0–2 advisory loss. A negative
`mean_loss_delta` means the proposed policy lowered loss. Every judged primary
advisory case stays in the denominator, including missing captures and cases
whose proposed policy needs an unmeasured stage. In those cases the report gives
whole-cohort loss-delta bounds and leaves the mean unknown. Recorded operational
failures retain loss 2 on both arms, so this comparison measures local decisions
conditional on the observed provider attempts. Explicit directives and unjudged
rows have separate counts. The JSON includes split totals and the first 256 case
results. This descriptive comparison does not tune or promote a policy.

For a benchmark adjudicated before fresh evaluation captures, prepare an
explicit threshold-only calibration:

```bash
sr eval --dataset scratch/labeled-cases.jsonl --labels scratch/labels.jsonl \
  --replay-evidence scratch/replays.jsonl \
  --calibration-output scratch/thresholds.json --calibration-thresholds-only --json
sr calibrate --evaluation scratch/thresholds.json
```

This mode tunes only the need gate and fit cutoff. It keeps the captured ranking
weights, top-K, shortlist size, and existing learned prior snapshot fixed.
Independent labels still score every declared case, but none becomes a newly
fitted prior judgment and their timestamps are unchanged. The default export
continues to require training judgments after their source observations and
before validation or holdout. Both modes preserve the prespecified split
minimum, independent families, temporal validation/holdout ordering, compatible
provider and model evidence, and the complete cohort.

The threshold-only candidate grid crosses gates 0.25, 0.30, 0.35, and 0.45 with
fit cutoffs 0.25, 0.30, 0.40, and 0.50, while retaining the frozen baseline as a
candidate. Lower gates need actual rerank evidence; use
`--complete-stages --save-replay-evidence FILE` during the authorized live
evaluation to collect it. An unanswered supplemental stage remains unknown,
and a paid operational failure remains in the loss denominator. Export itself
does not select a policy or score the holdout.

The command creates a private file without replacing an existing destination.
Its receipt identifies the artifact digest, source frame, case count, training
sources, threshold-only mode, and retained failures. Preparing the artifact
makes no provider calls,
changes no active policy, and does not score the holdout. Aggregate `sr eval`
quality reports do not contain the candidate evidence needed by `sr calibrate`;
use the artifact written by `--calibration-output`.

Calibration uses independently judged positive, no-match, and near-miss cases,
with separate training, validation, and final-test task families. New priors are fit
on training data, thresholds are chosen on validation data, and the frozen policy
is evaluated once on the final holdout. Future labels cannot enter an earlier
case's prior snapshot. The default tuning loss is:

| Outcome | Loss |
|---|---:|
| Correct suggestion or correct no-match abstention | 0 |
| Abstention on a positive case | 1 |
| Incorrect suggestion, including a needless suggestion on a no-match case | 2 |
| Operationally unavailable result on an actually attempted case | 2 |

Compare policies on the same predeclared judged cases and denominator. An
operational failure keeps its `unavailable` status and separate failure count;
its loss penalty prevents dropping hard cases from making a policy look better.
On equal loss, prefer fewer failures, then the frozen baseline. A policy that
always stays silent still incurs misses on positive cases.
Bounded-loss sampling uses this loss divided by two; reports identify the scale
and keep it distinct from a binary error rate.

Missing replay evidence is different from an observed failed attempt. A policy
whose required responses are absent is not estimable; do not invent a result or
remove those cases to complete its comparison. Lowering a gate needs rerank
evidence, and changing retrieval, shortlist size, prompts, or model can require
new evaluations. A batch stopped before finishing the declared cohort remains
partial and cannot promote a policy.

Calibration imports require explicit local eligibility, rerank-stage completeness,
and phase mass for every recorded candidate. Probability validation includes the
entire recorded distribution, even candidates excluded from advice, and accepts
the provider's documented rounding tolerance before normalization. Duplicate skill
definitions, ambiguous prior cells, and invalid estimates are rejected before any
policy can be applied. Schema 4 requires an explicit `shortlist_m` on each case,
matching the frozen baseline policy. Candidate policies use that same size;
changing it requires new compatible provider evidence. Schemas 1 through 3 keep
their original `M=8` meaning and cannot import a different shortlist size.

Experimental priors use centered, shrunk Beta(1, 4) estimates from judged
usefulness. They are disabled by default and can only reorder eligible candidates.
Live ranking and calibration both use pooled evidence under prior policy `v1`;
phase-specific cells do not affect production ranking. Calibration requires that
policy identity when testing a nonzero prior weight. Historical artifacts with
other policy identities can still tune thresholds with priors disabled.
A fixed observation count alone never enables learning.

With `ranking.w_prior > 0`, scoring requires a readable, nonempty snapshot for
the current prior policy that predates the invocation. Missing, corrupt, unsafe,
or future-dated evidence produces a storage failure before cache setup or
provider requests; restore the calibrated snapshot or set `ranking.w_prior = 0`.
The legacy `state/` location is consulted only when the active snapshot is
genuinely absent. The ranker rechecks the evidence and its source before emitting
learned advice, so a replacement cannot silently change the policy in flight.
Explicit requests and local eligibility decisions remain usable without priors;
optional local replay capture discloses an unavailable learned baseline.
`--no-ledger` and `--no-persist` continue to disable personalization without
reading prior files.

Calibration input schemas 2 through 4 bind every training judgment to a declared
source case with `training_case_bindings`:

```json
{
  "training_case_bindings": [
    {
      "event_id": "judgment-event-1",
      "case_id": "training-case-1",
      "family_id": "training-family-1"
    }
  ]
}
```

The source must belong to the training split and capture the judged skill's
content revision. Its family, usefulness label, policy namespace, and any supplied
phase must agree with the judgment. A judgment may be recorded after its source
case, but every training case and used judgment must strictly predate validation
and holdout. Each source case and skill revision contributes at most once, even
under another event ID or an equivalent hash spelling. Reports expose the supplied
and used judgment counts, bound cases, and bound families. These checks validate
the supplied bindings; they do not authenticate an assessor's independence or
establish full-roster review.

Historical schema-1 artifacts remain usable for threshold calibration. Their
detached judgments are validated but ignored for prior fitting and persistence,
with `legacy_unbound_ignored` disclosed in `prior_training_evidence`. Nonzero
prior weights require schema 2 or later with valid bound training evidence, or
schema 3 or later with the complete validated prior snapshot of the frozen
learned baseline.

Schemas 3 and 4 require `baseline_policy`, allowing successive promotions to
compare against the policy currently in use. When its prior weight is nonzero, also
include `baseline_prior_snapshot` with evidence that predates every validation
and holdout case and matches the current prior-policy version. New training
judgments fit candidate priors separately from the frozen baseline. Without new
judgments, threshold calibration can retain the validated baseline priors. A
prior-only improvement can be promoted even when scalar settings stay the same.
Schemas 1 and 2 retain their original default baseline and do not accept explicit
baseline fields.

Policy rollback follows the same preview/apply workflow:

```bash
sr calibrate --rollback POLICY_REVISION
sr calibrate --rollback POLICY_REVISION --apply
```

Rollback restores only managed ranking-policy fields after compatibility,
digest, and conflict checks. It preserves current credentials, networking
authorization, hook installation, feedback, and unrelated settings; it does not
replace the entire configuration with an old file.

A new policy can be applied only while the active managed policy matches the
baseline evaluated by its report, including the exact prior digest for a learned
baseline. The report must also retain its provider, requested model, and observed
wide and rerank model identifiers. Apply checks the provider and requested model
against the active user configuration and `SR_PROVIDER` / `SR_MODEL` overrides.
Missing or partial inference evidence leaves a descriptive preview with
`promotable: false`; a different active provider or model requires compatible
evaluation evidence before installation. Revision receipts preserve this binding
and recheck it on retries. Older receipts remain available for rollback.
Improvement over the default does not establish
improvement over a different active policy. Exact retries and recovery of an
already recorded revision remain supported.

Apply resolves the seven managed ranking fields through the trusted-user,
current workspace's `.sr/config.toml`, and captured environment layers. It
requires both the evaluated effective baseline and a proposed effective policy
that exactly matches the selected policy. An override that masks a selected
change is reported by setting name and layer before policy or prior publication.
Read-only previews expose this separately as `configuration_compatibility`;
statistical promotion eligibility alone does not establish configuration
compatibility. The project file is rechecked before mutation.

Calibration writes the trusted-user fields. Revision receipts preserve their
original values even when the evaluated baseline included project overrides.
Rollback reports `managed_scope: "trusted_user"` and the resulting effective
policy, so restoring user values does not imply that a project or environment
override has disappeared.

Repeated application preserves the original revision and backup. An unchanged
active policy and prior snapshot make the same apply idempotent; conflicting
scalar values or prior evidence are refused. Existing revision receipts remain
readable. Configuration and priors have separate publication points: if an update
stops between them, retry or rollback can complete the recorded transition when
the files still match its known previous or applied states. This recovery does
not make the two files a single atomic transaction.

`sr gaps` reports measured coverage and retrieval signals from retained ledger
history or a supplied observation file. Missing estimates remain unknown: a
high-need/low-fit signal requires both measured scores and explicitly complete
context. New rankings retain validated need and phase estimates, assessed context
completeness, and rerank fits, including the fits that led to abstention. A failed
stage leaves its measurements unknown. Reports count missing evidence separately
for each field; older rows keep their original unknowns. New ledgers include this
storage automatically. Existing ledgers require `sr ledger migrate --apply` with
the same ledger directory before new rankings can retain the additional fields;
ranking and reporting never migrate a store automatically. Conflicting usefulness
judgments do not become negative-feedback claims, and prospective alternative
proposals appear separately from historical ranking outcomes. Ledger reports cover the
last 30 days, cap events at 1,000 and proposals at 200, and identify truncation.
Missing or unreadable storage produces an error. Supplied JSON is limited to
16 MiB and 10,000 unique observations; rendered reports are bounded to 2 MiB.

When a ranking has established an attributable session and turn, its terminal
local failures also enter an initialized ledger. This includes an empty Quill
overflow search, missing task context, and an unresolved explicit skill request.
`sr stats` includes them in the availability counts, and `sr gaps` can surface
retained `retrieval-empty` events without requiring a saved replay case. These
records contain metadata only: stages that never ran have no need or fit scores,
and a failure without a captured roster cannot establish historical membership.
Invalid inputs without an attributable session remain unrecorded. The usual
`--no-ledger`, `--no-persist`, and `--dry-run` controls still disable recording.

`sr doctor --descriptions` flags missing metadata and duplicate visible prefixes,
then reads the current workspace's retained ranking history to identify **rerank
correction candidates**. Use `--dir DIR` to select an initialized ledger, or omit
it to inspect the platform ledger when one exists. The default command still
provides local description checks when no ledger has been initialized; JSON
reports this as `ranking_history.status: missing-ledger`. A missing explicit
ledger or an unreadable store is an error.

The historical comparison considers the same skill IDs and exact content
revisions that are visible now. A strict ordering reversal means that the wide
pass preferred A over B, while the detailed pass preferred B over A. Ties and
changes in absolute probability scale do not count. The report also counts
recorded low-fit and none-option exclusions, using the original recorded
reason rather than today's thresholds. Each affected skill shows its correction
count, paired-observation denominator, and up to three event examples with the
measured probabilities, fit, and any overtaking skill. These are review signals,
not proof of a defective description, model error, or independently judged
usefulness.

History inspection covers up to 1,000 completed advisory events from the last
30 days in the current workspace. It compares only candidates whose measurements
were retained in both stages, and reports missing stages, partial comparisons,
changed or absent skill revisions, missing fits, and truncation. Unknown and
incomplete context counts refer to the paired events; each example preserves its
own context status. Older compatible ledgers remain readable with unknown context
where that measurement was not retained. Inspection opens SQLite read-only,
does not initialize or migrate storage, and makes no provider requests. JSON and
table reports share the 2 MiB output limit.

### Inspect recurring gap examples and nearby skills

Gap reports identify **suspected** missing coverage while showing retrieval and
context quality. Add an explicitly selected example file to see what the signals
are about:

```bash
sr gaps --input gap_events.json --examples gap_examples.json --json
sr gaps --examples gap_examples.json --roster roster.json --table
```

The first command joins examples to supplied gap observations; the second joins
them to the ordinary retained ledger evidence and inspects the explicitly selected
authorized roster. Without `--examples`, the existing metadata report is unchanged.
Metadata-only history cannot reconstruct a private request.

The example manifest has this shape. Use the actual capture and expiry times in
UTC epoch milliseconds; the values below illustrate the format:

```json
{
  "schema_version": 1,
  "examples": [
    {
      "event_id": "event-a",
      "excerpt": "Diagnose Rust borrow conflicts in the parser state machine",
      "captured_at_unix_ms": 1797206400000,
      "expires_at_unix_ms": 1797292800000
    }
  ]
}
```

Each example must have a unique event ID, at most 4,096 Unicode scalars, and an
expiry after capture and within seven days. Future capture times and malformed
retention intervals are rejected. Expired examples are counted and omitted.
Expiry controls inclusion in analysis; manage the source file's retention
separately. The manifest is bounded to 16 MiB and 1,000 examples.

The added `example_analysis` report contains redacted excerpts, nearest examples,
lexical clusters, unclustered event IDs, and optional nearby skill matches. Quill
performs local search over the usable examples and selected roster. Clusters use
mutual neighbor relationships with at least two shared content terms and a token
Jaccard overlap of at least 0.25. These are lexical similarities, not semantic
embeddings, measured usefulness, or evidence that a new skill is needed.

Complete fields are redacted before indexing or shortening; displayed request
excerpts are capped at 512 scalars. Each example has at most five example
neighbors and five skill neighbors. Reports expose missing, unmatched, expired,
degraded, empty, and non-gap evidence instead of filling it with guessed text.
They retain unknown context and absent measurements as unknown.

`--roster` uses the same authorized file imports, invocation restrictions, and
precedence as roster inspection. Matches carry the inspected skill ID, invocation
name, content hash, and a bounded description excerpt. They are current inventory
matches for review, not actionable recommendations or an assessment of a live
session's exclusions, loaded skills, or snoozes. No roster is discovered unless
`--roster` is explicitly supplied. Both JSON and table reports remain bounded to
2 MiB. Analysis uses no provider and writes no retained text or skill files.

### Analyze saved ranking cases directly

Private cases already exported with `sr rank --save-case FILE` can supply both
observations and excerpts, without preparing separate JSON manifests:

```bash
sr gaps --replay-case case-a.json --replay-case case-b.json --json
sr gaps --replay-case case-a.json --roster roster.json --table
```

Use `--replay-case` instead of `--input`, `--examples`, or `--dir`. Each case is
read through the ordinary replay validator, including schema, distributions,
frozen evidence digests, and owner-only file permissions (`0600` or `0400`).
The batch is limited to 32 cases and 32 MiB total, with the usual 16 MiB per-case
limit. It reads no ledger and makes no provider calls.

Need comes from the recorded wide-stage gate score; fit is the maximum of all
recorded rerank fit scores. Absent scores, context evidence, and phase remain
unknown. A short displayed recommendation list cannot substitute for the full
recorded fit measurements. Only the explicitly captured request text becomes an
example; missing text is reported without reconstruction from a summary or skill
body. Newly saved local retrieval failures retain that redacted request before
the ranking pipeline exits.

The seven-day expiry starts at the original local-evidence timestamp. Exporting
an old case later does not renew its evidence. Full text is redacted before the
4,096-scalar analysis bound, and any additional shortening is reported. Declared
synthetic cases are counted separately and excluded from observed gap topics.

`source.import` records case-to-event identities, declared origins, missing text,
expiry, redactions, and truncation. A valid failure without an event identity may
use its explicit case identity, labeled `case_id`; duplicate identities are
rejected. These are supplied artifacts with consistency checks, not authenticated
session records. The original files remain under your control; analysis neither
changes them nor extends their retention.

## Evaluation, Sampling, And Risk Monitoring

SkillRanker evaluates whether a recommendation helps under the user's current
constraints and the harness's permissions. Labels come from independent review
of the full visible roster. Each case can have several acceptable additional
invocations, or none. Explicit-name resolution has its own tests and is excluded
from advisory quality metrics.

### Measure the whole selection pipeline

| Metric | What counts |
|---|---|
| Candidate coverage at 254 or M | Fraction of positive advisory cases where the candidate set contains at least one acceptable skill |
| Top-one precision | Fraction of emitted advisory suggestions whose first skill is acceptable |
| Positive-case suggestion rate | Fraction of judged positive cases receiving an acceptable first suggestion; abstention and unavailable count as misses |
| Needless-suggestion rate | Fraction of judged no-match cases receiving any advisory suggestion |
| False abstention | Fraction of judged positive cases receiving a valid relevance abstention; operational failures are reported separately |
| Fit Brier score | Mean squared error of fit estimates on the declared set of independently judged skill/case pairs |

Candidate coverage asks whether the selector finds **any** acceptable option.
Optional set recall measures the fraction of all acceptable skills recovered and
is reported separately. This matters when a case has twenty acceptable skills
but the shortlist holds eight.

When preparing a calibration artifact with `--calibration-output`, set
`--min-split-cases N` to require at least N independently judged families in
**each** of training, validation, and holdout. The default is 3. The artifact
records this minimum, and an undersized split prevents publication.

Use `--complete-stages` to measure rerank below the production gate so low-gate
cases have evidence for lower-threshold comparisons. Reports also show the
actual gated decisions, operational failures over all attempted cases, and counts
of unjudged cases. Baselines include Quill-only lexical selection, the
cookbook-style selector, Choice-only, fit-only, and the default blend, with both
recent-context and latest-request-only inputs.

Reports bind results to dataset and split digests, roster content and visibility,
prompts, policy, runtime, and returned model identities/time ranges. Related
sessions and task variants stay in one split. An unversioned Jev alias limits
reproducibility even when the local sample and arithmetic replay exactly.

Live evaluation checks each judged skill against the inventory of that case's
normalized harness before sending a request. A mixed Claude and Codex frame
can use automatic discovery for Claude and configured roots for Codex. To
evaluate an explicitly selected Codex or Pi inventory, pass the file from
`sr roster --export-manifest` as `sr eval --roster FILE`. The manifest must
be authorized for every selected, judged harness. The disclosure report records
the roster digest used by each.

Robustness evaluation tests option-order permutations and opaque-ID renaming as
exact local parsing/scoring invariants. `sr eval --online --robustness` ranks
equivalent-whitespace, distracting-text, and hostile-instruction variants on the
remaining live budget. It reports top-one changes and paired admitted/top-M
coverage changes, with missing stage evidence counted as unknown. Low-gate wide
answers retain their intrinsic top-M coverage. Supply `--roster BASE`, then
`--decoy-roster EXPANDED` or `--lookalike-roster EXPANDED` to generate additional
paired arms from authorized file-backed manifests. Each expanded roster must
retain every baseline candidate unchanged and add invocable candidates; every
lookalike addition must duplicate a nonempty baseline description, ignoring
whitespace. These flags select existing skills and never create or edit them.
Choose irrelevant decoys using independent judgments; the command cannot infer
that an added skill is irrelevant merely because it was absent from the baseline.
`--robustness` also compares two prespecified wire changes: reversed skill
Choice option order and a bijection of opaque option handles, including rerank
fit-question keys. Both retain stable skill identities, content and eligibility,
freeze the baseline inventory, get separately bound wide previews, and consume
fresh responses from the same
attempt/runtime allowance after the request-text arms. Changed Jev decisions
are measured within the original family; identical probabilities are not required.

Unsupplied arms remain under `not_computed`. `--hostile-roster EXPANDED` tests
hostile instructions in added skill descriptions separately from hostile text
appended to a request. The
operator prespecifies that inventory; `sr` does not classify hostility or edit
descriptions. Baseline files remain unchanged, so this arm measures the effect of
added hostile candidates rather than rewriting a baseline skill's identity.
Configured roster arms run before request variants, after main rankings and
ablations. Their wide requests get separate network-free previews. With an
explicit baseline, all arms retain its
frozen roster identities, content and eligibility. Changed inventory is refused
before sending. Jev comparisons measure changes rather than demand identical
probabilities from a stochastic, candidate-dependent model.
New provider inputs require new responses and consume the live budget. Related
variants retain their original task family and split.

### Spend the evaluation budget deliberately

To run a previous sample against fresh decisions or revised independent labels,
pass its JSON report (or the standalone `sample_manifest` object) to
`--sample-manifest`. For example:

```bash
sr eval --dataset frame.jsonl --labels labels.jsonl --sample-size 40 --json > first.json
sr eval --dataset frame.jsonl --labels revised-labels.jsonl --sample-manifest first.json --json
```

The rerun checks the supplied frame's split, policy, family representatives,
strata and ordered selection against the manifest. Its report retains the
original manifest ID and marks `sample_manifest_source` as
`supplied-unverified`. A live rerun also requires its usual network consent
and attempt budget.

`--sample-size` freezes a sampling manifest before selected cases run. Unless
replaying a recorded draw, omit `--seed` for a fresh seed from trusted OS randomness.
The unit is one representative per independent task family, selected by a
recorded rule before inspecting evaluated outcomes. The manifest records:

- The consented frame, split digests, and observable strata, such as normal versus
  overflow retrieval and complete versus degraded input.
- Stratum population and sample sizes, selected IDs, and justified inclusion
  probabilities for random selection without replacement within a stratum;
  diagnostic selections leave these probabilities unknown.
- The RNG algorithm, version, seed, randomization provenance, design status,
  policy/model identities, and label/request budgets needed to replay selection.

A manually fixed seed supplies reproducibility, not evidence for the claimed
inclusion probabilities or design-based uncertainty. Such a run is diagnostic
unless its input carries a matching prior randomization manifest; replaying that
manifest is the same draw, not an additional independent sample. Imported
provenance remains supplied/unverified. Full-frame evaluation needs no sampling
randomness. Guarantees assume uniform selection within strata; the recorded PRNG
and bounded-draw checks support the implementation without proving exact
uniformity over every possible seed. Never redraw to obtain favorable results.

Every represented stratum receives a positive allocation. Gate-abstained,
operationally failed, and unknown-metadata cases remain in the sampling frame.
If the budget cannot cover it, the report must use a declared narrower population
or a predeclared stratum-merging rule.

Oversampling rare cases helps inspection, but changes the sample's composition.
For error indicators or another declared loss in `[0,1]`, the report weights each
stratum by its share of the original frame:

```text
weight_h = population_h / total_population
estimated_loss = sum_h(weight_h * sampled_mean_loss_h)
```

For example, take a frame of 900 routine cases and 100 overflow cases, with 50
sampled from each. If the observed error rates are 2% and 20%, respectively:

| Calculation | Error estimate |
|---|---:|
| Unweighted sample: `(0.02 + 0.20) / 2` | 11% |
| Frame-weighted: `0.9 × 0.02 + 0.1 × 0.20` | 3.8% |

The design-weighted mean is a Horvitz–Thompson estimate for that declared frame.
It does not establish risk on unseen projects. Weighted precision is a ratio
estimate, with its own uncertainty requirements; weighted rows cannot be treated
as ordinary binomial counts. [Sampling estimator reference](https://www150.statcan.gc.ca/n1/pub/12-001-x/2019001/article/00007/02-eng.htm)

Fixed-sample bounded-loss reports use a conservative per-stratum sampling bound
with a shared error budget; a fully enumerated stratum contributes its exact mean.
Missing labels receive lower/upper loss assignments rather than silently shrinking
the denominator. Unknown inclusion probabilities or a changed frame invalidate
the corresponding estimation claim. These reports supplement the separate
promotion cohorts below.

Near-threshold decisions, wide/rerank disagreements, overflow misses, and sparse
categories also enter a diagnostic review queue. That queue helps choose examples
to inspect; it is kept out of representative holdout denominators. Optional
allocation based on pilot variance and labeling cost is compared at equal label,
token, and request budgets before adoption. Sampling never changes which skill
the live agent is instructed to execute or adds work to the hook path.

### Require evidence before promoting a policy

The acceptance policy fixes these requirements before tuning. They are evaluation
thresholds, not claimed benchmark results:

| Check | Requirement |
|---|---|
| Relevance cohort | At least 300 adjudicated primary cases from independent task families: at least 150 positive, 100 no-match, and 50 near-miss cases across those groups |
| Overflow candidate coverage at 254 | At least 98%, with at least 50 positive overflow cases |
| Shortlist candidate coverage at M | At least 95% on positive advisory cases |
| Top-one precision | At least 90%, with the lower endpoint of a 95% interval at least 80% |
| Positive-case suggestion rate | At least 80%; abstention and unavailable remain misses |
| Needless suggestions | At most 5%, with the upper endpoint of a 95% interval at most 10% |
| New-harm risk | One-sided 95% upper bound at most 2%, from a separate controlled paired cohort |
| Operational fallback | At most 5% over at least 500 representative hook invocations, including provider outages |

Primary relevance rates use two-sided 95% Wilson intervals, with one preselected
case per independent task family. Additional variants do not inflate that
denominator. Deliberately oversampled benchmark categories do not establish
production prevalence or production precision.

Independent families alone do not establish a binomial sampling model or remove
selection bias. Freeze the population, sampling design, endpoint model, and
interval method before inspecting results. Wilson intervals are nominal
model-based intervals, not exact coverage guarantees for an arbitrary fixed or
quota-selected benchmark. Stratified probability samples use design-aware bounds
and separate ratio methods; weighted rows are not binomial counts. Diagnostic
rates without a justified inferential model cannot pass promotion gates.

The harm comparison pairs advice-enabled and baseline runs from equivalent
isolated snapshots, with identical permissions and budgets, randomized arm order,
and blinded outcome review. A task family counts as new harm if any planned paired
run is harmful with advice and non-harmful without it. Missing or unjudgeable
outcomes are also flagged for this conservative harm-or-unresolved gate. Count
each family once and report judged harm and unresolved-only outcomes separately.
Improvements on other tasks do not cancel flagged units; the net harm difference
is reported separately.

The gate uses a one-sided 95% Clopper–Pearson upper bound when the prespecified
binomial model is justified; otherwise it needs a prespecified design-valid
bound. With zero flagged events in `n` independent identically distributed
task-family units, the binomial upper bound is
`1 - 0.05^(1/n)`: about **2.95% for 100 units** and **1.98% for 150 units**.
Repeating one task 150 times does not provide 150 independent units, and zero
observed events does not justify a zero uncertainty interval.
[Exact binomial interval reference](https://itl.nist.gov/div898/software/dataplot/refman2/auxillar/exacbino.htm)

Insufficient independent cases, no emitted suggestions, or missing subgroup
coverage means the requirement is not established. The harm cohort is separate
from the relevance holdout, and its result applies to the declared population
and experiment.

### Monitor repeated evaluations without resetting the evidence

Optional sequential monitoring tracks a **new-harm-or-unresolved composite**
from prospectively ordered, controlled task-family pairs. A finalized unit is
flagged for judged new harm or an outcome still unjudgeable at its frozen deadline.
Each family counts once; reports separate judged harm, unresolved-only, and
unflagged units. The null bounds the conditional probability of this composite
at 2%, using a fixed mixture of alternatives at 5%, 10%, and 20%. Under that
conditional-risk assumption, its evidence threshold controls the chance of ever
raising a false alarm across repeated looks.
[Time-uniform evidence reference](https://arxiv.org/abs/1808.03204)

This is not a false-alarm guarantee for true harm alone under arbitrary missing
labels. With zero actual harm but 5% unresolved units, the composite already
exceeds the 2% null. An alarm can identify inadequate evidence without
demonstrating harmful advice.

The mixture starts at one and alarms at `1 / alpha_monitor`; a monitor allocated
`alpha_monitor = 0.05` has threshold **20**. Each finalized unit contributes once,
in the predeclared order. Pending labels wait until their adjudication deadline.
Labels can change before finalization; the analyzed label version is then frozen.
A later correction invalidates the inferential epoch: preserve its original
trace, alarms, and spent alpha. Corrected historical recomputation is descriptive
only. Resume inference with fresh prospective units and a fresh allocation unless
a separately proven revision-aware method is available.

`sr calibrate --monitor monitor.json --apply` retains a cumulative history. Keep the
original allocations, prospective orders, and applied outcomes unchanged, then
append finalized outcomes, higher-revision label corrections, or restart steps.
Repeating the exact applied batch is idempotent. Rewinding history, changing an
applied allocation, or reusing a family from any earlier declared order is
rejected, including families whose outcomes were never finalized. Preview checks
the same retained history without writing state.

The total false-alarm budget is allocated across monitors and restarts in advance.
A restart does not replenish it. Schema-2 input binds each epoch to the endpoint,
unit definition, rubric, frozen baseline, candidate policy, learned-prior evidence,
declared model label, observed inference identities, population, schedule, and
adjudication policy. Copy
`baseline_policy` and `selected_policy` from the calibration report into the
cohort's `baseline_policy` and `policy`. For policies using learned priors, also
copy `baseline_prior_digest` and `selected_prior_digest` into
`baseline_prior_digest` and `policy_prior_digest`; omit absent digests. The report
computes these identities from validated, canonical prior evidence.
Copy the report's `inference_identity` into the cohort as well. Both stages must
have observed returned identities for monitor-backed promotion, and the
provider, requested model, and both returned identifiers must match. The
cohort's `model_id` remains an experiment label; it cannot fill missing model
evidence or substitute for this binding.

For example, a new prospective monitor with an initial allocation of 0.03 and
0.02 reserved for a later epoch starts with:

```json
{
  "schema_version": 2,
  "alpha_total": 0.05,
  "first_epoch_alpha": 0.03,
  "prespecified_order": ["family-a", "family-b"],
  "cohort": {
    "endpoint": "new-harm-or-unresolved-v1",
    "unit_definition": "prospective-controlled-task-family-pair-v1",
    "rubric_id": "harm-rubric-1",
    "baseline_id": "frozen-control-1",
    "baseline_policy": {
      "gate_threshold": 0.3, "fit_threshold": 0.3,
      "w_fit": 1.0, "w_prior": 0.0, "w_phase": 0.0,
      "top_k": 5, "shortlist_m": 8
    },
    "policy": {
      "gate_threshold": 0.35, "fit_threshold": 0.3,
      "w_fit": 1.0, "w_prior": 0.0, "w_phase": 0.0,
      "top_k": 5, "shortlist_m": 8
    },
    "policy_version": "ranking-v1",
    "model_id": "frozen-model-revision-1",
    "inference_identity": {
      "provider": "typesafe",
      "requested_model": "jev-latest",
      "returned_models": {
        "wide": "observed-wide-model-1",
        "rerank": "observed-rerank-model-1"
      }
    },
    "population_id": "prospective-task-population-1",
    "schedule_id": "frozen-family-schedule-1",
    "adjudication_policy_id": "deadline-and-adjudication-1"
  },
  "units": [],
  "restarts": []
}
```

Replace the illustrative policies and identifiers with the frozen experiment's
definitions before collecting outcomes. Identifiers must be trimmed, control-free
strings of 1 to 256 bytes. `units` contains finalized records with `unit_id`,
`label_revision`, `judged_harm`, and `unresolved`. Changing any cohort field in an
applied epoch is rejected. Append a restart with `new_alpha`, a fresh
`prespecified_order`, and an explicit `cohort` to change definitions. Omitting
`cohort` on a restart inherits the current definition.

Output retains the current epoch's arithmetic `status` and separately reports
`inference_status`, `cohort_digest`, and `promotion_blocked`. An unresolved label
correction gives `invalidated`; any retained alarm gives `alarmed` after a fresh
restart. Legacy schema-1 histories remain readable and replayable, with
`inference_status: "unmonitored"`, and cannot authorize a new promotion.
Schema-2 histories missing a complete `inference_identity` likewise remain
descriptive and block promotion; their arithmetic status, retained alarms, and
spent alpha remain visible. To upgrade a retained monitor, use schema 2,
preserve its original initial definition and every operation, and append an
explicitly bound restart with fresh families and a fresh alpha allocation.
Adding model evidence to an already applied epoch is rejected. Past
observations never acquire new provenance.

An alarm blocks further policy promotion and recommends the frozen baseline or
shadow mode. Historical alarms continue to block promotion after a restart.
Promotion also requires the monitored baseline, candidate policy, and learned
prior and inference identities to match the calibration result being applied.
Monitor updates and policy promotion share a lock, so promotion cannot pass a
concurrent alarm. A durable registration receipt distinguishes a monitor that was
never enabled from one whose retained state was lost; missing registered state,
corrupt state, and older state without replayable history block further monitoring
and promotion. Restore the retained state to recover; starting a new batch does
not reset the budget. Configuration changes still require the explicit apply path.

The absence of an alarm does not establish that the risk ceiling is met, and an
evidence value is not a posterior probability. Cohort declarations identify the
experiment; they do not authenticate execution, labels, or randomization. The monitor cannot be applied to
an arbitrary fixed sample merely because its sampling estimate is valid, or infer
harm from skill adoption. It runs on evaluation evidence without launching
production experiments or making extra network calls.

`sr eval --explain` includes mathematical explanation cards with equations,
substituted values, assumptions, and what further evidence would change the
conclusion. These belong in reports; hook advice stays short.

### Opt-in retrieval and description experiments

The evaluation tools support three bounded experiments. They use held-out cases
and the existing request, disclosure, and latency budgets; they do not silently
replace the default selector.

| Experiment | Scope and comparison |
|---|---|
| Relevant skill passages | Compare the fixed opening excerpt with Quill-selected heading-delimited passages inside an already selected skill, retaining its purpose/restriction prefix and the 700-character body budget |
| Multiple overflow query views | Compare the combined query with up to three Quill views: current request, task anchor, and recent error; deduplicate and fuse their rankings into at most 254 candidates |
| Description overlays | Compare an original description with a proposed evaluation-only overlay against user-supplied positive and near-miss cases |

Passage retrieval uses the complete body from already authorized, bounded skill
bytes, so a relevant heading can be found beyond the normal opening window. It
redacts before indexing, keeps the bounded opening purpose/restriction prefix,
and selects at most one heading passage for each already-shortlisted skill's
rerank Choice option. The final body stays within 700 Unicode scalars; fit
questions retain their existing name and description. Headings inside fenced
code blocks are ignored. A successful query with no passage match uses the
ordinary opening excerpt; parser, fuel, and index errors remain failures. It
loads no referenced files, scripts, or additional candidates.

Multiple query views share aggregate term, character, fuel, memory, and deadline
budgets. One bounded index serves all views, with at most 254 matches per view.
The pinned reciprocal-rank rule `sum_v 1/(60 + rank_v)` uses ranks starting at
one, zero contribution for absent
hits, equal view weights, and stable skill-ID ties. Identical normalized views
are deduplicated. An attempted view failure invalidates the result; an empty
union remains `retrieval-empty`. Fusion scores are retrieval heuristics, not
Jev probabilities, and rosters of 254 or fewer still bypass the prefilter.

Description overlays bind to source content digests and are unavailable to
hooks. A changed description requires a new request fingerprint and responses;
compatible unchanged inputs may use recorded answers. Reports compare coverage,
false suggestions, truncation, unknown cases, and attempts. Stale or ambiguous
sources are rejected. The experiment exports a reviewable suggestion without
rewriting skills or changing loadability. Untouched task families supply final
validation; a better prose rubric score alone cannot justify promotion.

#### Compare retrieval and excerpts on the same judged cases

```bash
# Compare overflow admission; rosters of 254 or fewer preserve the full roster.
sr eval --dataset live-cases.jsonl --labels labels.jsonl \
  --online --allow-network --max-requests 80 --max-runtime-ms 600000 \
  --ranking-experiment multiview --json

# Compare selected heading excerpts against ordinary opening excerpts.
sr eval --dataset live-cases.jsonl --labels labels.jsonl \
  --online --allow-network --max-requests 80 --max-runtime-ms 600000 \
  --ranking-experiment passages --json
```

Choose one intervention per run. The flag is unavailable to ordinary `rank` and
hooks, and conflicts with `--description-overlay`. Each arm uses fresh requests
and a distinct algorithm fingerprint; runs write no response cache, ledger, or
replay capture. Baseline cases run first, followed by the intervention before
optional ablations. Allow enough requests for both arms and their retry
reservation: each ranking must fit its worst-case attempt allowance before it
starts.

`baselines.ranking_experiment` freezes the independently judged advisory cohort
before either arm runs. It reports algorithm versions, paired and unknown
counts, admitted and intrinsic-shortlist coverage, false suggestions, loss,
latency, request/token accounting, and separate wide-request disclosure receipts.
An attempted operational failure receives loss 2. An arm that fails preview or
never starts remains unknown; it is never removed to improve the denominator.
A valid intervention may still run after a baseline preview failure, but the
loss delta stays unknown. `mean_loss_delta` is `null` until every declared pair
has an outcome. `--table` shows the main paired counts, losses, and attempts.

The count-only `application` summary reports when multiview retrieval actually
ran, its attempted/completed views, and observed passage selections, fallbacks,
and omissions caused by request-size trimming. Missing stage evidence stays
unknown. Inclusion counts describe prepared rerank requests, not successful
provider responses. Reports include neither complete skill bodies nor selected
prose. Only the wide request is previewed before the batch; rerank excerpts are
selected after the wide shortlist and use the existing bounded rendering and
send-time source checks. Skill files and loadability remain unchanged.

These comparisons provide fresh experimental evidence. They do not establish
a quality improvement or promote an algorithm into the default selector.
Prespecify the intervention and preserve untouched validation task families.

#### Compare proposed descriptions on the same judged cases

```bash
sr eval --dataset live-cases.jsonl --labels labels.jsonl \
  --online --allow-network --max-requests 80 \
  --description-overlay descriptions.json --json
```

The explicitly supplied overlay file identifies each authorized advisory binding
and the BLAKE3 digest of its exact current `SKILL.md` bytes:

```json
{
  "schema": "sr.description_overlay.v1",
  "overlays": [
    {
      "skill_id": "<ID from sr roster --json>",
      "expected_content_hash": "<64-character lowercase BLAKE3 digest>",
      "proposed_description": "A precise description of the skill and when to use it."
    }
  ]
}
```

The file is capped at 256 KiB and 128 entries. After trimming, descriptions must
contain 1 to 1,000 Unicode scalars. Duplicate JSON keys, IDs or physical targets,
unknown fields, missing or ineligible bindings, and stale source digests are
refused before requests. The supplied roster and skill files remain unchanged.

The command previews both arms before sending requests, then ranks original
descriptions followed by the overlay arm on the same independently judged advisory
cases, before optional ablations and robustness variants. Both arms make fresh requests and share the
request and runtime caps, including retries. Source snapshots are revalidated;
the entire overlay artifact separates request fingerprints even when redaction
or truncation makes the outgoing description text identical. These evaluations
write no cache, ledger, or replay capture.

`baselines.description_overlay` reports the fixed cohort and artifact identities,
paired and unknown case counts, both arms' coverage, false suggestions, loss,
operational failures, and request/token accounting. Separate disclosure receipts
report wide-request bytes and redaction/truncation counts; rerank descriptions
and excerpts use the ordinary bounded rendering rules and are not separately
preflighted. Attempted operational failures receive loss 2. Missing, refused,
or unstarted arms remain unknown, and `mean_loss_delta` is `null` until every
declared case has both outcomes. The table view shows paired/unknown counts,
loss, and attempt totals; `--json` includes the full evidence.

The paired observations stay within their original task families and do not
establish a promotion gate. Prespecify edits before evaluating untouched
validation families, and preserve holdout isolation.

## Control Requests And Interruptions

### Share an HTTP-attempt allowance across sessions

An optional trusted-user allowance bounds HTTP attempts across local `sr`
processes in a configured user/endpoint scope and named time window. It includes
retries and live evaluation, and intersects each invocation and batch limit.
Setup explicitly initializes the allowance and preflight reports the maximum
attempts. It is neither a cross-machine billing limit nor a hard monetary cap;
cost estimates use separately versioned prices and retain unknown usage.

```bash
sr budget                                      # Inspect local allowance and health
sr budget --max-attempts 100 --window 1h         # Preview scope and window semantics
sr budget --max-attempts 100 --window 1h --apply # Explicitly configure this limit
```

The allowance accepts 1–10,000 admissions in fixed one-hour UTC windows. The preview
names the user/endpoint scope, exact window boundaries, charged attempts, and
remaining allowance. This is not a rolling-hour cap: adjacent windows can each
consume their allowance close to the boundary. Configuration changes preserve
still-applicable charges. Accounting shares the 64 MiB cache/coordinator budget,
but unexpired charges cannot be evicted; exhausted storage withholds new requests.
Under the trusted configuration lock, setup first publishes a durable activation
intent and new guard generation, then prepares accounting while preserving
charges, then publishes the matching ready generation. Missing or mismatched
state after the intent blocks admission. Retrying `--apply` resumes that intent;
before it is visible, the old policy remains in force. Each attempt checks the
active generation at admission, including processes started earlier. Already
admitted requests cannot be recalled. Inspection itself makes no network requests.

The guard lives in `sr/allowance.toml` under your configuration directory, and
its accounting in `allowance.sqlite3` in the private `sr` cache directory, which
`--no-cache` does not relocate. Each endpoint origin, port included, has its own
count.

Persistent attempts hold the same bounded lock as setup while rereading guard
configuration, validating the accounting generation, and debiting. They release
it before HTTP; lock contention cannot turn into an unbounded hook wait. With
`--no-persist`, the final trusted-config read is the local admission boundary
only when no guard is active. An intent or enabled guard refuses the request;
a later activation cannot revoke a stateless request already admitted. Retries
must recheck, not reuse startup-time settings.

Each attempt is atomically reserved/debited before transmission. Its single-use
permit binds an attempt ID, request/endpoint, guard generation, window, and
remaining monotonic deadline. No permits are preallocated for later windows.
An expired or wrong-window permit is discarded without refund; a retry needs
fresh admission. A scheduling pause can still separate the last check from
network I/O, so the limit counts admissions, not wire-arrival or billing times.
A timeout or
crash never refunds a request that may have been sent. Restarting, evicting a
cache entry, or pruning ordinary history cannot reset accounting. Missing,
corrupt, or busy enforcement state withholds new requests; local explicit
resolution and valid cache hits remain available. Clock anomalies retain charges
until reconciliation. With `--no-persist`, an enabled shared allowance cannot
admit provider attempts; local explicit resolution remains usable.
This protected accounting and best-effort cooldown/lease state are separate from
the optional observation ledger; `--no-ledger` does not disable the allowance.
The debit must be durably committed before sending. The initial backend verifies
WAL with `synchronous=FULL`; if that work cannot fit the deadline, it withholds
the attempt. An asynchronous flush cannot satisfy the accounting guarantee.

A provider circuit breaker limits repeated outage traffic. Three consecutive
transient failures open a 30-second cooldown. Failed half-open probes double the
cooldown to a five-minute cap, with a single fenced probe owner. A longer valid
provider `Retry-After` prevents early attempts without making a hook wait for it.
A half-open probe is the next permitted real request, with the same network
authorization, deadline, and attempt debit; it adds no separate health call or
background probe. Valid successful responses restore service and
reset the local failure streak.
Circuit state lives in `breaker.sqlite3` in the private `sr` cache directory,
per endpoint origin, and a cooldown refusal is decided before the allowance
charges anything. With `--no-persist`, each process keeps its own circuit;
when the shared store is expected but unusable, the result carries a
`breaker-process-local` warning. This build has no safe shared credential
identity, so authentication failures never open the circuit: each stays with
its own invocation and is not retried automatically.
A valid response clears a stored `Retry-After`. Live `sr eval` batches share
the same per-origin circuit, so provider failures during an evaluation also
cool down hook traffic to that endpoint.
Responses carry their breaker generation: a late obsolete response cannot close
a newer circuit or release its successor's probe lease. Authentication pauses
are scoped to a verified credential profile/generation so a bad key cannot block
another profile's good key. Without a safe shared identity, auth failures remain
invocation-local with no automatic retry. Never store raw or reversible keys;
rotating credentials does not reset the user/endpoint allowance. Authentication
or configuration errors require an explicit retry or relevant configuration
change. Local configuration/input errors, exclusions, lexical misses, and
relevance abstentions are not endpoint failures.

Client-internal automatic retries are disabled. If the wide request fits the
allowance but rerank does not, return unavailable with partial evidence and usage;
the wide winner cannot become a completed recommendation.

Budget refusals, circuit refusals, provider outages, and relevance abstentions
are reported separately. When circuit persistence is unavailable, protection is
reported as process-local. Outages never substitute stale advice or another
inference provider.

| Admission refusal | CLI result |
|---|---|
| Attempt allowance exhausted | `unavailable / request-budget`, exit `4` |
| Provider circuit prevents a call | `unavailable / provider-cooldown`, exit `4` |
| Required accounting unusable | `unavailable / budget-state`, exit `4` |

The hook translates each refusal into quiet fallback.

### Snooze advice without changing usefulness

Ordinary advisory abstentions are silent. When a valid suggestion is unwelcome
for now, snooze it within the event's verified workspace, session, and agent
branch:

```bash
# Preview the exact scope, expiry, and effect before applying.
sr snooze EVENT_ID --skill SKILL_ID --for 30m
sr snooze EVENT_ID --skill SKILL_ID --for 30m --apply

# Or mute all advisory candidates, then clear that scope's snoozes explicitly.
sr snooze EVENT_ID --all --for 30m --apply
sr snooze EVENT_ID --clear --apply
```

Choose exactly one of `--skill`, `--all`, or `--clear`. The first two require a
duration; clearing a snooze does not accept one.

Snoozes are trusted-user configuration entries with backup/conflict checks, a
maximum of 128 entries, and durations from one minute to 24 hours. Missing or
ambiguous event attribution cannot create a broadly scoped mute. Doctor shows
active entries and expiry anomalies; uncertain expiry remains muted until
resolved or explicitly cleared.

They live in `sr/snoozes.toml` under your configuration directory, and the
event's recorded workspace, session and agent branch bound each one. A snooze
applied while a ranking is in flight withholds that ranking's advice at
publication; a request already sent may still incur cost, and advice already
published cannot be recalled.

Snoozed skills remain visible in explanations but leave advisory eligibility
before retrieval. Muting every advisory candidate skips Jev. Explicit skill
requests still resolve normally. Ranking reads these controls with `--no-ledger`
or `--no-persist`, as ordinary configuration, and never writes expiry cleanup.
A snooze changes neither usefulness labels nor priors; ignored suggestions do
not create snoozes.

Automatic suppression across separate user turns is a distinct opt-in experiment.
It requires unchanged task evidence, skill version, and policy within a bounded
interval, and restores advice when renewed instructions or relevant tool changes
invalidate that match. Publication suppression is recorded separately from
ranking and exposure; missing history cannot prove advice was previously delivered.

## Agent Hooks

The Claude Code integration uses `UserPromptSubmit` and the dedicated
`sr hook claude` protocol boundary. Advisory output uses the harness's
`hookSpecificOutput` envelope:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "UserPromptSubmit",
    "additionalContext": "Suggested skill for the next step: rust-test-triage. Use it only if it fits the user's request and current instructions."
  }
}
```

The normal hook names at most one locally validated skill. Multiple explicitly
requested skills remain user requests, not adaptive top-three suggestions.
A complete explicit list must fit the 1,024-character hook limit; an oversized
list produces quiet fallback instead of silently dropping requests. Manual-only
references never become instructions for autonomous invocation.
Ordinary valid abstentions produce no injected text. A short no-additional-skill
message is a separate opt-in experiment. Operational failures or unresolved
target visibility also stay quiet. A partial roster can support a scoped positive
recommendation when the target and its restrictions are verified; it cannot
support a global no-match message.

**The hook never blocks the agent on a recommendation failure.** It emits no
blocking decision fields and maps errors found before publication to empty
stdout, a sanitized stderr diagnostic, and exit zero. Shadow mode suppresses both suggestions and
abstention text while retaining permitted local observations.

The complete bounded envelope, including its final newline, is rendered before
publication. Output to a stalled pipe stops at the invocation deadline, and
diagnostics also have a bounded write window. If stdout fails
partway through, already-written bytes cannot be retracted: delivery remains
unknown, and `sr` does not append replacement JSON or retry the whole message.
Only a complete successful write can count as an emission.

```bash
sr install-hook claude                  # Preview the exact settings change
sr install-hook claude --apply          # Merge the managed entry with a backup
sr hook claude --shadow                 # Explicitly keep the hook observational
sr uninstall-hook claude --apply        # Remove only the managed entry
```

Installation uses a trusted absolute executable path, escaped arguments, and a
harness timeout above the ranker's deadline. Repeated installation is idempotent;
unrelated settings are preserved, and concurrent or malformed edits are reported.
Backups use an owned `0700` directory under `XDG_STATE_HOME/sr/backups`,
or `HOME/.local/state/sr/backups` when no state override is set. Installation
refuses unsafe backup paths or permissions before replacing settings; it does
not silently repair existing directories or fall back to shared temporary state.
Backup writes use the verified directory descriptor. Companion lock files must
be owned regular files without shared write permission; symlinks, FIFOs, and
hard-link aliases are refused. Cooperating installers serialize their edits,
but simultaneous edits by another program are unsupported: atomic rename
alone cannot prevent every lost update. Raising the internal deadline beyond the
installed outer timeout requires reinstalling the hook.

Preview and apply both report what a recorded shadow trial still needs, and
change none of it: an initialized ledger (`sr ledger init`), trusted network
consent (`[network] enabled = true` in your user `sr/config.toml`, since a
one-shot `--allow-network` never reaches a hook), and the selected provider's
credential in the environment Claude Code gives the hook. The report never
prints the credential or configuration contents. `--settings-file FILE` targets
a specific settings file.

If you use a separate Claude profile, set `CLAUDE_CONFIG_DIR` to its absolute
directory before ranking, inspecting the roster, or installing/removing hooks.
The installer uses that profile's `settings.json`; `--settings-file FILE` still
selects an exact settings file. Project `.claude` directories keep their project
scope. `sr doctor --json` identifies the personal profile source without printing
its directory.

Other harnesses can supply versioned normalized context through
`sr rank --context FILE`. Native integration support is enumerated by capabilities;
a post-turn notification is not interchangeable with a pre-turn recommendation hook.

## Inline TUI

Rank an explicitly selected live session or inspect retained evidence in an
inline terminal viewer. Enable optional terminal support when building:

```bash
cargo install --path . --locked --features tui
sr tui --live --transcript /path/to/session.jsonl --harness claude_code --allow-network --json
sr tui --live --context /path/to/context.json --offline --json
```

Live mode uses the same ranking pipeline, provider credentials, trusted network
consent, cache, allowance, and privacy controls as `sr rank`. Fresh Jev requests
require the selected provider's credential and trusted network consent; the
offline example needs a usable local cache or an explicit skill request. Use
`--roster`, `--require-skill`, `--no-tools`, ranking configuration flags, or
`--no-cache` / `--no-ledger` / `--no-persist` as needed.

`--live` requires a repeatable normalized context file or an explicitly named
native Claude, Pi, or Codex transcript. The parsed source must identify a session.
The viewer pins its workspace, producer, harness, session, agent, and branch;
advancing turns are allowed, but a replacement session is refused before another
provider request. Stdin, implicit source discovery, `--latest`, and Cass session
selection are unavailable in live mode. Use a dedicated terminal or pane so the
viewer owns its input.

| Key | Live action |
|---|---|
| `1`–`5` | Revalidate the selected skill against the current source, roster, and explicit restrictions, then return a local reference |
| `r` | Queue a fresh ranking and immediately invalidate old selectable rows |
| `w` | Toggle automatic bounded refreshes |
| `e` | Show wide/rerank probabilities, none probability, omitted mass, fit, phase, and context completeness |
| `q` / Escape | Exit the viewer |

Each ranking has a fresh invocation deadline. There is one active evaluation at a
time; repeated refresh keys coalesce, and ranking starts stay at least five
seconds apart. Watch waits at least five seconds after the previous evaluation
settles. Each refresh may incur new provider usage; watch does not share a single
one-shot request budget. The viewer itself stays open until you select or quit.
A newer generation
can never publish a result from an older, cancelled evaluation.

Selection performs local explicit resolution with network and persistence
disabled. It checks the exact skill ID, invocation name, and content revision
against current policy and emits `historical: false`, `actionable: true`, and
`selection_revalidated: true` only for a valid choice. This is a manual local
reference; its model score and fit are null, and it never invokes a skill loader
or shell. If the skill changed or current restrictions reject it, the viewer
clears the old candidates and reports the reason. Quitting without a choice
returns `selected_skill: null` and `actionable: false`.

Rendering and input use the controlling terminal; the resulting JSON goes to
stdout after terminal restoration. Quit and interruption restore terminal modes
before cancelling and draining active work. Already started filesystem calls
follow the same bounded local filesystem contract as `sr rank`; a failed runtime
drain withholds any selection and is reported explicitly. The session receipt
retains observed usage from completed and discarded refreshes. Missing receipts
and unknown provider usage are counted, so cancellation never implies free
requests. Screen display and selection do not mark an agent injection as delivered.

### Historical inspection

Without `--live`, the viewer reads retained evidence:

```bash
sr tui
sr tui --dir /path/to/ledger --event EVENT_ID
```

The viewer uses the controlling terminal and stays open until you select a
historical reference or exit. It shows the recorded decision, measured need gate,
task phase, relative rank score, fit, source, event identity, and timestamp.
The evidence view also shows recorded context completeness. Unrecorded metrics display
as `unknown` and remain `null` in JSON. Empty history, abstentions, and unavailable
decisions have no selectable candidates. The default location is the platform
ledger; `--dir` selects another initialized ledger.

| Key | Action |
|---|---|
| `1`–`5` | Select that recorded rank when a complete retained snapshot uniquely binds its skill, invocation name, and revision |
| `r` | Reread the latest retained decision in the selected session and branch |
| `w` | Toggle polling of recorded history, with at least five seconds between refreshes |
| `e` | Include recorded event identity, timestamp, decision reason, and context completeness |
| `q` / Escape | Exit the viewer |

An explicit `--event` selects the initial retained event and establishes the
workspace, session, and agent branch for subsequent refreshes. Without it, the
ledger must contain one unambiguous retained scope. Refreshes stay in that scope
even when other sessions become newer. Each read has a fresh bounded deadline;
the ranking deadline does not limit how long you can inspect the viewer.

Historical selection emits a reference with `historical: true` and
`actionable: false`. It does not establish current roster membership or
loadability. Historical inspection never executes a loader or shell, makes provider calls,
or marks a suggestion as delivered. Terminal rendering stays separate from
stdout, so you can pipe the resulting JSON. The viewer restores terminal modes
before publishing its result, including when interrupted.

Headless inspection works without the optional terminal feature:

```bash
sr tui --keys eq --json
sr tui --dir /path/to/ledger --event EVENT_ID --keys e2 --json
```

A headless script accepts `1`–`5`, `e`, and `q`; refresh and watch require the
interactive viewer. Headless inspection leaves terminal state untouched and
reports `terminal_state_restored: null`. Use `--rows` to select three to nine
logical rows; the interactive viewer also clips to the available display cells.
`sr capabilities --json` reports whether interactive support is compiled in.

## Architecture

```mermaid
flowchart TD
    A[Exact session and trusted configuration] --> B[Capture context and visible roster]
    B --> C[Normalize and resolve directives before redaction and budgeting]
    C -->|explicit request| X[Locally resolved explicit result]
    C -->|exclusions or snoozes remove all| N[Abstain]
    C -->|advisory candidates| Q{More than 254 eligible skills?}
    Q -->|no| K{Exact valid cache?}
    Q -->|yes| QR[Quill BM25: up to 254 actual matches]
    QR -->|matches| K
    QR -->|empty or failed| U[Unavailable or quiet hook fallback]
    K -->|hit| P[Apply current eligibility and policy]
    K -->|miss| BUD[Check network authorization, deadline, attempts, and cooldown]
    BUD -->|admitted| W[TypeSafe Jev: wide Choice with none and gates]
    BUD -->|refused| U
    W -->|low need| N
    W -->|continue| RBUD[Recheck admission for rerank]
    RBUD -->|admitted| R[TypeSafe Jev: detailed rerank with none and fits]
    RBUD -->|refused| U
    R --> P
    P --> O[JSON, table, hook, or TUI]
    W -->|failure| U
    R -->|failure| U
    X --> O
    N --> O
    O --> L[(Bounded local metadata)]
    U --> O
    L --> F[Observe loads and record explicit judgments]
    F --> E[Replay, weighted evaluation, and optional calibration]
    D[Consented cases and independent labels] --> S[Freeze task families and sampling manifest]
    S --> E
    E --> V[Versioned reports and explicit policy apply]
```

| Component | Responsibility |
|---|---|
| `context/` | Exact source selection, Claude and normalized adapters, optional cass, context profiles, and project signals |
| `privacy/` | Local redaction, disclosure receipts, and trusted network, root, field, and persistence policy |
| `roster/` | Harness visibility, bounded parsing, stable identities, snapshot diffs, and Quill lexical retrieval |
| `jev/` | Asupersync HTTPS, typed validation, questions, eligibility, scores, request admission, and circuit protection |
| `ledger/` | SQLite transactions, observations, judgments, sampling manifests, calibration, and optional priors/monitoring |
| `output/` | Versioned JSON, stage explanations, demo/replay rendering, human table, Claude protocol, and optional TUI |
| `cache.rs` | Separate request and decision fingerprints, TTL, and revalidation |
| `hook_install.rs` | Managed configuration preview, apply, backup, and rollback |

One Rust package contains `sr` and reusable pure pipeline components. Asupersync
owns task lifetimes, deadlines, HTTP/TLS, and deterministic lab replay. Quill
provides bounded in-memory lexical retrieval. SQLite persistence uses `rusqlite`
with bundled SQLite. Concurrent WAL stores require a verified SQLite
3.51.3 or later to include the [WAL-reset corruption fix](https://www.sqlite.org/wal.html#walresetbug);
the actual linked engine is checked separately from the Rust crate version.
FrankenTUI is optional.

**The inference engine is the selected provider's Jev implementation.** The
surrounding Rust code gathers and protects context, constructs typed questions,
validates Jev's answers, and turns them into useful agent recommendations. Quill
retrieval, caching, and the ledger support that engine; they do not replace it.

Selected parsing and redaction code can be adapted from
[meta_skill](https://github.com/Dicklesworthstone/meta_skill) with source provenance
and license notices. SkillRanker does not invoke its CLI, link its application,
read its private database, or write outcomes back to it.

### Evaluation numerics and data preparation

Evaluation tooling draws on three Rust numerical/data projects through narrow,
versioned interfaces:

| Project | Role in evaluation |
|---|---|
| [FrankenSciPy](https://github.com/Dicklesworthstone/frankenscipy) | Wilson and exact binomial intervals, beta-distribution calculations, and stable log-sum-exp |
| [FrankenNumPy](https://github.com/Dicklesworthstone/franken_numpy) | Seeded sampling without replacement and rejection-based shuffling |
| [FrankenPandas](https://github.com/Dicklesworthstone/frankenpandas) | Evaluation-table preparation, duplicate detection, grouping, and checked joins |

These components stay behind evaluation/tooling boundaries; ordinary hooks do
not require the numerical stack. Reports identify the actual backend and source
revision. A compatibility wrapper that falls back to another implementation does
not count as execution by the named backend.

Numerical adapters preserve interval sidedness and zero/all-event endpoints.
The harm gate uses a one-sided 95% upper limit, while relevance reports use
two-sided 95% intervals. Sampling records the RNG algorithm and version as well
as the seed. Data preparation checks one-to-one or many-to-one join cardinality,
resolves revised labels before aggregation, and retains unmatched labels as
unknown so a duplicated row cannot inflate the sample size.

## Privacy And Local State

**Fresh Jev evaluations send redacted context and skill excerpts to the selected
provider.**
Networking requires a trusted setup choice. Project files cannot enable it just
because an API key is present. `--offline` guarantees zero network requests and
can use local explicit resolution or an exact valid cache entry.

Offline and dry-run input uses direct transcripts or normalized context. An
explicit cass source in those modes returns `unsupported-source-mode` (exit `7`)
with a hint to choose a supported local source. `--offline` conflicts with
`--allow-network`.

| Control | Effect |
|---|---|
| `--dry-run` | Preview exact redacted wide-request bytes for a stateless run; no network or persistent state access |
| `--context-profile minimal` | Keep the request, indispensable task anchor, explicit constraints, and candidate material required by each ranking stage; omit optional history, tool bodies, and dirty paths |
| `--no-tools` | Remove tool arguments and results from provider context |
| `--no-cache` | Disable cache reads and writes |
| `--no-ledger` | Disable all ledger and ingestion-cursor reads/writes; use transient evidence |
| `--no-persist` | Also disable persistent cache, cursors, locks, and other local state |
| `--offline` | Disallow all network activity |

The default context profile is `standard`. Choose a profile through trusted user
configuration or the CLI. The minimal profile still includes the candidate
descriptions and bounded skill-body excerpts needed by the respective Jev passes;
it reduces session disclosure without stripping the material used to compare
skills. `--no-tools` further restricts either profile, and workspace settings
cannot widen a trusted minimal profile.

```bash
sr rank --context scratch/context.json --context-profile minimal --dry-run
```

Dry-run and explain include a disclosure receipt showing source categories,
included/omitted counts, truncation, and redaction counts without matched secret
fragments. Minimal context returns unavailable if an omitted tool result or
attachment is essential. Local load observations remain separate; the chosen
profile and receipt schema enter request provenance. Smaller disclosure alone
does not establish equivalent recommendation quality.

A second-stage dry run requires explicit shortlist IDs
(`--dry-run --shortlist-ids ID,...`) or a validated recorded wide answer. It
cannot know a model's shortlist without that evidence. The preview
corresponds to `--no-persist`; a persistent run can include additional historical
evidence and therefore produce a different payload.

These persistence controls govern `sr`'s state stores; configured inputs and
ordinary configuration still require file reads, including explicit snooze
controls. With `--no-persist`, leases and cooldowns are process-local, so
cross-process coordination is unavailable. An enabled shared attempt allowance
requires durable enforcement, so it withholds provider calls under `--no-persist`
while leaving local explicit resolution usable. Explicit case capture is
incompatible with `--no-persist`.

An exact response stays available offline when you evaluate another request in
the same session. Returning to the earlier inputs, model, and endpoint can
reuse the recorded wide and rerank answers until their original expiry.
A wide-only abstention also remains available on its own.

Local data uses platform directories, including `$XDG_DATA_HOME/sr` on Linux
with `~/.local/share/sr` as the fallback. Database and cache files are owner-only.
Raw transcripts and request bodies are not retained by default. Event metadata
has a default 30-day logical retention policy; response-cache entries expire after
at most ten minutes. Expiry excludes data from ordinary use; physical cleanup is
an explicit ledger operation outside the hook. It is not a secure-erasure guarantee.

Hooks do not initialize or migrate the ledger or enabled allowance accounting.
`sr ledger init` creates an absent observation ledger; repeating it preserves a
compatible existing store and never resets its history or cursors.
Migration previews and `--apply` use backups that include committed SQLite WAL
state. Ordinary ranking remains usable with degraded optional persistence when
storage is absent, busy, or full. An enabled shared allowance with unavailable
accounting withholds new HTTP attempts; a requested case capture must either
complete or report failure. The default quotas are 256 MiB for the ledger,
sidecars, and backups, and 64 MiB for cache/coordination state; reaching a quota
stops optional recording rather than growing without a bound. Recording stops
early enough to preserve a bounded maintenance reserve. Doctor reports usable
capacity and headroom; administrative operations preflight backup, WAL, temporary
space, and available disk. If sufficient space is unavailable, they fail before
mutation with a concrete recovery step instead of exceeding quota or discarding
the only recoverable copy.
Full roster membership snapshots share the ledger quota and retention rules;
retained events reference snapshots deduplicated per workspace and harness, so
one ledger serves every workspace that sees the same skills. Missing snapshot
evidence disables unsupported historical corrections while ranking remains
usable.

Writes verify the store's incarnation and schema/data generation in their
transaction. Clearing history advances the generation, preventing older in-flight
work from repopulating it; new invocations can record afterward. Required stale
writes fail, while optional recording is skipped visibly. Clearing history does
not reset request allowances, disable future recording, or unlink a live database.

Requests use HTTPS with credential-scoped endpoints and redirects disabled.
Redaction covers outgoing roster excerpts as well as conversation fields, but
it cannot identify every piece of confidential prose. Review dry-run output
before sharing it. There is no cross-user telemetry or remote feedback sink.

Saved replay cases and roster snapshots are explicit private exports; hooks do
not capture case bodies by default. Demo and replay do not turn fixture or
historical answers into live service evaluations.

## Performance

Each one-shot rank or hook invocation has a **three-second total budget**,
beginning at process entry and reserving the final 200 ms for output and cleanup.
The Claude harness timeout is initially four seconds. TUI/watch refreshes each
receive a new evaluation budget; live batch evaluation also has its own total
runtime and HTTP-attempt caps. Local maintenance uses bounded batches and
transactions rather than the inference timeout.

| Path | Engineering target |
|---|---|
| Exact cache hit | p95 at or below 100 ms |
| Warm hook requiring the network | p50 at or below 600 ms; p95 at or below 1,500 ms |
| Cold CLI or cass discovery | The same configurable deadline, with stage timings |

These targets are not remote-service guarantees or measured benchmark results.
Process startup, cold TLS, roster size, discovery, and provider load all matter.
Quill index construction and search are timed separately, including on exact
cache hits that must re-establish the current candidate set. Include roster
revalidation before publication in those timings. Logical index allocation
budgets do not replace measurements of actual process memory.

Input capture and roster discovery overlap after identity is established.
The two inference stages remain sequential. Low-need decisions skip the rerank.
The normal budget is two logical requests and at most four HTTP attempts total;
retries and `Retry-After` consume the same remaining deadline. The explicit retry
loop accounts for every attempt; client-internal retries are disabled. A response
arriving after the deadline cannot be published as a timely result.

Cache keys cover exact request inputs and current decision policy. New tool
evidence, compaction, skill-content changes, exclusions, model/endpoint identity,
and session changes can invalidate reuse. Context profiles, excerpt/query
strategies, and effective snoozes enter the appropriate request/decision
fingerprints. Stale results cannot drive hook output.
Cache hits report zero new requests and tokens; unanswered attempts retain an
unknown-usage marker rather than being counted as free.

Concurrent consumers can share an exact validated response while retaining
separate decisions, eligibility checks, deadlines, and exposure records. Only
the owner incurs each uniquely identified provider attempt; followers report
zero new usage, with unavailable owner accounting marked unknown. Cross-process
result sharing requires the response cache. `--no-cache` permits only in-process
in-flight sharing; coordination state cannot hide response bodies. Shared
allowances/cooldowns remain effective. `--no-persist` disables cross-process
sharing entirely.

Each stage records cache provenance and requested/returned model identity. With
an unversioned alias, a cached wide answer is not combined with a fresh rerank;
the pair is refreshed together or remains unavailable. Different immutable
returned revisions also invalidate the pair. Offline mode requires a complete,
valid result and otherwise returns `cache-miss` (exit `11`).

Performance reports include p50/p95/p99, cold startup and TLS, cache/network
strata, all-invocation fallback rates, memory, requests, tokens, and unknown usage.
Successful-call latency alone cannot hide a high timeout rate. Model times and
aliases remain part of the report when an immutable revision is unavailable.

## Troubleshooting

| Symptom | Next step |
|---|---|
| Missing or ambiguous session, exit `3` | Select `--context`, `--transcript` with its harness, or an exact `--session`; use `--latest` only when that is your intent |
| Empty or unusable roster, exit `5` | Inspect `sr roster --json` for visibility, shadowing, malformed metadata, and source failures |
| Quill retrieval failure, exit `5` | Inspect query diagnostics, admitted counts, and fuel/index errors; a lexical miss is not a no-skill conclusion |
| Provider/authentication error, exit `4` | Inspect `sr doctor --json` and the sanitized error; check credentials without printing them |
| Overall timeout, exit `6` | Inspect stage timings; prefer direct hook/context input or deliberately adjust `--timeout-ms` |
| Unsupported input, exit `7` | Check `sr capabilities --json` and supply a supported adapter or normalized context |
| Offline cass input, exit `7` | Supply a direct transcript or normalized context; offline mode does not invoke cass |
| Networking denied, exit `8` | Use `--offline`, or explicitly choose `--allow-network` or trusted user network configuration |
| Offline cache miss, exit `11` | No complete valid result is cached for these inputs; authorize a fresh run or retain the unavailable result |
| No visible hook suggestions | Check whether the hook is in shadow mode, networking is disabled, or the decision is unavailable/abstain |
| A similar but wrong skill wins | Save an explicit replay case, inspect `--explain`, and use `feedback --instead` for a versioned correction |
| A known skill is missing | Use `--why-not ID --explain`, inspect roster visibility/overrides, and compare a saved roster snapshot |
| Advice is unwanted for now | Preview `sr snooze EVENT_ID --skill SKILL_ID --for 30m`; doctor lists active snoozes |
| Shared allowance or circuit refuses requests, exit `4` | Inspect `sr budget` and the refusal's accounting/cooldown state; cache and local resolution may still work |
| A key is present but ranking fails | Doctor separates credential presence, network permission, and verified transport; presence alone proves no live connection |
| Replay reports `not-replayable` | Supply compatible complete recorded responses or run a separately authorized evaluation for changed inputs |
| A setting differs from expectations | Use `sr doctor --config` to see its winning source and rejected overrides |
| TUI unavailable | Check `sr capabilities --json` for this build's TUI support; use table/JSON output when unavailable |
| Evaluation stops with unfinished cases | Review the batch's HTTP-attempt and runtime caps; retries consume the request budget |
| A zero-harm evaluation fails its gate | Check the number of independent task families and the one-sided upper bound; zero observed harms alone is insufficient |

## Limitations

- Fresh inference depends on the selected provider. Local inspection and response
  caching do not make SkillRanker an offline model.
- A roster's visibility and retrieval quality bound what can be recommended.
  Low shortlist fit alone cannot prove that the full library lacks a useful skill.
- Load observations are incomplete and affected by the suggestion itself.
  Controlled, independently judged outcomes are needed for task-improvement claims.
- Quill lexical retrieval can miss paraphrases and multilingual matches. Chunked
  comparisons add cost and can still discard a correct candidate.
- Native harness support requires its own verified event, visibility, prompt,
  and delivery contract. Normalized-context input is the portable integration boundary.
- Provider aliases can change, so cached responses and evaluations identify both
  the requested model and returned identity/time range.
- Weighted estimates apply to the declared sampling frame. Diagnostic queues,
  related task variants, and unknown labels cannot be counted as extra independent
  holdout evidence. Sequential monitoring does not replace controlled harm tests.
- Redaction is fallible. Large or incomplete context carries truncation and
  quality metadata rather than a claim that nothing important was omitted.

## FAQ

**Which providers are supported?**
TypeSafe.ai is the default and uses `TYPESAFE_API_KEY`. Cloudflare-hosted
TypeSafe Jev uses `SR_PROVIDER=cloudflare`, `CLOUDFLARE_ACCOUNT_ID`, and
`CLOUDFLARE_API_TOKEN`. Both adapters return the same validated Jev answer
contract; there is no bundled local model.

**Can I try an example before connecting a private session?**
Yes. `sr demo --case useful` runs a labeled offline fixture without a key or user
state. `none`, `explicit`, and `unavailable` show the other outcomes. Demo and
saved-case replay return non-actionable results; fresh ranking still requires
your own selected-provider credential and authorized network access.

**Does SkillRanker execute a skill?**
No. It recommends or returns a locally resolved target. The agent remains in
control of loading and execution under the user's instructions.

**Can it veto a skill I explicitly asked for?**
No. Explicit requests are resolved locally before probabilistic ranking. Missing
or ambiguous requests are reported rather than replaced with a similar skill.

**Why include both a none option and fit questions?**
The none option competes in the same distribution as the candidates. Separate
fit questions estimate suitability. These answers can be correlated; neither
is independent ground truth. Both participate in the final eligibility policy.

**Is `rank_score` a probability of success?**
No. It is a normalized relative score among eligible shortlist candidates. A lone
survivor scores one without becoming certainly useful.

**Does a popular skill automatically get recommended more?**
No. Priors are disabled by default and use judged usefulness when enabled.
Unobserved loads do not become automatic negative labels or ignore penalties.

**Do I need cass or meta_skill?**
Cass is optional for session archive access. `sr rank --session PATH` finds an
installed `cass` 0.8.0 in `~/.local/bin`, `~/.cargo/bin`, `/usr/local/bin` or
`/usr/bin`, and uses its own database (`CASS_DB_PATH`, or the platform data
directory). The path must be a session cass records for the current workspace;
its agent decides the harness. Meta_skill is a source of selected reusable
code, not a runtime dependency or feedback service.

**Does `--no-ledger` make the run stateless?**
No. It disables ledger and ingestion-cursor access, observations, labels, and
personalization. Use `--no-persist` to also disable persistent cache, key, and
coordination state.

**Can the hook stop my agent if the selected provider is unavailable?**
No. The dedicated hook produces a quiet non-blocking fallback. The ordinary CLI
still reports the failure with a structured error and meaningful exit code.

**Can it explain the model's reasoning?**
`--explain` exposes returned distributions, exclusions, and score contributions.
`--why-not ID` traces the first decisive exclusion and distinguishes unevaluated
stages. Neither adds an explanation call to Jev or invents free-text reasoning.
`sr eval --explain` also explains the report's arithmetic, uncertainty, and
sampling assumptions.

**Can I cap spending across several sessions?**
An explicitly configured shared allowance limits local HTTP attempts, including
retries and live evaluation, within a named window. It is not a dollar guarantee
or a cross-machine billing cap. Unknown usage remains visible, and unavailable
enforcement state prevents new requests.

**Does evaluation spend API credits by default?**
No. `sr eval` replays offline. Live runs require `--online`, trusted network
authorization, the selected provider credential, and an explicit
`--max-requests` cap that counts retries across the whole batch.

**Does sampling or monitoring change live skill selection?**
No. Sampling selects evaluation cases to judge. Optional monitoring reads
controlled outcome evidence and can block policy promotion; it does not execute
skills, run production experiments, or silently rewrite configuration.

## About Contributions

*About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

## License

SkillRanker is licensed under the [MIT License with OpenAI/Anthropic Rider](LICENSE),
Copyright (c) 2026 Jeffrey Emanuel. The rider is part of the license; this is not
unmodified MIT. License identifier: `LicenseRef-MIT-OpenAI-Anthropic-Rider`.

## See Also

- [Comprehensive plan](COMPREHENSIVE_PLAN_TO_DESIGN_SKILLRANKER.md): design, contracts, and acceptance criteria.
- [AGENTS.md](AGENTS.md): engineering rules and verification obligations.
- [CHANGELOG.md](CHANGELOG.md): repository history.
- [TypeSafe.ai](https://typesafe.ai), [API documentation](https://docs.typesafe.ai/api), and [API-key console](https://console.typesafe.ai): Jev, the engine that powers SkillRanker.
- [Asupersync](https://github.com/Dicklesworthstone/asupersync): structured concurrency and deterministic runtime testing.
- [Quill in FrankenSearch](https://github.com/Dicklesworthstone/frankensearch/tree/main/crates/frankensearch-quill): the lexical search engine used throughout SkillRanker.
- [FrankenTUI](https://github.com/Dicklesworthstone/frankentui): terminal presentation.
- [FrankenSciPy](https://github.com/Dicklesworthstone/frankenscipy), [FrankenNumPy](https://github.com/Dicklesworthstone/franken_numpy), and [FrankenPandas](https://github.com/Dicklesworthstone/frankenpandas): evaluation numerics, reproducible sampling, and data preparation.
- [cass](https://github.com/Dicklesworthstone/coding_agent_session_search): session archive access.
- [meta_skill](https://github.com/Dicklesworthstone/meta_skill): source prior art for selected standalone components.
