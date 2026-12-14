//! Two-stage ranking pipeline and publication revalidation.
//!
//! Orchestrates context capture, roster discovery, explicit resolution,
//! Quill prefiltering, response cache, wide gate, detailed rerank, local
//! eligibility/scoring, and final boundary revalidation against changed
//! user controls and modified roster dependencies.

use asupersync::Cx;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::blocking::{BlockingLeafKind, run_blocking_leaf};
use crate::cache::{
    CacheKey, CacheNamespace, CachedResponseEntry, CandidateDigest, CoordinationKey,
    DEFAULT_CACHE_TTL_SECS, LeaderContext, LeaseAcquisition, MemoryResponseCache,
    RequestFingerprint, RequestFingerprintInput, RequestStage, compute_request_fingerprint,
};
use crate::cli::ConfigFiles;
use crate::config::{
    ConfigSources, PolicyBoundary, PolicyReceipt, PublicationKind, ResolvedConfig, Revalidation,
};
use crate::context::branch::{LoadedSkillRecord, SkillUsageKind, resolve_active_branch};
use crate::context::jsonl::{CursorKind, snapshot_jsonl};
use crate::context::render::RenderContextOptions;
use crate::context::source::{
    SelectionOutcome, SelectionReason, SourceError, SourceOptions, SourceTarget,
};
use crate::context::tool::{
    SimpleSkillResolver, SkillEvidenceResolver, SkillMatch, extract_loaded_skill_records,
};
use crate::context::{
    CurrentRequest, NormalizedContext, NormalizedEvent, PrivateText, parse_normalized_input,
};
use crate::effects::EffectGate;
use crate::eligibility::{Eligible, Evaluation, LoadedState, Verdict, admit, after_rerank};
use crate::evaluation::batch::RankingExperiment;
use crate::identity::{ContentHash, HarnessId, SkillId, WorkspaceId};
use crate::jev::admission::{AttemptBudget, RankingStage};
use crate::jev::client::{JevClient, TransportErrorKind};
use crate::jev::codec::{Request, Response};
use crate::jev::endpoint::EndpointConfig;
use crate::jev::rerank::RerankOutcome;
use crate::jev::retry::{RetryErrorKind, RetrySession};
use crate::jev::wide::{Sizes, WideDecision, WideOutcome};
use crate::jev::{OriginScopedCredential, rerank, wide};
use crate::output::{
    ContractError, ErrorKind, OutputDocument, OutputKind, SCHEMA_VERSION, StageTrace, TraceCursor,
    TraceEntry, TraceQueryScope, TraceStage,
};
use crate::privacy::redaction::Redactor;
use crate::privacy::{
    NetworkConsent, ProviderAdmissionRefusal, StoreAccess, admit_provider_attempt,
};
use crate::replay::frozen::{FrozenMember, FrozenReplayInputs, FrozenScoreInput, FrozenStage};
use crate::replay::{
    CandidateFitItem, CapturedCandidate, CapturedLoadedReference, CapturedLocalEvidence,
    CapturedRequest, CapturedScoringProfile, ChoiceDistributionItem, RecordedRerankChoice,
    RecordedResponses, RecordedWideChoice, ReplayCase, ReplayManifest,
};
use crate::roster::evidence::{PolicyView, RetrievalView};
use crate::roster::explicit::{
    ExplicitResolutionRequest, ExplicitResolutionResult, ResolvedExplicitSkill,
    resolve_with_unresolved_count,
};
use crate::roster::resolution::{
    AdvisorySkill, Binding, ExactResolution, ResolvedOption, ResolvedRoster, ResolvedSkill,
};
use crate::roster::retrieval::{
    QueryInput, RetrievalBudget, RetrievalError, RetrievalMethod, retrieve,
};
use crate::roster::{InvocationKind, LoadTarget, Visibility};
use crate::runtime::{EntryClock, ProcessInvocation, admit_publication};
use crate::scoring::{Input as ScoringInput, Ranking, Weights, rank};
use std::sync::{Arc, Mutex};

mod cass_source;
mod priors;
pub(crate) mod roster;

/// Failure tuple compatible with CLI error formatting: `(exit_code, kind, message)`.
pub type PipelineFailure = (u8, &'static str, String);

/// The exit code is derived from the kind, so a pair that disagrees with the
/// documented table cannot be written (sr-jeua).
fn failure(kind: ErrorKind, message: impl Into<String>) -> PipelineFailure {
    (kind.exit_code() as u8, kind.as_str(), message.into())
}

fn context_failure(error: crate::context::render::RenderContextError) -> PipelineFailure {
    match error {
        crate::context::render::RenderContextError::UnsupportedContext(_) => failure(
            ErrorKind::InsufficientContext,
            "The request depends on content that is not in the context",
        ),
        crate::context::render::RenderContextError::Redaction(_)
        | crate::context::render::RenderContextError::SecretsDetected(_) => failure(
            ErrorKind::UnsupportedInput,
            "The context could not be made safe to send",
        ),
        crate::context::render::RenderContextError::Serialization(_) => failure(
            ErrorKind::OversizedInput,
            "The context could not be rendered within its bounds",
        ),
    }
}

pub use crate::jev::client::JevTransport;

/// The provisional contract rank resolves Claude skills under: the documented
/// personal-over-project precedence, not yet verified by conformance evidence.
pub(crate) const PROVISIONAL_CLAUDE_CONTRACT: &str = "claude-code-documented-unverified";

/// Configured direct file names can be resolved locally, while the supplied
/// harness's loading/precedence contract remains unverified. All roots tie.
pub(crate) const PROVISIONAL_CONFIGURED_CONTRACT: &str = "configured-direct-layout-unverified";

/// How a result's visibility is labeled: "unverified" for the provisional
/// Claude/configured contract (and any unverified binding), "verified" only for a
/// contract backed by evidence.
fn visibility_label(visibility: &Visibility) -> &'static str {
    match visibility {
        Visibility::Verified { contract_version }
            if contract_version != PROVISIONAL_CLAUDE_CONTRACT
                && contract_version != PROVISIONAL_CONFIGURED_CONTRACT =>
        {
            "verified"
        }
        _ => "unverified",
    }
}

/// Trusted executable roots for project-signal tool detection: fixed system
/// directories, never the process PATH or anything the workspace supplies.
const TRUSTED_TOOL_ROOTS: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];

/// A native user selection names one inert local target. Adapters retain the
/// source event so only the current request or its continuation anchor can
/// require it; the authorized roster supplies all loading authority.
struct NativeSkillRequirement {
    event_id: crate::identity::EventId,
    name: PrivateText,
    path: crate::roster::LocalPath,
}

impl From<crate::context::codex::CodexSkillSelection> for NativeSkillRequirement {
    fn from(selection: crate::context::codex::CodexSkillSelection) -> Self {
        Self {
            event_id: selection.event_id,
            name: selection.name,
            path: selection.path,
        }
    }
}

impl From<crate::context::pi::PiSkillSelection> for NativeSkillRequirement {
    fn from(selection: crate::context::pi::PiSkillSelection) -> Self {
        Self {
            event_id: selection.event_id,
            name: selection.name,
            path: selection.path,
        }
    }
}

/// Parameters for running the ranking pipeline.
#[derive(Clone, Debug)]
pub struct RankArgs {
    pub workspace: PathBuf,
    pub user_config_root: Option<PathBuf>,
    /// The user's home directory. Claude uses `.claude` here unless the
    /// captured environment selects `CLAUDE_CONFIG_DIR` for this invocation.
    pub home: Option<PathBuf>,
    /// Trusted host directory for the persistent response cache. `None`
    /// keeps every response in this invocation only.
    pub cache_dir: Option<PathBuf>,
    /// Explicit directory for the SQLite ledger. When `None`, platform default is used.
    pub ledger_dir: Option<PathBuf>,
    pub sources: ConfigSources,
    pub gate: EffectGate,
    pub source_options: SourceOptions,
    pub require_skills: Vec<SkillId>,
    /// Stage-2 evidence for a dry run: the shortlist whose rerank request to
    /// preview. A network-free run cannot know the model's own shortlist.
    pub shortlist_ids: Vec<SkillId>,
    pub roster_file: Option<PathBuf>,
    pub explain: bool,
    pub why_not: Option<SkillId>,
    pub cursor: Option<TraceCursor>,
    pub output_json: bool,
    pub output_table: bool,
    pub dry_run: bool,
    pub save_case: Option<PathBuf>,
}

/// Pipeline execution state tracking provider attempts, requests, tokens and cache hits.
#[derive(Clone, Debug, Default)]
pub struct ExecutionMetrics {
    pub requests: u64,
    pub http_attempts: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub unknown_usage_attempts: u64,
    pub cache_hit: bool,
    pub wide_hit: bool,
    pub rerank_hit: bool,
    pub cache_age_ms: Option<u64>,
    /// The shared circuit-breaker store was expected but unusable, so this
    /// run's provider cooldown protection covered only its own process.
    pub breaker_process_local: bool,
}

/// Read one explicitly selected input file: a bounded regular file under its
/// own directory, resolved against the workspace when relative. Devices, FIFOs
/// and symlinks leaving that directory are refused; errors name no path.
pub(crate) fn read_input_file(
    workspace: &Path,
    path: &Path,
    limit: crate::limits::ResourceLimit,
) -> Result<Vec<u8>, PipelineFailure> {
    read_input_file_snapshot(workspace, path, limit).map(|read| read.bytes().to_vec())
}

fn read_input_file_snapshot(
    workspace: &Path,
    path: &Path,
    limit: crate::limits::ResourceLimit,
) -> Result<crate::authorized_read::BoundedRead, PipelineFailure> {
    use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots, ReadError};
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let unsupported = || {
        failure(
            ErrorKind::UnsupportedInput,
            "The input is not a readable regular file",
        )
    };
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(unsupported());
    };
    let root = AuthorizedRoot::open_absolute(parent).map_err(|_| unsupported())?;
    AuthorizedRoots::single(root)
        .read_bounded(0, Path::new(name), limit)
        .map_err(|error| match error {
            ReadError::TooLarge { .. } => failure(
                ErrorKind::OversizedInput,
                "The input file exceeds its size limit",
            ),
            _ => unsupported(),
        })
}

#[derive(Default)]
struct CaseCapture {
    frozen_inputs: Option<FrozenReplayInputs>,
    manifest: Option<ReplayManifest>,
    captured_request: Option<CapturedRequest>,
    recorded_responses: RecordedResponses,
    local_evidence: Option<CapturedLocalEvidence>,
}

/// What an invocation has established so far. Once input is admitted, a
/// failure is published from this record as a full unavailable decision, so
/// evaluated stages and incurred usage are never dropped.
#[derive(Default)]
struct Progress {
    /// Only the ordinary CLI may resolve discovery ambiguity through its terminal.
    interactive_source_selection: bool,
    caller: PipelineCaller,
    /// Private scope established before a live terminal may send any request.
    tui_scope: Option<TuiScope>,
    description_overlays: Option<crate::experiments::DescriptionOverlays>,
    ranking_experiment: Option<RankingExperiment>,
    complete_stages: bool,
    wire_variant: crate::jev::codec::WireVariant,
    admitted: Option<Admitted>,
    evaluated: Evaluated,
    metrics: ExecutionMetrics,
    cache_recording_failures: u64,
    ledger_finalization_unconfirmed: u64,
    /// A single-flight lease this invocation leads; completed on every path.
    lease: Option<(PathBuf, LeaderContext)>,
    capture: Option<CaseCapture>,
    /// What a run that then fails needs in order to still record the attempts it
    /// already paid for. A failing run emits no decision to record, so without
    /// this its provider cost exists nowhere durable — and a failed attempt is
    /// exactly the cost that no other record accounts for.
    failed_recording: Option<FailureRecording>,
    /// Prepared outcome, committed after fallible publication/capture work.
    pending_ledger: Option<PendingLedgerRecording>,
    /// Exact locally prepared result; storage rechecks it after stdout succeeds.
    prepared_emission: Option<crate::storage::PreparedEmission>,
    /// Normalized context bytes supplied in memory instead of the named file.
    supplied_context: Option<Vec<u8>>,
    /// Per-stage answers captured for an evaluation run; `None` otherwise.
    stage_evidence: Option<StageEvidence>,
    /// For an evaluation send bound to its preview: what its wide request
    /// must still be when it is about to be sent. `None`: not bound.
    expected_wide_digest: Option<WidePreview>,
    /// The advisory snoozes this decision applied, for its provenance.
    snooze_provenance: Option<Value>,
    /// Exact source generation captured by a native transcript reader.
    source_fence: Option<crate::context::freshness::SourceFence>,
}

/// Identity and cost carried out of a failing run, so an unavailable event can
/// own the attempts that were already made.
///
/// Everything here is captured before the first send and refreshed after each
/// stage settles, because the error itself unwinds past the point where the
/// session, roster and context are still in scope.
/// Writes each attempt's admission and reached-wire moment into the ledger as it happens.
///
/// The invocation's own [`crate::jev::AttemptProvenance`] already describes every attempt,
/// and for every ending this process survives that is the better record: it is complete,
/// and it is written once. This exists for the ending the process does not survive. If it
/// is killed while a request is on the wire, the provider may already have done the work
/// and charged for it, and no record written afterwards can establish that. Only a write
/// that happened before the wait survives it.
///
/// Both transitions are therefore written on the sending path, ahead of anything being
/// awaited, and both are best effort. A journal that cannot write loses evidence; one that
/// propagated its errors would cost the user the recommendation they asked for, which is
/// the worse failure. Every outcome here is discarded deliberately.
struct LedgerAttemptJournal<'a> {
    invocation: &'a ProcessInvocation,
    cx: Cx,
    location: crate::storage::LedgerLocation,
    owner_event_id: String,
    invocation_token: String,
    /// One reading of the wall clock at invocation entry, so that the monotonic instants the
    /// journal is handed become wall-clock times consistent with each other.
    entry_wall_clock_unix_ms: u64,
    wide_fingerprint: String,
    /// Not known when the session is built: the rerank request is derived from the wide
    /// answer. The pipeline publishes it here once it exists, through a lock rather than a
    /// second borrow, because by then the session holds this journal.
    rerank_fingerprint: Arc<Mutex<Option<String>>>,
}

impl LedgerAttemptJournal<'_> {
    /// The request fingerprint for a stage, or `None` when this stage has no durable home
    /// in the ranking-attempt table or its request is not yet known.
    fn stage_row(&self, stage: RankingStage) -> Option<(crate::storage::CandidateStage, String)> {
        match stage {
            RankingStage::Wide => Some((
                crate::storage::CandidateStage::Wide,
                self.wide_fingerprint.clone(),
            )),
            RankingStage::Rerank => self
                .rerank_fingerprint
                .lock()
                .ok()
                .and_then(|held| held.clone())
                .map(|fingerprint| (crate::storage::CandidateStage::Rerank, fingerprint)),
            // A breaker probe and an evaluation batch attempt are not ranking stages, and
            // filing either as one would attribute its cost to a ranking nobody asked for.
            RankingStage::Probe | RankingStage::Evaluation => None,
        }
    }
}

impl crate::jev::admission::AttemptJournal for LedgerAttemptJournal<'_> {
    fn admitted(
        &mut self,
        attempt_id: &str,
        stage: RankingStage,
        admitted_at: crate::limits::MonotonicMillis,
    ) {
        let Some((stage, request_fingerprint)) = self.stage_row(stage) else {
            return;
        };
        let attempt = crate::storage::NewProviderAttempt {
            attempt_id: crate::storage::ledger::attempt_row_key(
                &self.owner_event_id,
                &self.invocation_token,
                attempt_id,
            ),
            owner_event_id: self.owner_event_id.clone(),
            stage,
            request_fingerprint,
            admitted_at_unix_ms: self
                .entry_wall_clock_unix_ms
                .saturating_add(admitted_at.as_millis()),
            // Nothing has been sent and nothing has settled, so both stay absent rather
            // than being dated now. An admitted attempt cannot have been charged for.
            sent_at_unix_ms: None,
            completed_at_unix_ms: None,
            status: crate::storage::ledger::AttemptStatus::Admitted,
            input_tokens: None,
            output_tokens: None,
            http_status: None,
            error_kind: None,
        };
        let _ = crate::storage::ledger::record_attempt_admission(
            self.invocation,
            &self.cx,
            crate::storage::LedgerAccess::ExistingOnly,
            self.location.clone(),
            &attempt,
        );
    }

    fn reached_wire(&mut self, attempt_id: &str, sent_at: crate::limits::MonotonicMillis) {
        let key = crate::storage::ledger::attempt_row_key(
            &self.owner_event_id,
            &self.invocation_token,
            attempt_id,
        );
        let _ = crate::storage::ledger::record_attempt_reached_wire(
            self.invocation,
            &self.cx,
            crate::storage::LedgerAccess::ExistingOnly,
            self.location.clone(),
            &key,
            self.entry_wall_clock_unix_ms
                .saturating_add(sent_at.as_millis()),
        );
    }
}

struct PendingLedgerRecording {
    location: crate::storage::LedgerLocation,
    event: crate::storage::NewRankingEvent,
    candidates: Vec<crate::storage::NewRankingCandidate>,
    snapshot: crate::storage::NewRosterSnapshot,
    attempts: Vec<crate::storage::NewProviderAttempt>,
}

struct FailureRecording {
    ledger_dir: Option<PathBuf>,
    workspace_root: String,
    session_id: String,
    agent_branch: String,
    mode_channel: String,
    policy_version: &'static str,
    event_id: String,
    attempts: Vec<crate::storage::NewProviderAttempt>,
}

impl FailureRecording {
    fn new(
        ledger_dir: Option<&Path>,
        context: &NormalizedContext,
        identity: &RankingRecordIdentity,
        mode_channel: &str,
    ) -> Self {
        Self {
            ledger_dir: ledger_dir.map(Path::to_path_buf),
            workspace_root: identity.workspace_root.clone(),
            session_id: identity.session_id.clone(),
            agent_branch: context
                .branch_id
                .as_ref()
                .map_or_else(|| "main".to_string(), |branch| branch.as_str().to_owned()),
            mode_channel: mode_channel.to_owned(),
            policy_version: "ranking-v1",
            event_id: identity.event_id.clone(),
            attempts: Vec::new(),
        }
    }
}

impl Progress {
    /// Rebuild the stashed attempt rows from the session as it stands now.
    ///
    /// Called after each provider stage *including when that stage failed*: the
    /// attempt is settled by then, and the failing path is the one that needs it.
    fn stash_failed_attempts(
        &mut self,
        session: Option<&RetrySession<'_>>,
        wide_fingerprint: &RequestFingerprint,
        rerank_fingerprint: Option<&str>,
        clock: &EntryClock,
    ) {
        let Some(recording) = self.failed_recording.as_mut() else {
            return;
        };
        if let Some(evidence) =
            attempt_evidence(session, wide_fingerprint, rerank_fingerprint, clock)
        {
            recording.attempts = evidence.rows(&recording.event_id);
        }
    }
}

/// The admitted session and roster a full decision describes.
struct Admitted {
    event_id: String,
    harness: String,
    total: usize,
    partial: bool,
    snapshot_id: ContentHash,
    warnings: Vec<Value>,
    warnings_omitted: usize,
}

/// Assembles and executes the two-stage rank pipeline. Failures before input
/// admission are bare typed failures; later ones are full unavailable
/// decisions carrying the usage already incurred.
pub async fn execute_pipeline(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
) -> Result<OutputDocument, PipelineFailure> {
    execute_pipeline_with_recording(invocation, cx, args, transport)
        .await
        .map(|outcome| outcome.document)
}

/// Local completion facts for CLI publication and its post-output delivery
/// write. Serialized timing cannot authorize publication, and `persistence`
/// can describe a working response cache even when the ledger write failed.
pub(crate) struct PipelineOutcome {
    pub(crate) document: OutputDocument,
    pub(crate) ledger_recorded: bool,
    pub(crate) prepared_emission: Option<crate::storage::PreparedEmission>,
    pub(crate) completed_at: crate::limits::MonotonicMillis,
    #[cfg_attr(not(all(feature = "tui", unix)), allow(dead_code))]
    pub(crate) tui_scope: Option<TuiScope>,
}

/// A terminal keeps this opaque identity in memory between refreshes. Raw
/// workspace/session/producer identifiers never become part of its output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TuiScope(String);

/// One live terminal owns one binding for its whole lifetime. The first parsed
/// source fixes it even if that refresh later fails or its result is discarded.
#[derive(Clone, Default)]
pub(crate) struct TuiScopeBinding(Arc<Mutex<Option<TuiScope>>>);

impl TuiScopeBinding {
    #[cfg_attr(not(all(feature = "tui", unix)), allow(dead_code))]
    pub(crate) fn snapshot(&self) -> Option<TuiScope> {
        self.0.lock().ok().and_then(|scope| scope.clone())
    }

    fn bind(&self, observed: &TuiScope) -> Result<(), PipelineFailure> {
        let mut scope = self.0.lock().map_err(|_| {
            failure(
                ErrorKind::Superseded,
                "The live TUI session binding is unavailable",
            )
        })?;
        if let Some(expected) = scope.as_ref() {
            if expected != observed {
                return Err(failure(
                    ErrorKind::Superseded,
                    "The live TUI source changed workspace, session, producer, agent, or branch",
                ));
            }
        } else {
            *scope = Some(observed.clone());
        }
        Ok(())
    }
}

#[derive(Default)]
enum PipelineCaller {
    #[default]
    Ordinary,
    TerminalSelection,
    LiveTui {
        binding: TuiScopeBinding,
    },
}

pub(crate) async fn execute_pipeline_with_recording(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
) -> Result<PipelineOutcome, PipelineFailure> {
    execute_pipeline_supplied(
        invocation,
        cx,
        args,
        transport,
        None,
        None,
        None,
        PipelineCaller::Ordinary,
        None,
    )
    .await
}

/// Ordinary CLI source choice. Library, evaluation, and hook entry points
/// retain their noninteractive behavior; source stdin is never a choice stream.
pub(crate) async fn execute_pipeline_with_terminal_selection(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
) -> Result<PipelineOutcome, PipelineFailure> {
    execute_pipeline_supplied(
        invocation,
        cx,
        args,
        transport,
        None,
        None,
        None,
        PipelineCaller::TerminalSelection,
        None,
    )
    .await
}

/// Rank a repeatable, explicitly named source for the live terminal. Every
/// refresh keeps the ordinary provider/effect/deadline boundaries and binds its
/// source identity before admission. A local choice invokes this with an
/// explicit skill and ledger effects disabled, so it creates no second event.
#[cfg_attr(not(all(feature = "tui", unix)), allow(dead_code))]
pub(crate) async fn execute_pipeline_for_tui(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
    binding: &TuiScopeBinding,
) -> Result<PipelineOutcome, PipelineFailure> {
    let source = &args.source_options;
    if source.claude_hook
        || source.stdin_supplied
        || source.cass_session.is_some()
        || source.latest
        || (source.context.is_none() && source.transcript.is_none())
        || source
            .context
            .as_ref()
            .is_some_and(|path| path.as_path() == Path::new("-"))
        || args.save_case.is_some()
    {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Live TUI ranking requires an explicit repeatable context or transcript file",
        ));
    }
    execute_pipeline_supplied(
        invocation,
        cx,
        args,
        transport,
        None,
        None,
        None,
        PipelineCaller::LiveTui {
            binding: binding.clone(),
        },
        None,
    )
    .await
}

/// Owned normalized input; wire perturbations are set only by the evaluation
/// boundary, never by transcript fields, project configuration or ordinary rank.
pub struct EvaluationInput {
    bytes: Vec<u8>,
    wire_variant: crate::jev::codec::WireVariant,
    description_overlays: Option<crate::experiments::DescriptionOverlays>,
    ranking_experiment: Option<RankingExperiment>,
    complete_stages: bool,
}
impl From<Vec<u8>> for EvaluationInput {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            wire_variant: crate::jev::codec::WireVariant::Canonical,
            description_overlays: None,
            ranking_experiment: None,
            complete_stages: false,
        }
    }
}
impl EvaluationInput {
    pub(crate) fn with_wire_variant(
        bytes: Vec<u8>,
        wire_variant: crate::jev::codec::WireVariant,
    ) -> Self {
        Self {
            bytes,
            wire_variant,
            description_overlays: None,
            ranking_experiment: None,
            complete_stages: false,
        }
    }

    /// An explicit evaluation-only override, never read from a transcript or
    /// ordinary ranking configuration. Source files remain immutable.
    pub fn with_description_overlays(
        mut self,
        overlays: crate::experiments::DescriptionOverlays,
    ) -> Self {
        self.description_overlays = Some(overlays);
        self
    }

    /// Select a declared experiment for an isolated paired evaluation only.
    /// Ordinary rank and hooks never infer this from imported context.
    pub fn with_ranking_experiment(mut self, experiment: RankingExperiment) -> Self {
        self.ranking_experiment = Some(experiment);
        self
    }

    /// Collect rerank evidence even when the production gate abstains. This
    /// explicit evaluation mode shares the invocation's request/deadline limits
    /// and requires cache/ledger isolation; ordinary rank never enables it.
    pub fn with_complete_stages(mut self) -> Self {
        self.complete_stages = true;
        self
    }
}

/// Rank one normalized context already held in memory. The named normalized
/// source is replaced by these bytes, under the same input bound and parser.
pub async fn execute_pipeline_with_context(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
    context: impl Into<EvaluationInput>,
    evidence: &mut StageEvidence,
    expected_wide_digest: Option<WidePreview>,
) -> Result<OutputDocument, PipelineFailure> {
    execute_pipeline_supplied(
        invocation,
        cx,
        args,
        transport,
        Some(context.into()),
        Some(evidence),
        expected_wide_digest,
        PipelineCaller::Ordinary,
        None,
    )
    .await
    .map(|outcome| outcome.document)
}

/// Explicit in-memory replay capture for an isolated live evaluation. A failed
/// capture never erases the ranking's observed outcome or provider accounting.
/// Callers must report `error` or an absent replay instead of inventing evidence.
#[derive(Default)]
pub struct EvaluationReplayCapture {
    pub replay: Option<ReplayCase>,
    pub error: Option<PipelineFailure>,
}

/// Retain the canonical baseline's frozen evidence only when explicitly asked.
/// This performs no file export; the evaluation boundary owns private, bounded
/// publication after all requested cases settle. It never captures variants.
#[allow(clippy::too_many_arguments)]
pub async fn execute_pipeline_with_context_and_capture(
    invocation: &ProcessInvocation,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
    context: impl Into<EvaluationInput>,
    evidence: &mut StageEvidence,
    expected_wide_digest: Option<WidePreview>,
    capture: &mut EvaluationReplayCapture,
) -> Result<OutputDocument, PipelineFailure> {
    execute_pipeline_supplied(
        invocation,
        cx,
        args,
        transport,
        Some(context.into()),
        Some(evidence),
        expected_wide_digest,
        PipelineCaller::Ordinary,
        Some(capture),
    )
    .await
    .map(|outcome| outcome.document)
}

/// How many lexical hits an evaluation keeps for the Quill-only baseline.
const LEXICAL_EVIDENCE_LIMIT: usize = 10;

/// Quill's ranking of exactly the admitted skills, for evaluation only. A
/// lexical miss is `Some(empty)`; an engine, budget or deadline failure is
/// `None`, never an invented miss.
async fn lexical_baseline(
    roster: &ResolvedRoster,
    admitted: &[crate::roster::resolution::AdvisorySkill<'_>],
    input: QueryInput<'_>,
    cx: &Cx,
    clock: &EntryClock,
) -> Option<Vec<String>> {
    let admitted_ids: BTreeSet<&SkillId> = admitted.iter().map(|s| &s.binding.id).collect();
    let not_admitted: BTreeSet<SkillId> = roster
        .skills()
        .iter()
        .filter(|skill| {
            !skill
                .bindings()
                .iter()
                .any(|b| admitted_ids.contains(&b.id))
        })
        .filter_map(|skill| skill.bindings().first().map(|b| b.id.clone()))
        .collect();
    match crate::roster::retrieval::retrieve_ranked(
        roster,
        &not_admitted,
        input,
        RetrievalBudget::default(),
        cx,
        clock,
    )
    .await
    {
        Ok(selection) => Some(
            selection
                .candidates
                .iter()
                .take(LEXICAL_EVIDENCE_LIMIT)
                .map(|s| s.binding.id.as_str().to_owned())
                .collect(),
        ),
        Err(failure) if failure.kind == RetrievalError::RetrievalEmpty => Some(Vec::new()),
        Err(_) => None,
    }
}

/// Local metadata for an evaluated excerpt; the retained full body and selected
/// prose never enter the evaluation report.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PassageEvidence {
    pub skill_id: String,
    pub content_hash: String,
    pub selection_mode: String,
    pub selected_passage_index: Option<usize>,
    pub passage_count: usize,
    pub excerpt_scalars: usize,
    pub max_budget_scalars: usize,
    pub secrets_redacted: usize,
    pub query_fuel_budget: u64,
    /// The actual request builder can remove every body to meet its wire cap.
    pub rerank_body_cap: Option<usize>,
    pub selected_passage_included: bool,
}

async fn select_rerank_passages(
    roster: &ResolvedRoster,
    shortlist: &[SkillId],
    input: QueryInput<'_>,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<(BTreeMap<SkillId, rerank::BodyExcerpt>, Vec<PassageEvidence>), PipelineFailure> {
    let options = crate::roster::resolution::OptionMap::new(roster, shortlist).map_err(|_| {
        failure(
            ErrorKind::InvalidUsage,
            "Passage selection requires an eligible shortlist",
        )
    })?;
    let mut budget = RetrievalBudget::default();
    // Sequential indices release their memory before the next skill. Query fuel
    // is divided, never reset to the aggregate allowance for each skill.
    budget.query_fuel /= shortlist.len().max(1) as u64;
    let mut excerpts = BTreeMap::new();
    let mut evidence = Vec::with_capacity(shortlist.len());
    for skill in options.entries().values() {
        let selected = crate::experiments::select_skill_passage_excerpt_with_budget(
            cx,
            clock,
            skill.binding.id.as_str(),
            skill.record.source_content.as_str(),
            skill.record.body_full.as_str(),
            QueryInput {
                latest_request: input.latest_request,
                active_task: input.active_task,
                recent_errors: input.recent_errors,
            },
            budget,
        )
        .await
        .map_err(|error| failure(error.kind(), error.to_string()))?;
        let changed = selected.selection_mode == "quill-heading-passage";
        if changed {
            excerpts.insert(
                skill.binding.id.clone(),
                rerank::BodyExcerpt {
                    source_content: skill.record.source_content.clone(),
                    text: PrivateText::new(selected.excerpt.as_str()),
                },
            );
        }
        evidence.push(PassageEvidence {
            skill_id: selected.skill_id,
            content_hash: selected.content_hash,
            selection_mode: selected.selection_mode,
            selected_passage_index: selected.selected_passage_index,
            passage_count: selected.passage_count,
            // No-match fallbacks go through the unchanged normal builder.
            excerpt_scalars: if changed {
                selected.excerpt_scalars
            } else {
                skill.record.body_excerpt.as_str().chars().count()
            },
            max_budget_scalars: selected.max_budget_scalars,
            secrets_redacted: selected.secrets_redacted,
            query_fuel_budget: budget.query_fuel,
            rerank_body_cap: None,
            selected_passage_included: false,
        });
    }
    Ok((excerpts, evidence))
}

/// What each ranking stage produced for one evaluated case: the input to
/// baseline comparisons, which reuse these answers and make no extra request.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StageEvidence {
    /// Explicitly collect the stages needed to evaluate lower gate thresholds.
    #[serde(default)]
    pub complete_stages: bool,
    /// A supplemental low-gate stage failed; the production decision may still
    /// be valid, but the missing measurement must not count as complete evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_error: Option<String>,
    /// Additional elapsed time spent measuring a production-skipped rerank.
    #[serde(default)]
    pub measurement_elapsed_ms: u64,
    /// Identifies an evaluation-only description intervention. Missing means
    /// the unmodified source descriptions were used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_overlay_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking_experiment: Option<RankingExperiment>,
    /// Counts-only search diagnostics; no local query or skill prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_views: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passages: Vec<PassageEvidence>,
    /// Advisory candidates admitted to the wide stage, in admission order.
    pub admitted: Vec<String>,
    /// Whether Quill ranked the admitted set (roster overflow) rather than
    /// the whole advisory roster being admitted.
    pub quill_ranked: bool,
    pub wide: Option<WideEvidence>,
    pub rerank: Option<RerankEvidence>,
    /// Quill's lexical ranking of the admitted skills (at most ten), run for
    /// evaluation even when production admits the whole roster. `None` when
    /// it could not run; an empty list is a lexical miss.
    pub lexical: Option<Vec<String>>,
    /// Time the evaluation-only lexical pass took inside this ranking; zero
    /// when production ran Quill itself or no pass ran.
    #[serde(default)]
    pub lexical_elapsed_ms: u64,
    /// The run was bound to a disclosure preview and refused its wide request
    /// before any attempt, because the request no longer matched the preview.
    #[serde(default)]
    pub preview_refused: bool,
}

/// What an evaluation send was bound to by its disclosure preview.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidePreview {
    /// The preview's exact wide request: the send must still hash to it.
    Digest([u8; 32]),
    /// The preview ended locally and sent nothing, so any wide request now
    /// is one nobody previewed and is refused.
    NoRequest,
    /// Exact preview plus the independently frozen local candidate inventory.
    Bound {
        request: Option<[u8; 32]>,
        roster: [u8; 32],
    },
    /// A network-free preview checks the frozen physical roster before
    /// building the request. This alone cannot authorize a wide send.
    Roster([u8; 32]),
}

/// Local-only digest of the complete roster evidence, not provider text or
/// an option map. Equal descriptions cannot hide changed skill identities.
pub fn evaluation_roster_digest(roster: &ResolvedRoster) -> [u8; 32] {
    *blake3::hash(
        crate::roster::evidence::snapshot_id(roster)
            .as_str()
            .as_bytes(),
    )
    .as_bytes()
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WideEvidence {
    pub needs_skill: f64,
    pub none_probability: f64,
    /// Whether the production gate abstains; evaluation may still measure rerank.
    pub low_need: bool,
    /// Shortlisted skills with their raw wide probability, highest first.
    pub shortlist: Vec<(String, f64)>,
    /// The same top candidates whatever the gate decided.
    pub intrinsic_shortlist: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RerankEvidence {
    pub none_probability: f64,
    /// Each shortlisted skill's raw rerank probability and fit.
    pub candidates: Vec<(String, f64, f64)>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_pipeline_supplied(
    invocation: &ProcessInvocation,
    cx: &Cx,
    mut args: RankArgs,
    transport: Option<&dyn JevTransport>,
    supplied_context: Option<EvaluationInput>,
    evidence: Option<&mut StageEvidence>,
    expected_wide_digest: Option<WidePreview>,
    caller: PipelineCaller,
    mut replay_capture: Option<&mut EvaluationReplayCapture>,
) -> Result<PipelineOutcome, PipelineFailure> {
    if let Some(capture) = replay_capture.as_deref_mut() {
        *capture = EvaluationReplayCapture::default();
    }
    let clock = &invocation.clock();
    let interactive_source_selection = matches!(caller, PipelineCaller::TerminalSelection)
        && !args.source_options.claude_hook
        && evidence.is_none()
        && supplied_context.is_none();
    // Every effect restriction comes from the gate; `args.dry_run` can only add
    // the dry-run restriction, never remove one.
    if args.dry_run && !args.gate.policy().flags().dry_run {
        let mut flags = args.gate.policy().flags();
        flags.dry_run = true;
        args.gate = EffectGate::new(flags, args.gate.scope()).map_err(|conflicts| {
            let first = conflicts
                .first()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "conflicting effect flags".to_owned());
            failure(ErrorKind::InvalidUsage, first)
        })?;
    }
    let preview = args.gate.policy().flags().dry_run;
    if !preview && !args.shortlist_ids.is_empty() {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Shortlist IDs are stage-2 evidence for --dry-run only",
        ));
    }
    if args.source_options.claude_hook && args.save_case.is_some() {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "--save-case is not permitted in hook mode",
        ));
    }
    let save_case = args.save_case.clone();
    let effects = args.gate.receipt();
    let (supplied_context, wire_variant, description_overlays, ranking_experiment, complete_stages) =
        supplied_context.map_or(
            (
                None,
                crate::jev::codec::WireVariant::Canonical,
                None,
                None,
                false,
            ),
            |input| {
                (
                    Some(input.bytes),
                    input.wire_variant,
                    input.description_overlays,
                    input.ranking_experiment,
                    input.complete_stages,
                )
            },
        );
    if replay_capture.is_some()
        && (supplied_context.is_none()
            || evidence.is_none()
            || preview
            || args.source_options.claude_hook
            || args.save_case.is_some()
            || description_overlays.is_some()
            || ranking_experiment.is_some()
            || wire_variant != crate::jev::codec::WireVariant::Canonical
            || !args.gate.policy().flags().no_cache
            || !args.gate.policy().flags().no_ledger)
    {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Evaluation replay capture requires an isolated canonical live baseline",
        ));
    }
    if description_overlays.is_some() && ranking_experiment.is_some() {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Choose one ranking intervention per paired evaluation",
        ));
    }
    if (description_overlays.is_some() || ranking_experiment.is_some())
        && (evidence.is_none()
            || args.source_options.claude_hook
            || args.save_case.is_some()
            || (!preview
                && (!args.gate.policy().flags().no_cache || !args.gate.policy().flags().no_ledger)))
    {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Ranking interventions require isolated evaluation with no cache, ledger, hook, or capture",
        ));
    }
    if complete_stages
        && (evidence.is_none()
            || args.source_options.claude_hook
            || args.save_case.is_some()
            || (!preview
                && (!args.gate.policy().flags().no_cache || !args.gate.policy().flags().no_ledger)))
    {
        return Err(failure(
            ErrorKind::InvalidUsage,
            "Complete-stage measurement requires isolated evaluation with no cache, ledger, hook, or file capture",
        ));
    }
    let overlay_digest = description_overlays
        .as_ref()
        .map(|overlays| overlays.digest().to_owned());
    let mut progress = Progress {
        interactive_source_selection,
        caller,
        supplied_context,
        wire_variant,
        description_overlays,
        ranking_experiment,
        complete_stages,
        stage_evidence: evidence.is_some().then(|| StageEvidence {
            description_overlay_digest: overlay_digest,
            ranking_experiment,
            complete_stages,
            ..StageEvidence::default()
        }),
        expected_wide_digest,
        capture: (save_case.is_some() || replay_capture.is_some()).then(CaseCapture::default),
        ..Progress::default()
    };
    let result = rank_once(invocation, clock, cx, args, transport, &mut progress)
        .await
        .and_then(|doc| progress.evaluated.explain_disclosure(doc));
    let result = match (result, progress.snooze_provenance.take()) {
        (Ok(doc), Some(snoozes)) => doc.with_snoozes(snoozes).map_err(|e| {
            failure(
                ErrorKind::OutputLimit,
                format!("Snooze provenance contract error: {e:?}"),
            )
        }),
        (result, _) => result,
    };
    if let (Some(sink), Some(captured)) = (evidence, progress.stage_evidence.take()) {
        *sink = captured;
    }
    // Finalize every armed failure, including refusals before attempt admission:
    // those runs have finished and must not retain their generated/in-flight row.
    // Recording is optional and best effort; failure to write does not change
    // the error the caller sees. Disabled ledger policy never arms this state.
    finalize_failed_recording(invocation, &mut progress, terminal_failure_kind(&result));
    // Release a led lease on every path. Followers then find the recorded
    // pair, or send themselves when this run recorded nothing.
    let mut completion_superseded = false;
    let mut completion_unconfirmed = false;
    if let Some((leases, leader)) = progress.lease.take() {
        match persistent::complete(invocation, cx, &leases, &leader) {
            Some(crate::cache::PublishOutcome::Superseded { .. }) => completion_superseded = true,
            Some(crate::cache::PublishOutcome::Published) => {}
            None => completion_unconfirmed = true,
        }
    }
    // An optional coordination failure does not prove a successor exists.
    // Cache writes were already fenced; do not discard a valid answer merely
    // because completing that lease is busy or unavailable.
    let result = if completion_superseded && result.is_ok() {
        Err(failure(
            ErrorKind::Timeout,
            "Leader was superseded by successor before lease completion",
        ))
    } else {
        result
    };
    // Include final validation and lease release in reported latency. A lease
    // completion is a bounded storage effect, so check publication again after
    // it rather than trusting the earlier check inside rank_once.
    let result = result.and_then(|doc| {
        with_storage_warnings(
            doc,
            progress.cache_recording_failures,
            progress.ledger_finalization_unconfirmed,
            completion_unconfirmed,
            progress.evaluated.store_refused,
            progress.metrics.breaker_process_local,
        )
    });
    let result = result.and_then(|mut doc| {
        if matches!(
            doc.kind(),
            OutputKind::Decision(
                crate::output::Decision::Ranked
                    | crate::output::Decision::Abstain
                    | crate::output::Decision::Explicit
            )
        ) {
            admit_publication(clock.deadline(), clock.now(), clock.now()).map_err(|error| {
                failure(
                    ErrorKind::Timeout,
                    format!("Runtime suppressed late result: {error}"),
                )
            })?;
        }
        doc.record_elapsed(clock.now().as_millis());
        if let Some(save_path) = &save_case {
            // Freeze a decision only after verifying the source it describes.
            // Leave capture available for the terminal metadata on a refusal.
            validate_decision_source(invocation, cx, progress.source_fence.as_ref(), &doc)?;
            if let Some(capture) = progress.capture.take() {
                export_replay_case(
                    invocation,
                    cx,
                    capture,
                    progress.admitted.as_ref(),
                    &doc,
                    save_path,
                )?;
            }
            doc.record_elapsed(clock.now().as_millis());
        }
        Ok(doc)
    });
    // A dry run never publishes an actionable decision: a local result that
    // ends the run before any request is reported inside the preview.
    let result = match result {
        Ok(doc) if preview && matches!(doc.kind(), OutputKind::Decision(_)) => {
            preview_document(None, Some(doc.as_value().clone()), None, &effects)
        }
        result => result,
    };
    let result = result.and_then(|mut doc| {
        if let Some(recording) = progress.pending_ledger.as_mut() {
            // Validate the only possible metadata change before any success
            // write. A contract failure must still finalize the pending failure.
            let recorded_doc = if doc.as_value().get("persistence").is_some() {
                let mut value = doc.as_value().clone();
                value["persistence"] = Value::from(
                    Evaluated {
                        ledger_recorded: true,
                        ..progress.evaluated.clone()
                    }
                    .persistence(),
                );
                OutputDocument::from_value(value).map_err(|_| {
                    failure(
                        ErrorKind::OutputLimit,
                        "Final persistence metadata exceeds the output contract",
                    )
                })?
            } else {
                doc.clone()
            };
            let source = if matches!(
                doc.kind(),
                OutputKind::Decision(
                    crate::output::Decision::Ranked
                        | crate::output::Decision::Abstain
                        | crate::output::Decision::Explicit
                )
            ) {
                admit_publication(clock.deadline(), clock.now(), clock.now()).map_err(|error| {
                    failure(
                        ErrorKind::Timeout,
                        format!("Runtime suppressed late result: {error}"),
                    )
                })?;
                progress.source_fence.clone()
            } else {
                None
            };
            recording.event.elapsed_ms = clock.now().as_millis();
            let evidence = progress.evaluated.ranking_evidence();
            let recorded = crate::storage::ledger::record_ranking_with_source(
                invocation,
                *clock,
                cx,
                crate::storage::LedgerAccess::ExistingOnly,
                recording.location.clone(),
                &recording.event,
                &recording.candidates,
                Some(&recording.snapshot),
                &recording.attempts,
                Some(&evidence),
                source,
            );
            if matches!(recorded, Err(crate::storage::StoreError::TranscriptChanged)) {
                progress.evaluated.ledger_recorded = false;
                return Err(failure(
                    ErrorKind::Superseded,
                    "The selected source changed before the ranking could be recorded",
                ));
            }
            progress.evaluated.ledger_recorded = recorded.unwrap_or(false);
            if progress.evaluated.ledger_recorded {
                progress.prepared_emission = Some(crate::storage::PreparedEmission::new(
                    &recording.event,
                    &recording.candidates,
                ));
                doc = recorded_doc;
            } else {
                // Warnings were assembled before this final optional write.
                // A valid decision must still expose an unconfirmed outcome,
                // without repeating warnings already attached above.
                progress.ledger_finalization_unconfirmed += 1;
                doc = with_storage_warnings(doc, 0, 1, false, false, false)?;
            }
            doc.record_elapsed(clock.now().as_millis());
        }
        // The optional SQLite writer can wait even when it ultimately declines
        // the write. Check after all finalization I/O, including cache hits and
        // local decisions that had no ledger. An unavailable envelope carries
        // no authority to acknowledge an earlier prepared recommendation.
        if let Err(error) =
            validate_decision_source(invocation, cx, progress.source_fence.as_ref(), &doc)
        {
            progress.evaluated.ledger_recorded = false;
            progress.prepared_emission = None;
            return Err(error);
        }
        progress.pending_ledger = None;
        Ok(doc)
    });
    finalize_failed_recording(invocation, &mut progress, terminal_failure_kind(&result));
    let result = result.or_else(|failure| {
        let Some(admitted) = &progress.admitted else {
            return Err(failure);
        };
        let evaluated = Evaluated {
            metrics: progress.metrics.clone(),
            ..progress.evaluated.clone()
        };
        let terminal = |failure| {
            let doc = unavailable_document(&failure, admitted, &evaluated, clock.now().as_millis())
                .ok_or(failure)?;
            let doc = evaluated.explain_disclosure(doc)?;
            with_storage_warnings(
                doc,
                progress.cache_recording_failures,
                progress.ledger_finalization_unconfirmed,
                completion_unconfirmed,
                progress.evaluated.store_refused,
                progress.metrics.breaker_process_local,
            )
        };
        let mut doc = terminal(failure)?;
        // A failed rank still has a terminal outcome worth replaying. Taking
        // the capture exactly once also prevents retrying a failed export.
        if let Some(path) = &save_case
            && let Some(capture) = progress.capture.take()
        {
            if let Err(error) =
                export_replay_case(invocation, cx, capture, Some(admitted), &doc, path)
            {
                return terminal(error);
            }
            doc.record_elapsed(clock.now().as_millis());
        }
        Ok(doc)
    });
    if let Some(sink) = replay_capture {
        match (&result, progress.capture.take()) {
            (Ok(doc), Some(capture)) => {
                match finish_replay_capture(capture, progress.admitted.as_ref(), doc, clock) {
                    Ok(case) => sink.replay = Some(case),
                    Err(error) => sink.error = Some(error),
                }
            }
            (Err(error), _) => sink.error = Some(error.clone()),
            _ => {}
        }
    }
    result.map(|document| PipelineOutcome {
        document,
        ledger_recorded: progress.evaluated.ledger_recorded,
        prepared_emission: progress.prepared_emission,
        tui_scope: progress.tui_scope,
        // All pipeline work, including optional persistence, must finish before
        // the work cutoff. The caller may resume later in the cleanup reserve.
        completed_at: clock.now(),
    })
}

fn validate_decision_source(
    invocation: &ProcessInvocation,
    cx: &Cx,
    source: Option<&crate::context::freshness::SourceFence>,
    doc: &OutputDocument,
) -> Result<(), PipelineFailure> {
    if matches!(
        doc.kind(),
        OutputKind::Decision(
            crate::output::Decision::Ranked
                | crate::output::Decision::Abstain
                | crate::output::Decision::Explicit
        )
    ) && let Some(source) = source
    {
        source.validate(invocation, cx).map_err(|error| match error {
            crate::context::freshness::FreshnessError::Changed => failure(
                ErrorKind::Superseded,
                "The selected transcript changed before publication; capture the current turn again",
            ),
            crate::context::freshness::FreshnessError::Deadline => failure(
                ErrorKind::Timeout,
                "The transcript publication check exceeded the invocation deadline",
            ),
        })?;
    }
    Ok(())
}

/// File capture consumes the same bounded filesystem operation for successful
/// and unavailable decisions, including atomic no-clobber publication.
fn export_replay_case(
    invocation: &ProcessInvocation,
    cx: &Cx,
    capture: CaseCapture,
    admitted: Option<&Admitted>,
    doc: &OutputDocument,
    destination: &Path,
) -> Result<(), PipelineFailure> {
    let case = finish_replay_capture(capture, admitted, doc, &invocation.clock())?;
    let destination = destination.to_path_buf();
    run_blocking_leaf(
        invocation,
        cx,
        BlockingLeafKind::Filesystem,
        false,
        move || case.save_to_file(&destination),
    )
    .map_err(|err| {
        failure(
            ErrorKind::Timeout,
            format!("Case export did not complete within the invocation: {err}"),
        )
    })?
    .value
    .map_err(|err| failure(err.kind(), err.to_string()))
}

/// Assemble both file captures and explicitly requested evaluation captures
/// through the same privacy, artifact-digest, and replay validation boundary.
fn finish_replay_capture(
    capture: CaseCapture,
    admitted: Option<&Admitted>,
    doc: &OutputDocument,
    clock: &EntryClock,
) -> Result<ReplayCase, PipelineFailure> {
    let manifest = capture.manifest.unwrap_or_else(|| ReplayManifest {
        evidence_origin: "recorded".to_string(),
        adapter: admitted
            .map(|a| a.harness.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        model: None,
        stages_recorded: Vec::new(),
        prompt_summary: None,
    });
    let captured_request = capture.captured_request.unwrap_or_else(|| CapturedRequest {
        context_text: None,
        current_constraints: Vec::new(),
        candidate_options: Vec::new(),
    });
    let local_evidence = capture
        .local_evidence
        .unwrap_or_else(|| CapturedLocalEvidence {
            as_of_unix_ms: wall_clock_ms(),
            active_snoozes: Vec::new(),
            loaded_references: Vec::new(),
            scoring_profile: CapturedScoringProfile {
                gate_threshold: 0.30,
                fit_threshold: 0.30,
                w_fit: 1.0,
                w_prior: 0.0,
                w_phase: 0.0,
                top_k: 5,
                shortlist_m: None,
            },
        });
    let case_id = admitted
        .map(|a| format!("case-{}", a.event_id))
        .unwrap_or_else(|| format!("case-{}", clock.now().as_millis()));
    let mut case = ReplayCase {
        frozen_inputs: capture.frozen_inputs,
        schema_version: crate::replay::REPLAY_CASE_SCHEMA_VERSION,
        case_id,
        created_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        manifest,
        captured_request,
        recorded_responses: capture.recorded_responses,
        local_evidence,
        historical_decision: doc.as_value().clone(),
    };
    FrozenReplayInputs::redact_history(&mut case)
        .map_err(|err| failure(err.kind(), format!("Replay privacy failed: {err}")))?;
    FrozenReplayInputs::seal(&mut case)
        .map_err(|err| failure(err.kind(), format!("Replay digest failed: {err}")))?;
    case.validate()
        .map_err(|err| failure(err.kind(), format!("Replay case validation failed: {err}")))?;
    Ok(case)
}

fn with_storage_warnings(
    doc: OutputDocument,
    cache_recording_failures: u64,
    ledger_finalization_unconfirmed: u64,
    completion_unconfirmed: bool,
    store_refused: bool,
    breaker_process_local: bool,
) -> Result<OutputDocument, PipelineFailure> {
    if cache_recording_failures == 0
        && ledger_finalization_unconfirmed == 0
        && !completion_unconfirmed
        && !store_refused
        && !breaker_process_local
    {
        return Ok(doc);
    }
    let mut value = doc.as_value().clone();
    let Some(warnings) = value.get_mut("warnings").and_then(Value::as_array_mut) else {
        return Ok(doc);
    };
    let mut omitted = 0;
    for (kind, count, message) in [
        (
            "cache-recording-unavailable",
            cache_recording_failures,
            "Optional response cache recording was skipped",
        ),
        (
            "ledger-finalization-unconfirmed",
            ledger_finalization_unconfirmed,
            "Optional ledger finalization could not be confirmed; durable outcome and usage may remain unknown",
        ),
        (
            "coordination-completion-unconfirmed",
            u64::from(completion_unconfirmed),
            "Optional lease completion could not be confirmed",
        ),
        (
            "cache-unavailable",
            u64::from(store_refused),
            "Response cache unavailable; this run could not reuse or record responses",
        ),
        (
            "breaker-process-local",
            u64::from(breaker_process_local),
            "The shared provider cooldown store was unavailable; cooldown protection covered only this process",
        ),
    ] {
        if count == 0 {
            continue;
        }
        if warnings.len() < crate::output::MAX_WARNING_DETAILS {
            warnings.push(json!({"kind":kind,"count":count,"message":message}));
        } else {
            omitted += 1;
        }
    }
    value["warnings_omitted"] = json!(
        value["warnings_omitted"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(omitted)
    );
    let doc = OutputDocument::from_value(value).map_err(|_| {
        failure(
            ErrorKind::OutputLimit,
            "Optional storage warning is invalid",
        )
    })?;
    Ok(doc)
}

/// A full unavailable decision for a typed failure after admission, or `None`
/// when the failure has no matching public error kind and exit code.
fn unavailable_document(
    failure: &PipelineFailure,
    admitted: &Admitted,
    evaluated: &Evaluated,
    elapsed_ms: u64,
) -> Option<OutputDocument> {
    let (warnings, warnings_omitted) = (&admitted.warnings, admitted.warnings_omitted);
    let (code, kind, message) = failure;
    let kind = ErrorKind::ALL
        .iter()
        .copied()
        .find(|k| k.as_str() == *kind)?;
    if kind.exit_code() as u8 != *code {
        return None;
    }
    let error = OutputDocument::failure_with_details(
        kind,
        message,
        "Inspect local readiness and the structured error kind.",
        false,
    )
    .as_value()["error"]
        .clone();
    let val = json!({
        "schema_version": SCHEMA_VERSION,
        "event_id": admitted.event_id,
        "decision": "unavailable",
        "reason": kind.as_str(),
        "harness": admitted.harness,
        "context_quality": evaluated.quality.summary(),
        "quality": evaluated.quality.flags(),
        "roster": {
            "total": admitted.total,
            "eligible": evaluated.eligible,
            "wide_candidates": evaluated.wide,
            "shortlist": evaluated.shortlist,
            "partial": admitted.partial,
            "retrieval": evaluated.retrieval(),
            "provenance": {
                "snapshot_id": admitted.snapshot_id.as_str(),
                "policy_version": "ranking-v1",
                "wide_set_id": evaluated.wide_set_id.as_ref().map(ContentHash::as_str),
                "rerank_set_id": evaluated.rerank_set_id.as_ref().map(ContentHash::as_str),
            }
        },
        "needs_skill": evaluated.needs_skill,
        "choice_confidence": evaluated.choice_confidence,
        "none_probability": evaluated.none_probability,
        "phase": evaluated.phase,
        "skills": [],
        "omitted_rank_mass": null,
        "cache": evaluated.cache(),
        "model": evaluated.model(),
        "usage": evaluated.usage(),
        "persistence": evaluated.persistence(),
        "warnings": warnings,
        "warnings_omitted": warnings_omitted,
        "elapsed_ms": elapsed_ms,
        "error": error,
    });
    let document = OutputDocument::from_value(val).ok()?;
    if kind == ErrorKind::UnresolvedExplicit {
        return document.with_unresolved(evaluated.unresolved.clone()).ok();
    }
    if let Some(trace) = &evaluated.unavailable_trace
        && let Ok(traced) = document.clone().with_trace(trace.clone())
    {
        return Some(traced);
    }
    Some(document)
}

fn compute_context_digest(ctx: &NormalizedContext, events: &[NormalizedEvent]) -> ContentHash {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"sr.norm-context.v1\0");
    bytes.extend_from_slice(ctx.harness.as_str().as_bytes());
    bytes.push(0);
    if let Some(s) = &ctx.session_id {
        bytes.extend_from_slice(s.as_str().as_bytes());
    }
    bytes.push(0);
    if let Some(b) = &ctx.branch_id {
        bytes.extend_from_slice(b.as_str().as_bytes());
    }
    bytes.push(0);
    if let Some(e) = &ctx.context_epoch {
        bytes.extend_from_slice(e.as_str().as_bytes());
    }
    bytes.push(0);
    bytes.extend_from_slice(ctx.current_request.text.as_str().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&(events.len() as u64).to_le_bytes());
    if let Ok(evt_json) = serde_json::to_vec(events) {
        bytes.extend_from_slice(&evt_json);
    }
    ContentHash::from_bytes(&bytes)
}

/// A current inventory identifies a load, but does not date its content. Only
/// the complete result from that historical call can prove a matching version.
struct RosterSkillResolver {
    resolver: SimpleSkillResolver,
    // Only a verified native Pi source enables full-text `read` result proof.
    // Path identity alone, and every other input contract, keep unknown versions.
    native_pi_file_versions: BTreeMap<SkillId, (ContentHash, Option<ContentHash>)>,
}

impl SkillEvidenceResolver for RosterSkillResolver {
    fn resolve_tool(&self, name: &str, arguments: Option<&str>) -> Option<SkillMatch> {
        self.resolve_tool_result(name, arguments, None)
    }

    fn resolve_tool_result(
        &self,
        name: &str,
        arguments: Option<&str>,
        result: Option<&str>,
    ) -> Option<SkillMatch> {
        let mut matched = self.resolver.resolve_tool(name, arguments)?;
        if name == "read"
            && let Some((source, rendered)) = self.native_pi_file_versions.get(&matched.skill_id)
        {
            matched.source_content = Some(source.clone());
            matched.rendered_content = rendered.clone();
        }
        let verified = result.is_some_and(|result| {
            let observed = ContentHash::from_bytes(result.as_bytes());
            matched.source_content.as_ref() == Some(&observed)
                && matched
                    .rendered_content
                    .as_ref()
                    .is_none_or(|rendered| rendered == &observed)
        });
        if !verified {
            matched.source_content = None;
            matched.rendered_content = None;
        }
        Some(matched)
    }

    fn resolve_file_read(&self, path: &str) -> Option<SkillMatch> {
        self.resolver.resolve_file_read(path)
    }
}

pub(crate) fn skill_evidence_resolver_from_roster(
    roster: &ResolvedRoster,
    native_pi_file_results: bool,
) -> impl SkillEvidenceResolver {
    let mut resolver = SimpleSkillResolver::new();
    let mut native_pi_file_versions = BTreeMap::new();
    let mut resolved_names = BTreeMap::new();
    for skill in roster.skills() {
        let record = skill.record();
        let usage_kind = match record.usage_kind {
            crate::roster::UsageKind::Workflow => SkillUsageKind::Workflow,
            crate::roster::UsageKind::Reference => SkillUsageKind::Reference,
            crate::roster::UsageKind::Unknown => SkillUsageKind::Unknown,
        };
        let match_info = SkillMatch {
            skill_id: record.id.clone(),
            usage_kind,
            source_content: Some(record.source_content.clone()),
            rendered_content: record.rendered_content.clone(),
            has_dynamic_arguments: false,
            turn_scoped: false,
        };
        for binding in skill.bindings() {
            // Invocation evidence has the same name authority as a live load.
            // A display label is not callable, and iteration order must never
            // substitute a shadowed or ambiguous file for the resolved winner.
            let resolved_id = resolved_names
                .entry(binding.invocation.as_str())
                .or_insert_with(|| match roster.exact_name(binding.invocation.as_str()) {
                    ExactResolution::Resolved { id, .. } => Some(id),
                    _ => None,
                });
            if *resolved_id != Some(&binding.id) {
                continue;
            }
            resolver.register_tool(
                binding.invocation.as_str(),
                SkillMatch {
                    skill_id: binding.id.clone(),
                    ..match_info.clone()
                },
            );
        }

        let path_str = match &record.target {
            crate::roster::LoadTarget::File(p) => Some(p.as_path().to_string_lossy().to_string()),
            _ => None,
        };
        if let Some(p) = path_str {
            if native_pi_file_results {
                native_pi_file_versions.insert(
                    record.id.clone(),
                    (
                        record.source_content.clone(),
                        record.rendered_content.clone(),
                    ),
                );
            }
            let path_match = SkillMatch {
                source_content: None,
                rendered_content: None,
                ..match_info
            };
            resolver.register_path(p, path_match);
        }
    }
    RosterSkillResolver {
        resolver,
        native_pi_file_versions,
    }
}

fn preferred_advisory_binding(skill: &ResolvedSkill) -> Option<&Binding> {
    let mut verified = skill
        .bindings()
        .iter()
        .filter(|binding| matches!(binding.visibility, Visibility::Verified { .. }));
    verified
        .clone()
        .find(|binding| binding.restrictions.agent_invocable)
        .or_else(|| verified.next())
}

/// Presence belongs to a physical reference, even when its observed invocation
/// and its current advisory binding are different aliases. Normalize only the
/// ranking view; observations retain the binding that was actually invoked.
/// Roster groups come from opened file identity, never matching text or names.
fn resolve_loaded_reference_aliases(roster: &ResolvedRoster, records: &mut [LoadedSkillRecord]) {
    let mut advisory_ids = BTreeMap::new();
    for skill in roster.skills() {
        let Some(preferred) = preferred_advisory_binding(skill) else {
            continue;
        };
        for binding in skill.bindings() {
            advisory_ids.insert(&binding.id, &preferred.id);
        }
    }
    for record in records {
        if let Some(id) = advisory_ids.get(&record.skill_id) {
            record.skill_id = (**id).clone();
        }
    }
}

/// A completed lease may have a usable answer. If refresh is necessary, another
/// owner can publish a complete pair before acquisition returns. Recheck under
/// newly acquired leadership before authorizing fresh spend.
fn resolve_cache_lease<T>(
    observed: Option<LeaseAcquisition>,
    mut lookup_pair: impl FnMut() -> Option<T>,
    refresh: impl FnOnce() -> Option<LeaseAcquisition>,
) -> (Option<LeaseAcquisition>, Option<T>) {
    let current = match observed {
        Some(LeaseAcquisition::AlreadyCompleted) => {
            if let Some(pair) = lookup_pair() {
                return (Some(LeaseAcquisition::AlreadyCompleted), Some(pair));
            }
            refresh()
        }
        other => other,
    };
    let pair = match &current {
        // No earlier owner could have completed a first-generation lease.
        // Keep the ordinary cold miss to its original cache lookup.
        Some(LeaseAcquisition::Leading(leader))
            if leader.fencing_generation > crate::cache::FencingGeneration::initial() =>
        {
            lookup_pair()
        }
        _ => None,
    };
    (current, pair)
}

enum CoordinatedEvaluation<T> {
    Cached(T),
    Leading(LeaderContext, Option<T>),
    Uncoordinated,
    FollowerTimeout,
}

/// Resolve the current owner, not the history of owners this consumer followed.
/// Once an owner settles without an exact pair, a new acquisition may fail at
/// the optional storage boundary. That permits ordinary provider admission;
/// it does not leave the caller waiting on the owner that already settled.
async fn coordinate_evaluation<T>(
    invocation: &ProcessInvocation,
    cx: &Cx,
    clock: &EntryClock,
    leases: &Path,
    key: CoordinationKey,
    mut acquired: Option<LeaseAcquisition>,
    mut lookup_pair: impl FnMut() -> Option<T>,
) -> CoordinatedEvaluation<T> {
    loop {
        let (disposition, pair) = resolve_cache_lease(acquired, &mut lookup_pair, || {
            persistent::force_reacquire(invocation, cx, leases, key)
        });
        match disposition {
            Some(LeaseAcquisition::Leading(leader)) => {
                // A prior owner's pair may have appeared during acquisition.
                // Keep our new lease too so finalization can complete it.
                return CoordinatedEvaluation::Leading(leader, pair);
            }
            Some(LeaseAcquisition::Following(follower)) => {
                persistent::wait_for_leader(
                    invocation,
                    cx,
                    clock,
                    leases,
                    key,
                    follower.lease_expires_at_unix_ms,
                )
                .await;
                if let Some(cached) = lookup_pair() {
                    return CoordinatedEvaluation::Cached(cached);
                }
                if cx.is_cancel_requested() || clock.remaining_before_cleanup().as_millis() < 1_000
                {
                    return CoordinatedEvaluation::FollowerTimeout;
                }
                // The owner may have failed without publishing. Recheck
                // completion and the cache, or follow the next owner.
            }
            Some(LeaseAcquisition::AlreadyCompleted) => {
                return pair.map_or(
                    CoordinatedEvaluation::Uncoordinated,
                    CoordinatedEvaluation::Cached,
                );
            }
            None => return CoordinatedEvaluation::Uncoordinated,
        }
        acquired = persistent::acquire(invocation, cx, clock, leases, key).await;
    }
}

async fn rank_once(
    invocation: &ProcessInvocation,
    clock: &EntryClock,
    cx: &Cx,
    args: RankArgs,
    transport: Option<&dyn JevTransport>,
    progress: &mut Progress,
) -> Result<OutputDocument, PipelineFailure> {
    clock.admit_new_work().map_err(|_| {
        failure(
            ErrorKind::Timeout,
            "Invocation deadline exceeded before ranking start",
        )
    })?;

    // The entry point already folded `--dry-run` into the gate.
    let gate = args.gate;
    let dry_run = gate.policy().flags().dry_run;
    progress.evaluated.ledger_disabled = matches!(gate.ledger(), StoreAccess::Disabled(_));
    // 1. Initial configuration loading and policy receipt capture
    let config_files = ConfigFiles::new(args.workspace.clone(), args.user_config_root.clone());
    // The trusted request allowance lives under the user configuration root;
    // `--no-cache` never relocates its enforcement state.
    let allowance_paths = args
        .user_config_root
        .as_deref()
        .map(crate::allowance::AllowancePaths::for_user);
    let resolved_config = config_files.load(clock, args.sources.clone())?;
    // Explicit inputs for another harness never consult Claude's profile.
    // Normalized/Cass harness identity is known only after parsing the source.
    let selects_claude = args.source_options.claude_hook
        || args
            .source_options
            .harness
            .as_ref()
            .is_some_and(|harness| harness.as_str() == crate::adapter::CLAUDE_CODE_ID)
        || (args.source_options.context.is_none()
            && args.source_options.transcript.is_none()
            && args.source_options.cass_session.is_none());
    let mut claude_profile = selects_claude
        .then(|| {
            crate::claude_profile::ClaudeProfile::from_snapshot(
                args.home.as_deref(),
                &args.sources.environment,
            )
            .map_err(|error| failure(ErrorKind::InvalidConfiguration, error.to_string()))
        })
        .transpose()?;
    // Keep the full captured policy fixed. Admission compares only its own
    // dependency projection; accepting that check must not rebase thresholds
    // or weights that the final publication check still needs to validate.
    let current_receipt = resolved_config.receipt(gate.policy());

    let effective = resolved_config.effective();
    let mode_channel: &'static str = if dry_run {
        "shadow"
    } else if args.source_options.claude_hook {
        match effective.hook_mode() {
            crate::config::HookMode::Shadow => "shadow",
            crate::config::HookMode::Advisory => "advisory-hook",
        }
    } else if matches!(progress.caller, PipelineCaller::LiveTui { .. }) {
        "tui"
    } else {
        "cli"
    };
    let top = effective.top() as usize;
    let shortlist = effective.shortlist() as usize;
    let gate_threshold = effective.gate();
    let fits_threshold = effective.fits();

    // Validate size invariants: 1 <= top <= shortlist <= 32
    let sizes = Sizes::new(top, shortlist).map_err(|e| {
        failure(
            ErrorKind::InvalidConfiguration,
            format!("Invalid ranking sizes: {e:?}"),
        )
    })?;

    // 2. Select and ingest context source.
    let source_policy = gate.source_policy();
    let workspace_id =
        WorkspaceId::new(args.workspace.to_string_lossy().as_ref()).map_err(|_| {
            failure(
                ErrorKind::InvalidConfiguration,
                "Invalid workspace root path",
            )
        })?;

    // Without an explicit source, rank discovers this workspace's Claude
    // sessions under trusted transcript roots: Claude's projects directory
    // and any trusted-user `context.transcript_roots`.
    let transcript_roots: Vec<PathBuf> = claude_profile
        .as_ref()
        .and_then(crate::claude_profile::ClaudeProfile::directory)
        .into_iter()
        .map(|directory| directory.join("projects"))
        .chain(
            effective
                .transcript_roots()
                .iter()
                .map(|root| root.as_path().to_path_buf()),
        )
        .collect();
    let selection_outcome = args
        .source_options
        .clone()
        .resolve(
            workspace_id.clone(),
            source_policy,
            progress.interactive_source_selection,
            |workspace, _| {
                let (roots, path, id) = (
                    transcript_roots.clone(),
                    args.workspace.clone(),
                    workspace.clone(),
                );
                let discovery_cx = cx.clone();
                let discovery_clock = *clock;
                run_blocking_leaf(
                    invocation,
                    cx,
                    BlockingLeafKind::Filesystem,
                    false,
                    move || {
                        crate::context::discovery::discover_claude_sessions_before_cleanup(
                            &roots,
                            &path,
                            &id,
                            &discovery_cx,
                            &discovery_clock,
                        )
                    },
                )
                .and_then(|outcome| outcome.value)
                .map_err(|error| match error {
                    crate::runtime::RuntimeError::Cancelled => SourceError::DiscoveryCancelled,
                    crate::runtime::RuntimeError::Deadline(_)
                    | crate::runtime::RuntimeError::LateResultSuppressed => {
                        SourceError::DiscoveryDeadline
                    }
                    _ => SourceError::IncompleteInventory,
                })
            },
        )
        .map_err(|err| failure(err.kind(), err.to_string()))?;

    let source_selection = match selection_outcome {
        SelectionOutcome::Selected(sel) => sel,
        SelectionOutcome::NeedsChoice(choices) => {
            #[cfg(unix)]
            {
                crate::context::source::chooser::choose(choices, cx, clock)
                    .await
                    .map_err(|error| failure(error.kind(), error.to_string()))?
            }
            #[cfg(not(unix))]
            {
                let _ = choices;
                return Err(failure(
                    ErrorKind::AmbiguousSession,
                    "Multiple sessions available; select an exact source",
                ));
            }
        }
    };
    // A discovered session is disclosed with how it was chosen and how many
    // sessions were eligible. Recency never proves a session is the live one.
    progress.evaluated.source_warning = match source_selection.reason() {
        SelectionReason::UniqueInWorkspace => Some(json!({
            "kind": "discovered-session",
            "count": source_selection.candidate_count(),
            "message": "Used the only Claude session recorded for this workspace",
        })),
        SelectionReason::LatestRequested => Some(json!({
            "kind": "latest-session",
            "count": source_selection.candidate_count(),
            "message": "--latest chose the most recently active of this workspace's Claude sessions by recorded time; recency does not prove it is the live session",
        })),
        SelectionReason::InteractiveChoice => Some(json!({
            "kind": "selected-session",
            "count": source_selection.candidate_count(),
            "message": "Used the session explicitly selected from this workspace's complete inventory",
        })),
        SelectionReason::Explicit => None,
    };

    // Ingest normalized context or native transcript. A transcript read only
    // from its tail has windowed history; one with an unfinished last record,
    // an unread backlog, oversized or duplicate-key records, or tool results
    // whose invocations the read window does not explain has source gaps.
    let mut transcript_windowed = false;
    let mut transcript_gaps = false;
    let mut selected_leaf = None;
    let mut normalized_selected_branch = None;
    let mut parse_input = |bytes: &[u8]| {
        let input = parse_normalized_input(bytes).map_err(|error| {
            failure(
                ErrorKind::MalformedInput,
                format!("Invalid normalized context: {error}"),
            )
        })?;
        normalized_selected_branch = input.selected_branch;
        Ok::<_, PipelineFailure>(input.context)
    };
    let mut native_skill_selections: Vec<NativeSkillRequirement> = Vec::new();
    let mut input_resolved_branch: Option<crate::context::ActiveBranch> = None;
    let mut normalized_context = match source_selection.target() {
        SourceTarget::NormalizedFile(path) => {
            let bytes = match progress.supplied_context.take() {
                Some(bytes) if bytes.len() > crate::limits::NORMALIZED_CONTEXT_JSON_BYTES.max() => {
                    return Err(failure(
                        ErrorKind::OversizedInput,
                        "Normalized context exceeds 1 MiB",
                    ));
                }
                Some(bytes) => bytes,
                None if matches!(progress.caller, PipelineCaller::LiveTui { .. }) => {
                    let read = read_input_file_snapshot(
                        &args.workspace,
                        path.as_path(),
                        crate::limits::NORMALIZED_CONTEXT_JSON_BYTES,
                    )?;
                    let selected_path = if path.as_path().is_absolute() {
                        path.as_path().to_path_buf()
                    } else {
                        args.workspace.join(path.as_path())
                    };
                    progress.source_fence = Some(
                        crate::context::freshness::SourceFence::exact_file(selected_path, &read),
                    );
                    read.bytes().to_vec()
                }
                None => read_input_file(
                    &args.workspace,
                    path.as_path(),
                    crate::limits::NORMALIZED_CONTEXT_JSON_BYTES,
                )?,
            };
            parse_input(&bytes)?
        }
        SourceTarget::NormalizedStdin => {
            let limit = crate::limits::NORMALIZED_CONTEXT_JSON_BYTES.max();
            let mut bytes = Vec::new();
            crate::runtime::read_stdin_platform_before_cleanup(clock, limit, &mut bytes).map_err(
                |error| match error {
                    crate::runtime::RuntimeError::StdinTimeout => failure(
                        ErrorKind::Timeout,
                        "Normalized stdin reached the ranking deadline",
                    ),
                    crate::runtime::RuntimeError::Deadline(
                        crate::limits::LimitError::AboveLimit { .. },
                    ) => failure(
                        ErrorKind::OversizedInput,
                        "Normalized context on stdin exceeds 1 MiB",
                    ),
                    crate::runtime::RuntimeError::UnboundedLeaf => failure(
                        ErrorKind::UnsupportedInput,
                        "Bounded stdin is unavailable on this platform",
                    ),
                    _ => failure(
                        ErrorKind::MalformedInput,
                        "Failed to read context from stdin",
                    ),
                },
            )?;
            parse_input(&bytes)?
        }
        SourceTarget::PiTranscript(path) => {
            if args.roster_file.is_none() || effective.roster_roots().is_empty() {
                return Err(failure(
                    ErrorKind::UnusableRoster,
                    "Pi transcript input requires --roster and explicitly configured roster.roots",
                ));
            }
            let transcript_path = if path.as_path().is_absolute() {
                path.as_path().to_owned()
            } else {
                args.workspace.join(path.as_path())
            };
            let snapshot = crate::context::pi::snapshot_pi(
                invocation,
                cx,
                &transcript_path,
                &args.workspace,
                CursorKind::Ranking,
            )
            .map_err(|error| failure(error.kind(), error.to_string()))?;
            // A bounded or still-being-written Pi graph cannot establish the
            // branch scope needed by cache, ledger, and loaded-state reuse.
            if !snapshot.attribution_complete {
                return Err(failure(
                    ErrorKind::InsufficientContext,
                    "Pi ranking requires a complete transcript with verified active-branch ancestry",
                ));
            }
            progress.source_fence = snapshot.source_version.clone().map(|version| {
                crate::context::freshness::SourceFence::new(transcript_path, version, None)
            });
            transcript_gaps = snapshot.missing_tool_counterpart;
            selected_leaf = snapshot.cursor.last_event_id;
            native_skill_selections = snapshot
                .skill_selections
                .into_iter()
                .map(Into::into)
                .collect();
            snapshot.context
        }
        SourceTarget::CodexTranscript(path) => {
            if args.roster_file.is_none() || effective.roster_roots().is_empty() {
                return Err(failure(
                    ErrorKind::UnusableRoster,
                    "Codex transcript input requires --roster and explicitly configured roster.roots",
                ));
            }
            let transcript_path = if path.as_path().is_absolute() {
                path.as_path().to_owned()
            } else {
                args.workspace.join(path.as_path())
            };
            let snapshot = crate::context::codex::snapshot_codex_with_bases(
                invocation,
                cx,
                &transcript_path,
                &args.workspace,
                CursorKind::Ranking,
                &crate::context::source::history_base_paths(
                    &args.source_options.history_bases,
                    &args.workspace,
                ),
            )
            .map_err(|error| failure(error.kind(), error.to_string()))?;
            // Only a complete, authorized lineage establishes the scope of
            // cached decisions, ledger observations and explicit selections.
            if !snapshot.attribution_complete {
                return Err(failure(
                    ErrorKind::InsufficientContext,
                    "Codex ranking requires a complete transcript with verified active history",
                ));
            }
            let tip = snapshot.source_version.ok_or_else(|| {
                failure(
                    ErrorKind::InsufficientContext,
                    "Codex ranking requires a verified source generation",
                )
            })?;
            progress.source_fence = Some(
                crate::context::freshness::SourceFence::new(transcript_path, tip, None)
                    .with_prefixes(snapshot.base_versions),
            );
            transcript_gaps = snapshot.missing_tool_counterpart;
            selected_leaf = snapshot.cursor.last_event_id;
            native_skill_selections = snapshot
                .skill_selections
                .into_iter()
                .map(Into::into)
                .collect();
            snapshot.context
        }
        SourceTarget::ClaudeTranscript(path) => {
            // The transcript's own records attribute it to a session of this
            // workspace. Without that it has no durable identity, and its cache
            // and lease namespace stays private to this run. A discovered
            // session must still be the one discovery chose.
            // A relative path is resolved against this invocation's workspace,
            // once, so reading and attribution agree. Reading the raw relative
            // path while attributing the resolved one reported a transcript as
            // "not a regular file" when it was simply named relatively.
            let transcript_path = if path.as_path().is_absolute() {
                path.as_path().to_path_buf()
            } else {
                args.workspace.join(path.as_path())
            };
            let session = {
                let absolute = transcript_path.clone();
                let workspace = args.workspace.clone();
                run_blocking_leaf(
                    invocation,
                    cx,
                    BlockingLeafKind::Filesystem,
                    false,
                    move || crate::context::discovery::transcript_session(&absolute, &workspace),
                )
                .ok()
                .and_then(|outcome| outcome.value)
            };
            if let Some(expected) = source_selection.expected_identity()
                && expected.session != session
            {
                return Err(failure(
                    ErrorKind::MissingSession,
                    "The discovered session changed before it was read",
                ));
            }
            // Snapshot JSONL transcript
            let snapshot =
                snapshot_jsonl(invocation, cx, &transcript_path, None, CursorKind::Ranking)
                    .map_err(|e| {
                        failure(
                            ErrorKind::MalformedInput,
                            format!("Transcript snapshot failed: {e}"),
                        )
                    })?;

            progress.source_fence = snapshot.source_version.clone().map(|version| {
                crate::context::freshness::SourceFence::new(transcript_path, version, None)
            });
            transcript_windowed = snapshot.truncated_history;
            transcript_gaps = snapshot.incomplete_tail
                || snapshot.unread_backlog
                || snapshot
                    .skipped
                    .iter()
                    .any(|record| record.kind != crate::context::jsonl::SkipKind::Unmodeled)
                || (snapshot.missing_tool_counterpart && !snapshot.truncated_history);
            let selected = crate::context::claude::select_claude_snapshot(
                &snapshot,
                &args.workspace,
                session.as_ref(),
                &crate::context::BranchResolutionTarget::default(),
            )
            .map_err(|error| failure(error.kind(), error.to_string()))?;
            if let Some(expected) = source_selection.expected_identity()
                && expected.session != selected.session_id
            {
                return Err(failure(
                    ErrorKind::MissingSession,
                    "The selected transcript no longer proves its discovered session",
                ));
            }
            transcript_gaps |= selected.partial;
            selected_leaf = selected.branch.leaf_event_id.clone();
            let branch_id = selected.branch.branch_id.clone();
            let context_epoch = Some(selected.branch.current_epoch.clone());
            input_resolved_branch = Some(selected.branch);

            NormalizedContext {
                schema_version: 1,
                harness: HarnessId::new("claude_code").unwrap(),
                producer_id: None,
                workspace_root: PrivateText::new(args.workspace.to_string_lossy()),
                session_id: selected.session_id,
                agent_id: selected.agent_id,
                branch_id,
                context_epoch,
                current_request: selected.current_request,
                events: selected.events,
                explicit_skill_references: Vec::new(),
                supplied_loads: Vec::new(),
            }
        }
        SourceTarget::ClaudeHookStdin => {
            let limit = crate::limits::HOOK_STDIN_BYTES.max();
            let mut bytes = Vec::new();
            crate::runtime::read_stdin_platform_before_cleanup(clock, limit, &mut bytes).map_err(
                |error| match error {
                    crate::runtime::RuntimeError::StdinTimeout => failure(
                        ErrorKind::Timeout,
                        "Hook stdin reached the ranking deadline",
                    ),
                    crate::runtime::RuntimeError::Deadline(
                        crate::limits::LimitError::AboveLimit { .. },
                    ) => failure(
                        ErrorKind::OversizedInput,
                        "Hook payload on stdin exceeds 1 MiB",
                    ),
                    crate::runtime::RuntimeError::UnboundedLeaf => failure(
                        ErrorKind::UnsupportedInput,
                        "Bounded stdin is unavailable on this platform",
                    ),
                    _ => failure(
                        ErrorKind::MalformedInput,
                        "Failed to read hook payload from stdin",
                    ),
                },
            )?;
            let mut hook_input = crate::adapter::ClaudeUserPromptSubmit::from_json(
                &bytes,
                crate::adapter::UnknownFieldPolicy::RetainAdditive,
            )
            .map_err(|e| {
                failure(
                    ErrorKind::MalformedInput,
                    format!("Invalid hook input: {e}"),
                )
            })?;
            // Configuration and roster authority already belong to this
            // invocation's workspace. A payload cannot redirect either one.
            if let Some(cwd) = &hook_input.cwd {
                if !crate::context::claude::workspace_matches(cwd.as_str(), &args.workspace) {
                    return Err(failure(
                        ErrorKind::InvalidUsage,
                        "Claude hook cwd differs from the selected workspace",
                    ));
                }
            } else {
                hook_input.cwd = Some(PrivateText::new(args.workspace.to_string_lossy()));
            }
            // A turn a background task's notification started, while the agent
            // was idle, is a harness event rather than a user request. Under the
            // default policy it is counted apart as a non-turn and never sent,
            // like a notification inside a running turn (sr-sif6). Only Claude's
            // exact envelope matches, so a prompt that merely quotes it still ranks.
            if effective.notification_turns() == crate::config::NotificationTurns::Skip
                && is_task_notification_envelope(hook_input.prompt.as_str())
            {
                if matches!(gate.ledger(), StoreAccess::Enabled) {
                    crate::storage::hook_entries::record_hook_invocation(
                        args.ledger_dir.as_deref(),
                        crate::storage::hook_entries::HookCounter::NonTurns,
                    );
                }
                return Err(failure(
                    ErrorKind::UnsupportedInput,
                    "A task notification is not a user turn (hook.notification_turns = skip)",
                ));
            }
            // From here on a failure is a hook turn the availability cohort must
            // count. Arm the failure row now rather than after context capture, or
            // an overlay, roster or retrieval failure leaves no trace at all. The
            // row is replaced by the full one once the context names the turn.
            // Its id has its own namespace: the branch is still unresolved, so
            // sharing the full row's id would make a later successful delivery of
            // this prompt collide with it. Without the harness's prompt id the turn
            // has no stable identity, so the row is keyed to this invocation and a
            // redelivery counts again.
            if matches!(gate.ledger(), StoreAccess::Enabled) {
                progress.failed_recording = Some(FailureRecording {
                    ledger_dir: args.ledger_dir.clone(),
                    workspace_root: args.workspace.to_string_lossy().into_owned(),
                    session_id: hook_input
                        .session_id
                        .as_ref()
                        .map_or_else(|| "session-0".to_string(), |s| s.as_str().to_string()),
                    agent_branch: "unresolved".to_string(),
                    mode_channel: mode_channel.to_string(),
                    policy_version: "ranking-v1",
                    event_id: crate::storage::ledger::channel_event_id(
                        &hook_input.prompt_id.as_ref().map_or_else(
                            || format!("pre-context-invocation-{}", clock.invocation_row_mark()),
                            |id| format!("pre-context-{}", id.as_str()),
                        ),
                        mode_channel,
                    ),
                    attempts: Vec::new(),
                });
            }
            let overlay_request = crate::context::overlay::ClaudeOverlayRequest {
                hook_input,
                transcript_path: None,
                authorized_root: None,
            };
            let overlay = match crate::context::overlay::apply_claude_prompt_overlay_before(
                &overlay_request,
                clock,
            ) {
                // Not a turn, so neither ranked nor recorded as one. It is
                // counted apart so `hook_entries` can subtract it (sr-jdji).
                Err(crate::context::overlay::OverlayError::NotificationInTurn) => {
                    progress.failed_recording = None;
                    if matches!(gate.ledger(), StoreAccess::Enabled) {
                        crate::storage::hook_entries::record_hook_invocation(
                            args.ledger_dir.as_deref(),
                            crate::storage::hook_entries::HookCounter::NonTurns,
                        );
                    }
                    return Err(failure(
                        ErrorKind::UnsupportedInput,
                        "A task notification inside a running turn is not a user turn",
                    ));
                }
                overlay => overlay,
            }
            .map_err(|e| match e {
                crate::context::overlay::OverlayError::Deadline => {
                    failure(ErrorKind::Timeout, "Transcript overlay deadline exhausted")
                }
                crate::context::overlay::OverlayError::MissingPrompt => failure(
                    ErrorKind::MalformedInput,
                    "Hook stdin payload is missing prompt text",
                ),
                crate::context::overlay::OverlayError::SessionMismatch { .. }
                | crate::context::overlay::OverlayError::CrossSessionReadForbidden => failure(
                    ErrorKind::MissingSession,
                    "Transcript session does not match hook session",
                ),
                crate::context::overlay::OverlayError::AmbiguousBranch => failure(
                    ErrorKind::AmbiguousBranch,
                    "Transcript branch cannot be resolved",
                ),
                crate::context::overlay::OverlayError::SupersededPrompt => failure(
                    ErrorKind::Superseded,
                    "A newer user turn superseded the submitted hook prompt",
                ),
                crate::context::overlay::OverlayError::WorkspaceMismatch => failure(
                    ErrorKind::InvalidUsage,
                    "Claude transcript belongs to a different workspace",
                ),
                _ => failure(
                    ErrorKind::MalformedInput,
                    format!("Claude prompt overlay failed: {e}"),
                ),
            })?;
            if let (Some(path), Some(version)) = (
                overlay_request.hook_input.transcript_path.as_ref(),
                overlay.source_version.as_ref(),
            ) {
                progress.source_fence = Some(crate::context::freshness::SourceFence::new(
                    PathBuf::from(path.as_str()),
                    version.clone(),
                    crate::context::overlay::PromptEcho::from_overlay(&overlay_request, &overlay),
                ));
            }
            transcript_gaps = overlay.context_quality == crate::output::ContextQuality::Partial;
            transcript_windowed = overlay
                .active_branch
                .as_ref()
                .is_some_and(|b| b.ancestor_chain_truncated);
            // The overlay may carry native response metadata that no longer
            // exists in the normalized envelope. Reuse its exact projection.
            // Legacy flat inputs retain their existing ordered-history path.
            if let Some(branch) = overlay.active_branch
                && branch.events == overlay.events
            {
                selected_leaf = branch.leaf_event_id.clone();
                input_resolved_branch = Some(branch);
            }

            NormalizedContext {
                schema_version: 1,
                harness: HarnessId::new("claude_code").unwrap(),
                producer_id: None,
                workspace_root: PrivateText::new(args.workspace.to_string_lossy()),
                session_id: overlay.session_id,
                agent_id: None,
                branch_id: overlay.branch_id,
                context_epoch: input_resolved_branch
                    .as_ref()
                    .map(|branch| branch.current_epoch.clone()),
                current_request: overlay.current_request,
                events: overlay.events,
                explicit_skill_references: Vec::new(),
                supplied_loads: Vec::new(),
            }
        }
        SourceTarget::CassSession(path) => {
            cass_source::read(
                &args.workspace,
                args.home.as_deref(),
                path.as_path(),
                !effective.no_tools(),
                source_policy,
                cx,
                clock,
            )
            .await?
        }
    };

    if normalized_context.harness.as_str() == crate::adapter::CLAUDE_CODE_ID
        && claude_profile.is_none()
    {
        claude_profile = Some(
            crate::claude_profile::ClaudeProfile::from_snapshot(
                args.home.as_deref(),
                &args.sources.environment,
            )
            .map_err(|error| failure(ErrorKind::InvalidConfiguration, error.to_string()))?,
        );
    }

    let normalized_leaf = normalized_selected_branch
        .as_ref()
        .and_then(|branch| branch.leaf_event_id.clone());
    if let Some(branch) = normalized_selected_branch {
        selected_leaf = normalized_leaf.clone();
        input_resolved_branch = Some(branch);
    }

    if let PipelineCaller::LiveTui { binding } = &progress.caller {
        let scope = TuiScope::from_context(
            &normalized_context,
            source_selection.target(),
            &args.workspace,
        )?;
        binding.bind(&scope)?;
        progress.tui_scope = Some(scope);
    }

    let record_identity = RankingRecordIdentity::new(
        &normalized_context,
        source_selection.target(),
        &args.workspace,
        clock,
    )
    .with_normalized_leaf(normalized_leaf.as_ref())
    .with_channel(mode_channel);

    // A known turn can fail before there is a roster or provider request:
    // missing task context, exact resolution and lexical misses all belong in
    // the operational denominator. Arm only metadata here; finalization writes
    // the actual typed failure once, without inventing stage or roster evidence.
    // Unknown imports and unattributed native turns keep their existing later
    // provider-accounting path, rather than guessing a durable early identity.
    if matches!(gate.ledger(), StoreAccess::Enabled)
        && attributable_failure_context(&normalized_context, source_selection.target())
    {
        progress.failed_recording = Some(FailureRecording::new(
            args.ledger_dir.as_deref(),
            &normalized_context,
            &record_identity,
            mode_channel,
        ));
    }

    if normalized_context.current_request.event_id.is_none() {
        let derived = derive_request_event_id(&normalized_context);
        if let Ok(id) = crate::identity::EventId::new(&derived) {
            if let Some(branch) = input_resolved_branch.as_mut() {
                // A legacy native user record may be anonymous while later
                // assistant/tool work is retained. Attribute the structurally
                // selected user, without moving the branch's continuation leaf.
                if let Some(position) = branch.events.iter().rposition(|event| {
                    event.role == Role::User && event.kind == crate::context::EventKind::Message
                }) {
                    let selected_user = &branch.events[position];
                    if selected_user.event_id.is_none()
                        && selected_user.text == normalized_context.current_request.text
                    {
                        if let Some(source_position) = normalized_context
                            .events
                            .iter()
                            .rposition(|event| event == selected_user)
                        {
                            normalized_context.events[source_position].event_id = Some(id.clone());
                        }
                        branch.events[position].event_id = Some(id.clone());
                        if position + 1 == branch.events.len() {
                            branch.leaf_event_id = Some(id.clone());
                            selected_leaf = Some(id.clone());
                        }
                    }
                }
            } else if let Some(last_ev) = normalized_context.events.last_mut()
                && last_ev.event_id.is_none()
                && last_ev.text == normalized_context.current_request.text
            {
                last_ev.event_id = Some(id.clone());
            }
            normalized_context.current_request.event_id = Some(id);
        }
    }

    // 3. Resolve active branch & task anchor
    let branch_target = crate::context::branch::BranchResolutionTarget {
        target_event_id: selected_leaf
            .clone()
            .or_else(|| normalized_context.current_request.event_id.clone()),
        target_branch_id: normalized_context.branch_id.clone(),
        target_agent_id: normalized_context.agent_id.clone(),
    };
    let has_prepared_branch = input_resolved_branch.is_some();
    let resolved_branch = match input_resolved_branch {
        Some(branch) => crate::context::BranchResolution::Resolved(branch),
        None => resolve_active_branch(&normalized_context.events, &branch_target),
    };
    let active_branch = resolved_branch.active_branch();
    let prepared_branch = if has_prepared_branch {
        active_branch
    } else {
        None
    };

    let redactor = Redactor::default();
    let anchor_res = crate::context::anchor::resolve_task_anchor_with_branch(
        &normalized_context,
        None,
        &redactor,
        selected_leaf.as_ref(),
        prepared_branch,
        crate::context::anchor::ConflictCheck::AtRoster,
    );
    // An evaluation needs a task anchor. A terse continuation without an
    // antecedent or an uninspectable request never reaches ranking. Directive
    // conflicts are resolved together with the remaining exact requirements.
    let task_anchor_text = match &anchor_res {
        crate::context::anchor::AnchorResolution::Established(a) => a.text.as_str(),
        crate::context::anchor::AnchorResolution::MissingTaskContext { .. } => {
            return Err(failure(
                ErrorKind::InsufficientContext,
                "The request continues a task whose instruction is not in the context",
            ));
        }
        crate::context::anchor::AnchorResolution::OversizedInput { .. } => {
            return Err(failure(
                ErrorKind::OversizedInput,
                "The request is too large to inspect",
            ));
        }
        crate::context::anchor::AnchorResolution::ConflictingDirectives { .. } => {
            return Err(failure(
                ErrorKind::UnresolvedExplicit,
                "The context both requires and excludes the same skill",
            ));
        }
    };
    // Native skill selections bind a specific file, not just a name. Keep
    // them private until the supplied roster is loaded; only the actual
    // current request and its proven continuation anchor carry this authority.
    let selected_skill_requirements: Vec<_> = native_skill_selections
        .iter()
        .filter(|selection| {
            Some(&selection.event_id) == normalized_context.current_request.event_id.as_ref()
                || Some(&selection.event_id)
                    == anchor_res
                        .anchor()
                        .and_then(|anchor| anchor.source_event_id.as_ref())
        })
        .collect();
    let assessment_events = match (&normalized_leaf, active_branch) {
        (Some(_), Some(branch)) => branch.events.as_slice(),
        _ => normalized_context.events.as_slice(),
    };
    let has_history = assessment_events
        .iter()
        .any(|e| e.event_id.is_none() || e.event_id != normalized_context.current_request.event_id);
    progress.evaluated.quality = Quality {
        summary: if transcript_gaps {
            crate::output::ContextQuality::Partial
        } else if has_history {
            crate::output::ContextQuality::Complete
        } else {
            crate::output::ContextQuality::PromptOnly
        },
        prompt_complete: !normalized_context
            .current_request
            .essential_attachment_missing,
        history_windowed: transcript_windowed,
        attachments_omitted: normalized_context.current_request.attachments_omitted,
        source_gaps: transcript_gaps,
        ..Quality::default()
    };
    progress.evaluated.context_assessed = true;

    // Combine explicit skill directives from CLI flags, context, and anchor.
    // Exclusions come from trusted configuration and from any turn's
    // directives: they defeat advisory suggestions and conflict with a request.
    // Prompt directives name exact invocations as well as opaque skill IDs.
    // Preserve every target until the roster can resolve or reject it.
    let mut explicit_directives: Vec<String> = args
        .require_skills
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    let mut explicit_exclusions: Vec<String> = effective
        .exclude_skills()
        .iter()
        .map(|ex| ex.as_str().to_owned())
        .collect();
    if let crate::context::anchor::AnchorResolution::Established(ref a) = anchor_res {
        for directive in &a.directives {
            match directive.kind {
                crate::context::anchor::AnchorDirectiveKind::Require => {
                    explicit_directives.push(directive.target.clone());
                }
                crate::context::anchor::AnchorDirectiveKind::Exclude => {
                    if !explicit_exclusions.contains(&directive.target) {
                        explicit_exclusions.push(directive.target.clone());
                    }
                }
            }
        }
    }

    let mut trace_exclude_skills: Vec<SkillId> = Vec::new();
    for ex in &explicit_exclusions {
        if let Ok(id) = SkillId::new(ex)
            && !trace_exclude_skills.contains(&id)
        {
            trace_exclude_skills.push(id);
        }
    }

    let context_hash = compute_context_digest(&normalized_context, assessment_events);
    let trace_query_scope = TraceQueryScope {
        request_text: normalized_context.current_request.text.as_str(),
        why_not: args.why_not.as_ref(),
        gate_threshold,
        fits_threshold,
        top,
        shortlist,
        require_skills: &args.require_skills,
        exclude_skills: &trace_exclude_skills,
        context_hash: Some(context_hash),
        model: Some(effective.model().as_str()),
        endpoint: effective.endpoint().map(|e| e.as_str()),
        evaluation_hash: None,
    };

    // 4. Discover the selected roster. Claude's documented personal-over-project
    // precedence and configured-only direct layouts carry provisional labels,
    // not conformance claims. Other harnesses never inherit Claude's inventory.
    // Withheld, ambiguous and shadowed names stay excluded.
    let roster_source = roster::Source {
        workspace: &args.workspace,
        home: args.home.as_deref(),
        claude_profile: claude_profile
            .as_ref()
            .and_then(crate::claude_profile::ClaudeProfile::override_directory),
        manifest: args.roster_file.as_deref(),
        configured: effective.roster_roots(),
        harness: &normalized_context.harness,
    };
    // Local explicit resolution never needs a Git probe. The anchor already
    // parsed the full current prompt and active history before redaction.
    let needs_explicit = !explicit_directives.is_empty()
        || !selected_skill_requirements.is_empty()
        || !normalized_context.explicit_skill_references.is_empty();
    let tool_roots: Vec<PathBuf> = TRUSTED_TOOL_ROOTS.iter().map(PathBuf::from).collect();
    let (roster, captured_signals) = if needs_explicit {
        (roster_source.load_concurrent(cx, clock).await?, None)
    } else {
        let (loaded, signals) = crate::blocking::join_owned(
            roster_source.load_concurrent(cx, clock),
            crate::context::signals::collect(cx, clock, &args.workspace, &tool_roots),
        )
        .await;
        // Both operations have drained before propagating a roster error.
        (loaded?, Some(signals))
    };

    if let Some(
        WidePreview::Bound {
            roster: expected, ..
        }
        | WidePreview::Roster(expected),
    ) = progress.expected_wide_digest
        && evaluation_roster_digest(&roster) != expected
    {
        if let Some(evidence) = progress.stage_evidence.as_mut() {
            evidence.preview_refused = true;
        }
        return Err(failure(
            ErrorKind::Superseded,
            "The roster changed since evaluation preflight; not sent",
        ));
    }

    // Replace only private description metadata after checking the physical
    // source snapshot. Source hashes and bindings are deliberately unchanged:
    // final publication still revalidates the actual immutable skill files.
    let roster = match progress.description_overlays.as_ref() {
        Some(overlays) => roster
            .with_description_overlays(overlays)
            .map_err(|error| {
                if let Some(evidence) = progress.stage_evidence.as_mut() {
                    evidence.preview_refused = true;
                }
                failure(error.kind(), error.to_string())
            })?,
        None => roster,
    };

    let (warnings, warnings_omitted) =
        roster_warnings(&roster, progress.evaluated.source_warning.as_ref());
    progress.admitted = Some(Admitted {
        event_id: record_identity.event_id.clone(),
        harness: normalized_context.harness.as_str().to_owned(),
        total: roster.skills().len(),
        partial: roster.is_partial(),
        snapshot_id: crate::roster::evidence::snapshot_id(&roster),
        warnings,
        warnings_omitted,
    });

    // Explicit case capture must retain the admitted request even when local
    // resolution or overflow retrieval exits before any provider stage exists.
    // Later stages replace this minimal capture with their actual candidates
    // and frozen evidence; no response or roster completeness is invented here.
    if let Some(capture) = progress.capture.as_mut() {
        capture.manifest = Some(ReplayManifest {
            evidence_origin: "recorded".into(),
            adapter: normalized_context.harness.as_str().into(),
            model: None,
            stages_recorded: Vec::new(),
            prompt_summary: None,
        });
        capture.captured_request = Some(CapturedRequest {
            context_text: Some(capture_prose(
                normalized_context.current_request.text.as_str(),
            )?),
            current_constraints: Vec::new(),
            candidate_options: Vec::new(),
        });
        capture.local_evidence = Some(CapturedLocalEvidence {
            as_of_unix_ms: wall_clock_ms(),
            active_snoozes: Vec::new(),
            loaded_references: Vec::new(),
            scoring_profile: CapturedScoringProfile {
                gate_threshold: effective.gate(),
                fit_threshold: effective.fits(),
                w_fit: effective.w_fit(),
                w_prior: effective.w_prior(),
                w_phase: effective.w_phase(),
                top_k: effective.top() as usize,
                shortlist_m: Some(effective.shortlist() as usize),
            },
        });
    }

    let current_snapshot_id = crate::roster::evidence::snapshot_id(&roster);
    if let Some(cursor) = &args.cursor
        && cursor.snapshot_id != current_snapshot_id
    {
        return Err(failure(
            ErrorKind::RosterChanged,
            "The roster or query changed between trace pages.",
        ));
    }

    // 5. Explicit directives resolve locally, bypassing Jev and Quill. The
    // resolver runs even without a positive request: exclusions from the prompt,
    // earlier turns and configuration restrict the advisory candidates.
    let mut selected_ids = Vec::new();
    let mut selected_unresolved = Vec::new();
    for selection in selected_skill_requirements {
        use crate::roster::explicit::UnresolvedReason;
        use crate::roster::resolution::ExactResolution;
        let resolution = roster.exact_file(selection.path.as_path(), selection.name.as_str());
        let reason = match resolution {
            ExactResolution::Resolved { id, .. } => {
                selected_ids.push(id.clone());
                continue;
            }
            ExactResolution::Missing => UnresolvedReason::Missing,
            ExactResolution::Ambiguous => UnresolvedReason::Ambiguous,
            ExactResolution::Shadowed => UnresolvedReason::Shadowed,
            ExactResolution::Unverified => UnresolvedReason::Unverified,
            ExactResolution::Forbidden => UnresolvedReason::Forbidden,
        };
        selected_unresolved.push(crate::roster::explicit::UnresolvedRecord {
            target: selection.name.as_str().to_owned(),
            reason,
            diagnostic: "The selected skill file is not an available exact roster binding".into(),
        });
    }
    selected_ids.extend(normalized_context.explicit_skill_references.iter().cloned());
    let explicit_req = ExplicitResolutionRequest {
        cli_required_skills: explicit_directives,
        cli_excluded_skills: explicit_exclusions,
        context_skill_references: selected_ids,
        context_excluded_skills: Vec::new(),
        // The anchor already parsed the complete bounded current request and
        // selected history. Do not parse the current prompt a second time.
        user_prompt: None,
    };
    let mut explicit_result =
        resolve_with_unresolved_count(&explicit_req, &roster, selected_unresolved.len()).map_err(
            |e| {
                failure(
                    ErrorKind::InvalidUsage,
                    format!("Explicit resolution error: {e}"),
                )
            },
        )?;
    if !selected_unresolved.is_empty() {
        if let ExplicitResolutionResult::Unavailable { unresolved } = explicit_result {
            selected_unresolved.extend(unresolved);
        }
        explicit_result = ExplicitResolutionResult::Unavailable {
            unresolved: selected_unresolved,
        };
    }

    let mut excluded_skills = BTreeSet::new();
    match explicit_result {
        ExplicitResolutionResult::Resolved { skills, .. } => {
            let dependencies =
                roster::capture_dependencies(&roster, skills.iter().map(|skill| &skill.id), clock)?;
            // Revalidate policy receipt before publication of explicit result
            let (_refreshed, reval) = config_files.refresh(
                clock,
                &resolved_config,
                &current_receipt,
                PolicyBoundary::CliPublication(PublicationKind::Explicit),
            )?;
            if let Revalidation::Superseded(fields) = reval {
                return Err(failure(
                    ErrorKind::Superseded,
                    format!("Policy changed during evaluation: {fields:?}"),
                ));
            }
            if let Revalidation::InvalidConfiguration = reval {
                return Err(failure(
                    ErrorKind::InvalidConfiguration,
                    "Configuration became invalid before publication",
                ));
            }
            roster_source
                .validate_concurrent(&dependencies, cx, clock)
                .await?;
            let event_id_str = record_identity.event_id.clone();
            let explicit_candidates: Vec<crate::storage::NewRankingCandidate> = skills
                .iter()
                .enumerate()
                .map(|(i, s)| crate::storage::NewRankingCandidate {
                    event_id: event_id_str.clone(),
                    stage: crate::storage::CandidateStage::Wide,
                    skill_id: s.id.as_str().to_string(),
                    // Explicit resolution yields a binding id, which differs
                    // from the record id when the skill is reached by an alias.
                    skill_version: roster
                        .skills()
                        .iter()
                        .find(|sk| {
                            sk.record().id == s.id || sk.bindings().iter().any(|b| b.id == s.id)
                        })
                        .map(|sk| sk.record().source_content.as_str().to_string())
                        .unwrap_or_default(),
                    raw_probability: None,
                    normalized_probability: None,
                    fit_score: None,
                    rank_score: None,
                    rank_position: Some((i + 1) as u32),
                    excluded: false,
                    exclusion_reason: None,
                })
                .collect();
            progress.pending_ledger = prepare_ledger_record(
                &gate,
                args.ledger_dir.as_deref(),
                &roster,
                None,
                &normalized_context,
                &record_identity,
                crate::storage::DecisionKind::Explicit,
                "explicit-match",
                mode_channel,
                clock.now().as_millis(),
                &progress.metrics,
                &explicit_candidates,
                None,
            );
            let mut doc = build_explicit_document(
                &skills,
                &normalized_context,
                &record_identity,
                &roster,
                clock.now().as_millis(),
                &progress.evaluated,
            )?;
            if let Some(trace_val) =
                generate_explicit_trace(&args, &roster, &trace_query_scope, &skills)?
            {
                doc = doc.with_trace(trace_val).map_err(|e| {
                    failure(
                        ErrorKind::OutputLimit,
                        format!("Trace contract error: {e:?}"),
                    )
                })?;
            }
            if let Some(capture) = &mut progress.capture {
                // Explicit resolution reads the full local request before
                // redaction. Capture must redact it before summary truncation.
                let captured_text =
                    capture_prose(normalized_context.current_request.text.as_str())?;
                let mut candidate_options = Vec::with_capacity(skills.len());
                for s in &skills {
                    let skill = resolved_explicit_binding(&roster, &s.id)?;
                    let record = skill.record;
                    candidate_options.push(CapturedCandidate {
                        skill_id: s.id.as_str().to_string(),
                        invocation_name: s.invocation.as_str().to_string(),
                        visibility: Some(visibility_label(&skill.binding.visibility).to_owned()),
                        content_hash: record.source_content.as_str().to_string(),
                        source: skill.binding.source.as_str().to_string(),
                        usage_kind: record.usage_kind.as_str().to_string(),
                        description: Some(capture_prose(record.description_full.as_str())?),
                        excerpt: None,
                    });
                }
                let mut frozen = FrozenReplayInputs::new("local");
                frozen.roster_complete = !roster.is_partial();
                frozen.visible_roster = frozen_members(&roster, &BTreeSet::new());
                capture.frozen_inputs = Some(frozen);
                capture.manifest = Some(ReplayManifest {
                    evidence_origin: "recorded".to_string(),
                    adapter: normalized_context.harness.as_str().to_string(),
                    model: Some(effective.model().as_str().to_string()),
                    stages_recorded: Vec::new(),
                    prompt_summary: Some(
                        captured_text
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(120)
                            .collect(),
                    ),
                });
                capture.captured_request = Some(CapturedRequest {
                    context_text: Some(captured_text),
                    current_constraints: Vec::new(),
                    candidate_options,
                });
                capture.local_evidence = Some(CapturedLocalEvidence {
                    as_of_unix_ms: wall_clock_ms(),
                    active_snoozes: Vec::new(),
                    loaded_references: Vec::new(),
                    scoring_profile: CapturedScoringProfile {
                        gate_threshold: effective.gate(),
                        fit_threshold: effective.fits(),
                        w_fit: effective.w_fit(),
                        w_prior: effective.w_prior(),
                        w_phase: effective.w_phase(),
                        top_k: effective.top() as usize,
                        shortlist_m: Some(effective.shortlist() as usize),
                    },
                });
            }
            return Ok(doc);
        }
        ExplicitResolutionResult::Unavailable { unresolved } => {
            let msg = if let Some(first) = unresolved.first() {
                format!("Unresolved explicit skill: {}", first.target)
            } else {
                "Unresolved explicit skill".to_string()
            };
            progress.evaluated.unresolved = unresolved
                .iter()
                .map(|u| {
                    let reason = match u.reason {
                        crate::roster::explicit::UnresolvedReason::Missing => {
                            crate::output::UnresolvedReason::Missing
                        }
                        crate::roster::explicit::UnresolvedReason::Ambiguous => {
                            crate::output::UnresolvedReason::Ambiguous
                        }
                        crate::roster::explicit::UnresolvedReason::ConflictingDirective => {
                            crate::output::UnresolvedReason::ConflictingDirective
                        }
                        crate::roster::explicit::UnresolvedReason::Forbidden
                        | crate::roster::explicit::UnresolvedReason::Shadowed
                        | crate::roster::explicit::UnresolvedReason::Unverified
                        | crate::roster::explicit::UnresolvedReason::InvalidName => {
                            crate::output::UnresolvedReason::Restricted
                        }
                    };
                    crate::output::UnresolvedReference {
                        reference: u.target.clone(),
                        reason,
                    }
                })
                .collect();
            return Err(failure(ErrorKind::UnresolvedExplicit, msg));
        }
        ExplicitResolutionResult::NoneSpecified {
            excluded_skills: resolved,
        } => excluded_skills.extend(resolved),
    }

    // 6. Advisory candidate admission & local policy filtering
    // An exclusion, snooze, or reusable load can finish ranking before the
    // provider renderer runs. Never freeze that local result as a judged
    // abstention if the producer declared the request itself incomplete.
    // Exact user selections above do not need to infer the missing content.
    if normalized_context
        .current_request
        .essential_attachment_missing
    {
        progress.evaluated.quality.summary = crate::output::ContextQuality::Insufficient;
        return Err(failure(
            ErrorKind::InsufficientContext,
            "The request depends on an omitted attachment",
        ));
    }
    let evidence_resolver = skill_evidence_resolver_from_roster(
        &roster,
        matches!(
            source_selection.target(),
            SourceTarget::PiTranscript(_) | SourceTarget::CodexTranscript(_)
        ),
    );
    let default_epoch = crate::identity::ContextEpoch::new("epoch-0").expect("valid default epoch");
    let current_epoch = active_branch
        .map(|b| &b.current_epoch)
        .unwrap_or(&default_epoch);
    let mut loaded_records = extract_loaded_skill_records(
        &normalized_context.events,
        &evidence_resolver,
        active_branch,
        current_epoch,
    );
    resolve_loaded_reference_aliases(&roster, &mut loaded_records);
    let loaded_state = LoadedState {
        branch: active_branch,
        records: &loaded_records,
    };

    // Configuration and task exclusions were already resolved together above.
    // The exact resolver expands physical aliases without treating a display
    // label as an invocation or introducing unrelated candidate identities.
    let excluded_refs: BTreeSet<&SkillId> = excluded_skills.iter().collect();

    // Trusted advisory snoozes for this session's scope (I04). They are read
    // like configuration, also with the ledger or persistence disabled, never
    // cleaned up here, and applied before retrieval. Explicit requests were
    // resolved above and ignore them.
    let snooze_scope = current_snooze_scope(&normalized_context, &record_identity);
    let snooze_controls = match &snooze_scope {
        Some(scope) => config_files
            .snoozes(clock)?
            .controls(scope, crate::snooze::wall_clock_ms()),
        None => crate::snooze::ScopeControls::default(),
    };
    let mut snoozed_skills: BTreeSet<SkillId> = BTreeSet::new();
    if !snooze_controls.is_empty() {
        for skill in roster.skills() {
            let muted = snooze_controls.mutes(skill.record().id.as_str())
                || skill
                    .bindings()
                    .iter()
                    .any(|b| snooze_controls.mutes(b.id.as_str()));
            if muted {
                snoozed_skills.insert(skill.record().id.clone());
                snoozed_skills.extend(skill.bindings().iter().map(|b| b.id.clone()));
            }
        }
        progress.snooze_provenance = Some(json!({
            "all": snooze_controls.all,
            "skill_ids": snooze_controls.skills,
            "uncertain_expiry": snooze_controls.uncertain_expiry,
        }));
    }
    let snoozed_refs: BTreeSet<&SkillId> = snoozed_skills.iter().collect();
    let snooze_check = SnoozeCheck {
        scope: snooze_scope.as_ref(),
        used: &snooze_controls,
    };

    // Roster skills as AdvisorySkills: one per physical skill. Bindings of one
    // skill are aliases of the same file (reached through two roots, or a
    // symlink), and the provider's options are skills. Offering two would fail
    // the whole ranking as a duplicate option and inflate the overflow count.
    // Prefer a binding the agent may invoke, so admission still reports a
    // restriction only when every alias carries it.
    let mut initial_advisory: Vec<AdvisorySkill> = Vec::new();
    for skill in roster.skills() {
        if let Some(binding) = preferred_advisory_binding(skill) {
            initial_advisory.push(AdvisorySkill {
                record: skill.record(),
                binding,
            });
        }
    }

    if initial_advisory.is_empty() {
        // Reuse bounded, stable diagnostic codes; source paths and skill text
        // must not become part of this error, including on malformed input.
        let (warnings, _) = roster_warnings(&roster, None);
        let causes = warnings
            .iter()
            .filter_map(|warning| {
                Some(format!(
                    "{} ({})",
                    warning.get("kind")?.as_str()?,
                    warning.get("count")?.as_u64()?
                ))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut hint = "Run sr roster --json to inspect excluded records, visibility, and source causes. Check the selected harness and skill roots.".to_owned();
        if !causes.is_empty() {
            hint.push_str(" Observed causes: ");
            hint.push_str(&causes);
            hint.push('.');
        }
        let doc = OutputDocument::failure_with_details(
            ErrorKind::EmptyRoster,
            "No skills in the observed roster could be admitted",
            &hint,
            false,
        );
        return Ok(doc);
    }

    // Initial admission before Wide. Snoozed skills leave first; when they
    // were every advisory candidate, the decision abstains without Jev.
    let unsnoozed: Vec<AdvisorySkill> = initial_advisory
        .iter()
        .filter(|s| !snoozed_refs.contains(&s.binding.id) && !snoozed_refs.contains(&s.record.id))
        .copied()
        .collect();
    let admission = if unsnoozed.is_empty() {
        crate::eligibility::Admission {
            admitted: Vec::new(),
            removed: Vec::new(),
            verdict: Some(Verdict::Abstain(crate::eligibility::AbstainReason::Snoozed)),
        }
    } else {
        admit(&unsnoozed, &excluded_refs, loaded_state)
    };
    // Suppression depends on the current bytes of a reusable reference just
    // as selection depends on a candidate's bytes. Keep these dependencies
    // even when every candidate is already loaded or no retrieval is needed.
    let suppressed_content: BTreeSet<SkillId> = admission
        .removed
        .iter()
        .filter(|(_, reason)| *reason == crate::eligibility::Exclusion::AlreadyLoaded)
        .map(|(id, _)| id.clone())
        .collect();
    // Feedback needs eligibility for the whole historical roster, including
    // skills excluded before retrieval. Fit/model misses remain judgeable;
    // explicit exclusions, snoozes and proven reusable references do not.
    let historical_eligibility = HistoricalEligibility {
        excluded: excluded_skills.clone(),
        snoozed: snoozed_skills.clone(),
        already_loaded: suppressed_content.clone(),
    };
    // Explanations describe the admission decision, not merely a successful
    // historical load. Workflows and unproven reference versions remain
    // eligible even when they have load records.
    let loaded_refs: BTreeSet<&SkillId> = historical_eligibility.already_loaded.iter().collect();
    let policy_view = PolicyView {
        excluded: &excluded_refs,
        snoozed: &snoozed_refs,
        already_loaded: &loaded_refs,
    };
    if let Some(verdict) = admission.verdict {
        match verdict {
            Verdict::Abstain(reason) => {
                // A local exclusion or reusable load must not turn missing
                // evidence into a judged no-match. Use the same active branch,
                // disclosure profile and budgets as the provider path without
                // constructing a provider request or inspecting sibling tools.
                if crate::privacy::is_essential_tool_reference(task_anchor_text)
                    || crate::privacy::is_essential_tool_reference(
                        normalized_context.current_request.text.as_str(),
                    )
                {
                    let options = RenderContextOptions {
                        no_tools: effective.no_tools(),
                        context_profile: effective.context_profile(),
                        max_messages: effective.messages() as usize,
                        max_total_scalars: effective.budget_chars() as usize,
                        fail_on_unsupported_context: true,
                        redactor,
                        ..Default::default()
                    };
                    if let Err(error) =
                        crate::context::render::render_context_and_receipt_with_branch(
                            &normalized_context,
                            &options,
                            selected_leaf.as_ref(),
                            prepared_branch,
                        )
                    {
                        progress.evaluated.quality.summary =
                            crate::output::ContextQuality::Insufficient;
                        return Err(context_failure(error));
                    }
                }
                let mut prior_capture_warning = None;
                if let Some(capture) = &mut progress.capture {
                    // Local policy can finish a judged case before any provider
                    // request. Freeze its complete ineligible roster instead of
                    // exporting an empty fallback that cannot distinguish this
                    // valid abstention from missing inference evidence.
                    let captured_text =
                        capture_prose(normalized_context.current_request.text.as_str())?;
                    let mut frozen = FrozenReplayInputs::new("local");
                    frozen.roster_complete = !roster.is_partial();
                    frozen.visible_roster = frozen_members(&roster, &BTreeSet::new());
                    let captured_at_unix_ms = wall_clock_ms();
                    let prior_snapshot = match load_active_priors_for_pipeline(
                        &gate,
                        args.ledger_dir.as_deref(),
                        effective.w_prior(),
                        captured_at_unix_ms,
                        cx,
                        clock,
                    )
                    .await
                    {
                        Ok(snapshot) => snapshot,
                        Err(ActivePriorError::Evidence(error)) => {
                            // Local eligibility is independent of learned
                            // scores. Keep that proved outcome, but expose the
                            // missing baseline evidence in its optional capture.
                            prior_capture_warning = Some(error);
                            None
                        }
                        Err(error) => return Err(error.into_failure()),
                    };
                    // Priors did not participate in local admission. Keep only
                    // real evidence that predates this observation; never move
                    // the clock or invent an empty snapshot for calibration.
                    frozen.prior_snapshot = prior_snapshot
                        .as_ref()
                        .filter(|snapshot| {
                            snapshot.snapshot().as_of_unix_ms() < captured_at_unix_ms
                        })
                        .map(priors::LoadedPriors::to_serialized);
                    capture.frozen_inputs = Some(frozen);
                    capture.manifest = Some(ReplayManifest {
                        evidence_origin: "recorded".to_string(),
                        adapter: normalized_context.harness.as_str().to_string(),
                        model: Some(effective.model().as_str().to_string()),
                        stages_recorded: Vec::new(),
                        prompt_summary: Some(
                            captured_text
                                .lines()
                                .next()
                                .unwrap_or("")
                                .chars()
                                .take(120)
                                .collect(),
                        ),
                    });
                    capture.captured_request = Some(CapturedRequest {
                        context_text: Some(captured_text),
                        current_constraints: Vec::new(),
                        candidate_options: Vec::new(),
                    });
                    capture.local_evidence = Some(CapturedLocalEvidence {
                        as_of_unix_ms: captured_at_unix_ms,
                        active_snoozes: snoozed_skills
                            .iter()
                            .map(|id| id.as_str().to_owned())
                            .collect(),
                        loaded_references: initial_advisory
                            .iter()
                            .filter(|skill| suppressed_content.contains(&skill.binding.id))
                            .map(|skill| CapturedLoadedReference {
                                skill_id: skill.binding.id.as_str().into(),
                                content_hash: skill.record.source_content.as_str().into(),
                                availability: "available".into(),
                            })
                            .collect(),
                        scoring_profile: CapturedScoringProfile {
                            gate_threshold: effective.gate(),
                            fit_threshold: effective.fits(),
                            w_fit: effective.w_fit(),
                            w_prior: effective.w_prior(),
                            w_phase: effective.w_phase(),
                            top_k: effective.top() as usize,
                            shortlist_m: Some(effective.shortlist() as usize),
                        },
                    });
                }
                progress.pending_ledger = prepare_ledger_record(
                    &gate,
                    args.ledger_dir.as_deref(),
                    &roster,
                    Some(&historical_eligibility),
                    &normalized_context,
                    &record_identity,
                    crate::storage::DecisionKind::Abstain,
                    reason.as_str(),
                    mode_channel,
                    clock.now().as_millis(),
                    &progress.metrics,
                    &[],
                    None,
                );
                let mut doc = build_abstain_document(
                    reason.as_str(),
                    &normalized_context,
                    &record_identity,
                    &roster,
                    clock.now().as_millis(),
                    None,
                    &Evaluated {
                        eligible: admission.admitted.len(),
                        ..progress.evaluated.clone()
                    },
                );
                if let Some(warning) = prior_capture_warning {
                    doc = with_prior_capture_warning(doc, warning)?;
                }
                if let Some(trace_val) = generate_trace(
                    &args,
                    &roster,
                    &trace_query_scope,
                    Some(&policy_view),
                    &RetrievalView::NotEvaluated,
                    None,
                    gate_threshold,
                    None,
                    fits_threshold,
                    None,
                    None,
                    false,
                )? {
                    doc = doc.with_trace(trace_val).map_err(|e| {
                        failure(
                            ErrorKind::OutputLimit,
                            format!("Trace contract error: {e:?}"),
                        )
                    })?;
                }
                let dependencies =
                    roster::capture_dependencies(&roster, &suppressed_content, clock)?;
                validate_advisory_publication(
                    &roster_source,
                    &dependencies,
                    &config_files,
                    &resolved_config,
                    &current_receipt,
                    &snooze_check,
                    cx,
                    clock,
                )
                .await?;
                return Ok(doc);
            }
            Verdict::Unavailable(reason) => {
                let doc = OutputDocument::failure_with_details(
                    reason.kind(),
                    &format!("Candidate unavailable: {}", reason.as_str()),
                    "Check candidate eligibility and loaded state.",
                    false,
                );
                return Ok(doc);
            }
        }
    }

    let frozen_admitted: BTreeSet<SkillId> = if progress.capture.is_some() {
        admission
            .admitted
            .iter()
            .map(|s| s.binding.id.clone())
            .collect()
    } else {
        BTreeSet::new()
    };
    let eligible_count = admission.admitted.len();
    progress.evaluated.eligible = eligible_count;

    // Live overflow and the evaluation-only lexical baseline use exactly the
    // same bounded active-task diagnostics. Explicit requests and local policy
    // decisions already returned; this neither adds provider calls nor widens
    // no-tools/minimal disclosure. Do not inspect extra history when no lexical
    // query will run.
    let recent_errors =
        if eligible_count > wide::MAX_REAL_OPTIONS || progress.stage_evidence.is_some() {
            crate::context::render::retrieval_error_context_with_branch(
                &normalized_context,
                &RenderContextOptions {
                    no_tools: effective.no_tools(),
                    context_profile: effective.context_profile(),
                    max_messages: effective.messages() as usize,
                    redactor,
                    ..Default::default()
                },
                selected_leaf.as_ref(),
                prepared_branch,
            )
            .map_err(|error| match error {
                crate::context::render::RenderContextError::UnsupportedContext(_) => failure(
                    ErrorKind::InsufficientContext,
                    "Recent diagnostic context is not attributable to the active request",
                ),
                crate::context::render::RenderContextError::Redaction(_)
                | crate::context::render::RenderContextError::SecretsDetected(_) => failure(
                    ErrorKind::UnsupportedInput,
                    "Recent diagnostic context could not be selected safely",
                ),
                crate::context::render::RenderContextError::Serialization(_) => failure(
                    ErrorKind::OversizedInput,
                    "Recent diagnostic context could not be rendered within its bounds",
                ),
            })?
        } else {
            PrivateText::new("")
        };

    // 7. Bounded Quill retrieval if > 254 candidates
    let (candidate_skills, ran_quill, quill_method) = if admission.admitted.len()
        > wide::MAX_REAL_OPTIONS
    {
        let query_input = QueryInput {
            latest_request: normalized_context.current_request.text.as_str(),
            active_task: task_anchor_text,
            recent_errors: recent_errors.as_str(),
        };
        let budget = RetrievalBudget::default();
        // Quill must choose among what admission admitted, but it selects
        // from the whole roster. So every skill admission removed (excluded,
        // restricted or a loaded reference) is excluded here. One binding
        // per skill suffices: any excluded binding drops its skill.
        let admitted: BTreeSet<&SkillId> =
            admission.admitted.iter().map(|s| &s.binding.id).collect();
        let not_admitted: BTreeSet<SkillId> = roster
            .skills()
            .iter()
            .filter(|skill| !skill.bindings().iter().any(|b| admitted.contains(&b.id)))
            .filter_map(|skill| skill.bindings().first().map(|b| b.id.clone()))
            .collect();
        let retrieval =
            if progress.ranking_experiment == Some(RankingExperiment::MultiviewRetrieval) {
                crate::roster::retrieval::retrieve_multiview(
                    &roster,
                    &not_admitted,
                    query_input,
                    budget,
                    cx,
                    clock,
                )
                .await
            } else {
                retrieve(&roster, &not_admitted, query_input, budget, cx, clock).await
            };
        if let Some(evidence) = progress.stage_evidence.as_mut() {
            let diagnostics = match &retrieval {
                Ok(selection) => &selection.diagnostics,
                Err(error) => &error.diagnostics,
            };
            evidence.retrieval_views = diagnostics
                .multiview
                .as_ref()
                .and_then(|views| serde_json::to_value(views).ok());
        }
        let selection = retrieval.map_err(|err| match err.kind {
            RetrievalError::RetrievalEmpty => failure(
                ErrorKind::RetrievalEmpty,
                "Quill retrieval yielded 0 matches",
            ),
            RetrievalError::Deadline => failure(ErrorKind::Timeout, "Retrieval exceeded deadline"),
            _ => failure(
                ErrorKind::RetrievalFailure,
                format!("Retrieval error: {err}"),
            ),
        })?;
        if let Some(evidence) = progress.stage_evidence.as_mut() {
            evidence.lexical = Some(
                selection
                    .candidates
                    .iter()
                    .take(LEXICAL_EVIDENCE_LIMIT)
                    .map(|s| s.binding.id.as_str().to_owned())
                    .collect(),
            );
        }
        (selection.candidates, true, selection.diagnostics.method)
    } else {
        if progress.stage_evidence.is_some() {
            let started = std::time::Instant::now();
            let lexical = lexical_baseline(
                &roster,
                &admission.admitted,
                QueryInput {
                    latest_request: normalized_context.current_request.text.as_str(),
                    active_task: task_anchor_text,
                    recent_errors: recent_errors.as_str(),
                },
                cx,
                clock,
            )
            .await;
            if let Some(evidence) = progress.stage_evidence.as_mut() {
                evidence.lexical = lexical;
                evidence.lexical_elapsed_ms =
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            }
        }
        (admission.admitted, false, None)
    };

    if let Some(evidence) = progress.stage_evidence.as_mut() {
        evidence.admitted = candidate_skills
            .iter()
            .map(|s| s.binding.id.as_str().to_owned())
            .collect();
        evidence.quill_ranked = ran_quill;
    }
    let admitted_ids: BTreeSet<&SkillId> = candidate_skills.iter().map(|s| &s.binding.id).collect();
    let retrieval_view = if ran_quill {
        RetrievalView::Admitted {
            method: quill_method.unwrap_or(RetrievalMethod::FullRoster),
            ids: admitted_ids,
        }
    } else {
        RetrievalView::NotEvaluated
    };

    if candidate_skills.is_empty() {
        progress.pending_ledger = prepare_ledger_record(
            &gate,
            args.ledger_dir.as_deref(),
            &roster,
            Some(&historical_eligibility),
            &normalized_context,
            &record_identity,
            crate::storage::DecisionKind::Abstain,
            "no-shortlist-match",
            mode_channel,
            clock.now().as_millis(),
            &progress.metrics,
            &[],
            None,
        );
        let mut doc = build_abstain_document(
            "no-shortlist-match",
            &normalized_context,
            &record_identity,
            &roster,
            clock.now().as_millis(),
            None,
            &Evaluated {
                eligible: eligible_count,
                quill: ran_quill,
                ..progress.evaluated.clone()
            },
        );
        if let Some(trace_val) = generate_trace(
            &args,
            &roster,
            &trace_query_scope,
            Some(&policy_view),
            &retrieval_view,
            None,
            gate_threshold,
            None,
            fits_threshold,
            None,
            None,
            false,
        )? {
            doc = doc.with_trace(trace_val).map_err(|e| {
                failure(
                    ErrorKind::OutputLimit,
                    format!("Trace contract error: {e:?}"),
                )
            })?;
        }
        let dependencies = roster::capture_dependencies(
            &roster,
            initial_advisory.iter().map(|skill| &skill.binding.id),
            clock,
        )?;
        validate_advisory_publication(
            &roster_source,
            &dependencies,
            &config_files,
            &resolved_config,
            &current_receipt,
            &snooze_check,
            cx,
            clock,
        )
        .await?;
        return Ok(doc);
    }

    // 8. Capture roster dependencies for final revalidation
    let mut content_scope = suppressed_content;
    // Quill's cutoff depends on the indexed inventory, not just its winners.
    // Conservatively retain every visible binding when retrieval ran: a skill
    // omitted from the wide set may become relevant while Jev is evaluating it.
    let content_candidates = if ran_quill {
        &initial_advisory
    } else {
        &candidate_skills
    };
    for candidate in content_candidates {
        content_scope.insert(candidate.binding.id.clone());
    }
    let dependencies = roster::capture_dependencies(&roster, &content_scope, clock)?;

    // 9. Render context payload for Jev
    // Optional local project signals: filename markers, allowlisted tools in
    // fixed root-owned system directories (never PATH or repository-supplied
    // roots) and bounded repository-relative dirty paths from the safe Git
    // helper. Rendering redacts them and the profile may omit them.
    let signals = match captured_signals {
        Some(signals) => signals,
        None => crate::context::signals::collect(cx, clock, &args.workspace, &tool_roots).await,
    };
    // Describe only the locally proven reusable references that admission
    // removed. Successful-looking tool text, supplied load claims and opaque
    // IDs are not a separate source of reference availability. Full metadata
    // fields pass through the shared bounded redaction/receipt renderer below.
    let provider_references: Vec<_> = initial_advisory
        .iter()
        .filter(|skill| {
            historical_eligibility
                .already_loaded
                .contains(&skill.binding.id)
        })
        .map(|skill| crate::context::render::RenderedLoadedReference {
            name: skill.binding.invocation.as_str().to_owned(),
            summary: skill.record.description_full.as_str().to_owned(),
        })
        .collect();
    // Use the same active-task/configuration exclusions as local admission,
    // translated to actual selected invocation names, never local opaque IDs.
    let provider_exclusions = initial_advisory
        .iter()
        .filter(|skill| {
            excluded_refs.contains(&skill.binding.id) || excluded_refs.contains(&skill.record.id)
        })
        .map(|skill| skill.binding.invocation.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let provider_loaded_state = match source_selection.target() {
        SourceTarget::NormalizedFile(_) | SourceTarget::NormalizedStdin
            if !loaded_records.is_empty() || !normalized_context.supplied_loads.is_empty() =>
        {
            "supplied"
        }
        SourceTarget::ClaudeTranscript(_)
        | SourceTarget::PiTranscript(_)
        | SourceTarget::CodexTranscript(_)
        | SourceTarget::ClaudeHookStdin
            if !provider_references.is_empty()
                && !transcript_gaps
                && !transcript_windowed
                && active_branch.is_some_and(|branch| {
                    !branch.ancestor_chain_truncated && branch.compaction_count == 0
                }) =>
        {
            "observed"
        }
        _ => "unknown",
    };
    let render_opts = RenderContextOptions {
        no_tools: effective.no_tools(),
        context_profile: effective.context_profile(),
        max_messages: effective.messages() as usize,
        max_total_scalars: effective.budget_chars() as usize,
        redactor,
        project_signals: Some(&signals),
        loaded_references: provider_references,
        loaded_state: provider_loaded_state.to_owned(),
        explicit_exclusions: provider_exclusions,
        ..Default::default()
    };
    let (rendered_context, disclosure_receipt) =
        crate::context::render::render_context_and_receipt_with_branch(
            &normalized_context,
            &render_opts,
            selected_leaf.as_ref(),
            prepared_branch,
        )
        .map_err(context_failure)?;
    // Report the rendered input truthfully. Essential content that is missing,
    // or a latest request that had to be truncated, cannot support a ranked
    // result, so nothing is sent.
    let category = |c: crate::privacy::receipt::SourceCategory| {
        disclosure_receipt
            .categories
            .iter()
            .find(|r| r.category == c)
            .map_or((0, 0), |r| (r.omitted_count, r.truncated_count))
    };
    let (_, request_truncated) = category(crate::privacy::receipt::SourceCategory::UserRequest);
    let (history_omitted, history_truncated) =
        category(crate::privacy::receipt::SourceCategory::MessageHistory);
    if !dry_run && (args.explain || args.why_not.is_some()) {
        progress.evaluated.disclosure = Some(disclosure_receipt.clone());
    }
    let quality = &mut progress.evaluated.quality;
    quality.summary = match rendered_context.context_quality {
        crate::output::ContextQuality::Complete | crate::output::ContextQuality::PromptOnly
            if quality.source_gaps =>
        {
            crate::output::ContextQuality::Partial
        }
        rendered => rendered,
    };
    quality.prompt_complete &= request_truncated == 0;
    quality.history_windowed |= history_omitted + history_truncated > 0;
    if rendered_context.is_unsupported_context() || request_truncated > 0 {
        return Err(failure(
            ErrorKind::InsufficientContext,
            "The request or its essential context does not fit the admitted input",
        ));
    }

    // An enabled learned policy needs its actual evidence before cache/key
    // setup or inference can incur effects. Freeze one snapshot for scoring
    // and replay instead of rereading mutable evidence after provider work.
    let prior_cutoff_unix_ms = wall_clock_ms();
    let active_priors = load_active_priors_for_pipeline(
        &gate,
        args.ledger_dir.as_deref(),
        effective.w_prior(),
        prior_cutoff_unix_ms,
        cx,
        clock,
    )
    .await
    .map_err(ActivePriorError::into_failure)?;

    // 10. The exact response cache. Persistent entries need a trusted cache
    // directory, an enabled response-cache effect and a session identity to
    // scope them. Otherwise fingerprints are keyed with fresh randomness and
    // nothing outlives this invocation. An unusable store degrades to that.
    let store = match (&args.cache_dir, &normalized_context.session_id) {
        (Some(dir), Some(_)) => {
            match persistent::Store::open(invocation, cx, clock, &gate, dir).await {
                Ok(opened) => {
                    progress.evaluated.store_backed = opened.is_some();
                    progress.evaluated.store_disabled = opened.is_none();
                    opened
                }
                // A refused store is a real condition the run must disclose:
                // an ancestor a group can write to, a replaced directory, an
                // unqualified engine. Ranking continues uncached.
                Err(_) => {
                    progress.evaluated.store_refused = true;
                    None
                }
            }
        }
        _ => None,
    };
    let cache_key = match &store {
        Some(store) => store.key(),
        None => CacheKey::generate().map_err(|_| {
            failure(
                ErrorKind::StorageFailure,
                "Fingerprint key could not be generated",
            )
        })?,
    };
    let mut cache_ns = CacheNamespace::new(
        normalized_context.harness.clone(),
        store.as_ref().map_or(0, persistent::Store::generation),
    )
    .with_workspace(workspace_id.clone());
    if let Some(id) = &normalized_context.session_id {
        cache_ns = cache_ns.with_session(id.clone());
    }
    if let Some(id) = &normalized_context.branch_id {
        cache_ns = cache_ns.with_branch(id.clone());
    }
    if let Some(epoch) = &normalized_context.context_epoch {
        cache_ns = cache_ns.with_context_epoch(epoch.clone());
    }
    // Where the context came from and whose it is. A normalized import never
    // joins a native namespace, and producers, agents and native forks with
    // identical redacted requests never share a response or a lease.
    cache_ns = cache_ns.with_source_kind(match source_selection.target() {
        SourceTarget::NormalizedFile(_) | SourceTarget::NormalizedStdin => {
            crate::cache::SourceKind::Normalized
        }
        SourceTarget::CassSession(_) => crate::cache::SourceKind::Cass,
        SourceTarget::ClaudeTranscript(_)
        | SourceTarget::PiTranscript(_)
        | SourceTarget::CodexTranscript(_)
        | SourceTarget::ClaudeHookStdin => crate::cache::SourceKind::Native,
    });
    let native_adapter = match source_selection.target() {
        SourceTarget::ClaudeTranscript(_) | SourceTarget::ClaudeHookStdin => Some((
            crate::adapter::CLAUDE_CODE_ID,
            crate::adapter::CONTRACT_VERSION.to_string(),
        )),
        SourceTarget::PiTranscript(_) => Some((
            crate::context::pi::HARNESS_ID,
            crate::context::pi::CONTRACT_VERSION.to_owned(),
        )),
        SourceTarget::CodexTranscript(_) => Some((
            crate::context::codex::HARNESS_ID,
            crate::context::codex::CONTRACT_VERSION.to_owned(),
        )),
        _ => None,
    };
    if let Some((adapter, version)) = native_adapter {
        cache_ns = cache_ns.with_adapter(
            crate::identity::AdapterId::new(adapter).expect("fixed native adapter ID"),
            crate::identity::AdapterVersion::new(version).expect("fixed native adapter version"),
        );
    }
    if let Some(id) = &normalized_context.producer_id {
        cache_ns = cache_ns.with_producer(id.clone());
    }
    if let Some(id) = &normalized_context.agent_id {
        cache_ns = cache_ns.with_agent(id.clone());
    }
    if let Some(leaf) = active_branch.and_then(|branch| branch.leaf_event_id.clone()) {
        cache_ns = cache_ns.with_leaf_event(leaf);
    }
    let legacy_namespace = MemoryResponseCache::namespace_hash(&cache_key, &cache_ns);

    let candidate_ids: Vec<SkillId> = candidate_skills
        .iter()
        .map(|s| s.binding.id.clone())
        .collect();
    let candidate_digests: Vec<CandidateDigest> = candidate_skills
        .iter()
        .map(|s| CandidateDigest {
            skill_id: s.binding.id.clone(),
            content_hash: s.record.source_content.clone(),
            excerpt_hash: None,
        })
        .collect();

    let mut numeric_inputs: BTreeMap<SkillId, FrozenScoreInput> = candidate_skills
        .iter()
        .map(|skill| {
            let id = skill.binding.id.clone();
            let input = FrozenScoreInput {
                skill_id: id.as_str().into(),
                prior_delta: active_priors.as_ref().map_or(0.0, |priors| {
                    crate::learning::current_prior_delta(
                        priors.snapshot(),
                        id.as_str(),
                        skill.record.source_content.as_str(),
                    )
                }),
                // Filled from the validated wide distribution, once available.
                phase_match: 0.0,
            };
            (id, input)
        })
        .collect();

    if let Some(capture) = &mut progress.capture {
        let mut candidate_options = Vec::with_capacity(candidate_skills.len());
        for s in &candidate_skills {
            candidate_options.push(CapturedCandidate {
                skill_id: s.binding.id.as_str().to_string(),
                invocation_name: s.binding.invocation.as_str().to_string(),
                visibility: Some(visibility_label(&s.record.visibility).to_owned()),
                content_hash: s.record.source_content.as_str().to_string(),
                source: s.record.source.as_str().to_string(),
                usage_kind: s.record.usage_kind.as_str().to_string(),
                description: Some(capture_prose(s.record.description_full.as_str())?),
                excerpt: None,
            });
        }
        let admitted: BTreeSet<&SkillId> = frozen_admitted.iter().collect();
        let mut frozen = FrozenReplayInputs::new(match effective.provider() {
            crate::config::Provider::TypeSafe => "typesafe",
            crate::config::Provider::Cloudflare => "cloudflare",
        });
        frozen.roster_complete = !roster.is_partial();
        frozen.visible_roster = frozen_members(&roster, &admitted);
        frozen.numeric_inputs = numeric_inputs.values().cloned().collect();
        frozen.prior_snapshot = active_priors
            .as_ref()
            .map(priors::LoadedPriors::to_serialized);
        capture.frozen_inputs = Some(frozen);
        capture.manifest = Some(ReplayManifest {
            evidence_origin: "recorded".to_string(),
            adapter: normalized_context.harness.as_str().to_string(),
            model: Some(effective.model().as_str().to_string()),
            stages_recorded: Vec::new(),
            prompt_summary: Some(
                rendered_context
                    .latest_user_request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect(),
            ),
        });
        capture.captured_request = Some(CapturedRequest {
            context_text: Some(rendered_context.latest_user_request.clone()),
            current_constraints: Vec::new(),
            candidate_options,
        });
        capture.local_evidence = Some(CapturedLocalEvidence {
            as_of_unix_ms: wall_clock_ms(),
            active_snoozes: snoozed_skills
                .iter()
                .map(|id| id.as_str().to_owned())
                .collect(),
            loaded_references: admission
                .removed
                .iter()
                .filter(|(_, why)| *why == crate::eligibility::Exclusion::AlreadyLoaded)
                .filter_map(|(id, _)| initial_advisory.iter().find(|s| s.binding.id == *id))
                .map(|s| CapturedLoadedReference {
                    skill_id: s.binding.id.as_str().into(),
                    content_hash: s.record.source_content.as_str().into(),
                    availability: "available".into(),
                })
                .collect(),
            scoring_profile: CapturedScoringProfile {
                gate_threshold: effective.gate(),
                fit_threshold: effective.fits(),
                w_fit: effective.w_fit(),
                w_prior: effective.w_prior(),
                w_phase: effective.w_phase(),
                top_k: effective.top() as usize,
                shortlist_m: Some(effective.shortlist() as usize),
            },
        });
    }

    // One transport, credential binding and attempt allowance per invocation:
    // at most two logical requests and four HTTP attempts, with classified
    // retries inside the entry deadline. Opened only when a send is due, so
    // refused runs never construct a client.
    let mut owned_client: Option<JevClient> = None;
    let mut bound_credential: Option<OriginScopedCredential> = None;
    let mut session: Option<RetrySession<'_>> = None;

    // 11. Stage 1 (Wide) Call or Cache Hit
    let wire_variant = progress.wire_variant;
    let wide_builder = wide::build_with_variant(
        &roster,
        &candidate_ids,
        &rendered_context,
        effective.model().as_str(),
        false, // include_stuck
        wire_variant,
    )
    .map_err(|e| failure(e.kind(), format!("Wide build failed: {e:?}")))?;
    progress.evaluated.quality.history_windowed |= wide_builder.trimming().dropped_messages > 0;
    progress.evaluated.wide_trimming = Some(wide_builder.trimming());

    if let Some(frozen) = progress
        .capture
        .as_mut()
        .and_then(|c| c.frozen_inputs.as_mut())
    {
        frozen.stages.push(
            FrozenStage::capture(
                "wide",
                wide_builder.request(),
                wide_builder.options(),
                &frozen.provider,
            )
            .map_err(|err| failure(err.kind(), format!("Wide capture failed: {err}")))?,
        );
    }

    // Final provider bytes include the native wrapper's size and nesting.
    // Logical builder bytes retain evaluation option order for cache/replay identity below.
    let request_format = match effective.provider() {
        crate::config::Provider::TypeSafe => crate::jev::codec::RequestFormat::TypeSafe,
        crate::config::Provider::Cloudflare => crate::jev::codec::RequestFormat::Cloudflare,
    };
    let wide_wire = wide_builder
        .request()
        .to_wire_json(request_format)
        .map_err(|e| failure(e.kind(), format!("Wide wire encoding failed: {e}")))?;

    // A stateless preview: the exact redacted bytes a matching `--no-persist`
    // run would send. Stage 2 is previewed only for supplied shortlist IDs.
    if dry_run {
        let mut stages = vec![preview_stage("wide", &wide_wire, candidate_ids.len())?];
        if !args.shortlist_ids.is_empty() {
            // `effective` is `(M, K)`: a stage-2 shortlist holds up to M.
            let (shortlist, _) = sizes.effective(candidate_ids.len());
            let mut seen = BTreeSet::new();
            if args.shortlist_ids.len() > shortlist
                || args
                    .shortlist_ids
                    .iter()
                    .any(|id| !candidate_ids.contains(id) || !seen.insert(id))
            {
                return Err(failure(
                    ErrorKind::InvalidUsage,
                    format!("Shortlist IDs must be distinct wide candidates, at most {shortlist}"),
                ));
            }
            let excerpts =
                if progress.ranking_experiment == Some(RankingExperiment::PassageExcerpts) {
                    let (excerpts, passages) = select_rerank_passages(
                        &roster,
                        &args.shortlist_ids,
                        QueryInput {
                            latest_request: normalized_context.current_request.text.as_str(),
                            active_task: task_anchor_text,
                            recent_errors: recent_errors.as_str(),
                        },
                        cx,
                        clock,
                    )
                    .await?;
                    if let Some(evidence) = progress.stage_evidence.as_mut() {
                        evidence.passages = passages;
                    }
                    excerpts
                } else {
                    BTreeMap::new()
                };
            let rerank_builder = rerank::build_with_excerpts(
                &roster,
                &args.shortlist_ids,
                &rendered_context,
                effective.model().as_str(),
                wire_variant,
                &excerpts,
            )
            .map_err(|e| failure(e.kind(), format!("Rerank build failed: {e:?}")))?;
            if let Some(evidence) = progress.stage_evidence.as_mut() {
                for passage in &mut evidence.passages {
                    passage.rerank_body_cap = Some(rerank_builder.trimming().body_cap);
                    passage.selected_passage_included =
                        passage.rerank_body_cap.is_some_and(|cap| cap > 0)
                            && passage.selection_mode == "quill-heading-passage";
                }
            }
            let rerank_wire = rerank_builder
                .request()
                .to_wire_json(request_format)
                .map_err(|e| failure(e.kind(), format!("Rerank wire encoding failed: {e}")))?;
            stages.push(preview_stage(
                "rerank",
                &rerank_wire,
                args.shortlist_ids.len(),
            )?);
        }
        let disclosure = serde_json::to_value(&disclosure_receipt).map_err(|_| {
            let kind = ErrorKind::OutputLimit;
            failure(kind, "Disclosure receipt could not be encoded")
        })?;
        return preview_document(
            Some(json!({
                "model": effective.model().as_str(),
                "stages": stages,
                "trimming": {
                    "dropped_messages": wide_builder.trimming().dropped_messages,
                    "description_cap": wide_builder.trimming().description_cap,
                    "omitted_description_scalars":
                        wide_builder.trimming().omitted_description_scalars,
                    "redactions": wide_builder.trimming().redactions,
                },
            })),
            None,
            Some(disclosure),
            &gate.receipt(),
        );
    }

    // From here on the wide candidate set is committed to a request.
    progress.evaluated = Evaluated {
        eligible: eligible_count,
        wide: candidate_skills.len(),
        quill: ran_quill,
        wide_set_id: Some(candidate_set_id("wide", candidate_skills.iter())),
        requested_model: Some(effective.model().as_str().to_owned()),
        ..progress.evaluated.clone()
    };

    // The request identity binds the exact serialized request (context,
    // questions and options) and the endpoint it would be sent to.
    let endpoint = match effective.endpoint() {
        Some(ep) => EndpointConfig::from_override(ep).map_err(|_| {
            failure(
                ErrorKind::InvalidConfiguration,
                "The configured endpoint is invalid",
            )
        })?,
        None => EndpointConfig::production(),
    };
    let canonical_state = rendered_context.to_json_bytes().unwrap_or_default();
    let active_model = effective.model().as_str();
    // Even an edit hidden by the stage's disclosure cap gets a separate
    // fingerprint; no original-description response can represent this arm.
    let excerpt_strategy = progress.ranking_experiment.map_or_else(
        || {
            progress.description_overlays.as_ref().map_or_else(
                || "default".to_owned(),
                crate::experiments::DescriptionOverlays::fingerprint_strategy,
            )
        },
        |experiment| format!("evaluation:{}", experiment.version()),
    );
    let fingerprint = |stage: RequestStage,
                       candidates: &[CandidateDigest],
                       request: &[u8],
                       version: &str,
                       paired_wide: Option<&RequestFingerprint>|
     -> RequestFingerprint {
        compute_request_fingerprint(
            &cache_key,
            &cache_ns,
            &RequestFingerprintInput {
                stage,
                canonical_redacted_state: &canonical_state,
                candidates,
                questions_digest: *blake3::hash(request).as_bytes(),
                endpoint_url: endpoint.target_url().as_str(),
                model: active_model,
                prompt_version: version,
                adapter_version: "v1",
                privacy_policy_version: "v1",
                excerpt_strategy: &excerpt_strategy,
                paired_wide,
            },
        )
    };
    let wide_req_fp = fingerprint(
        RequestStage::Wide,
        &candidate_digests,
        wide_builder.bytes(),
        wide::WIDE_POLICY_VERSION,
        None,
    );

    // The wide fingerprint already binds the private session namespace, model,
    // endpoint and exact request. Replace only this request's response pair so
    // other still-fresh evaluations in the same session remain usable offline.
    let evaluation_slot = *wide_req_fp.as_bytes();

    // An exact cached pair is served without a send. A cached wide answer is
    // used only when it needs no rerank, or when the rerank answer for its
    // shortlist is cached too: under an unpinned model alias a cached wide
    // answer is never paired with a fresh rerank.
    let mut store = CacheSlot {
        store,
        lost: false,
        completed_lookup: false,
    };
    let lookup_pair = |store: &mut CacheSlot| -> Option<(Response, u64, Option<Response>)> {
        // Older binaries stored one pair in the session namespace. Read either
        // layout until those entries expire, always reading both stages from
        // the same SQLite snapshot. Unrelated session/lease writes cannot
        // invalidate the read between its wide and rerank answers.
        let (pair, age_ms) = [evaluation_slot, legacy_namespace]
            .into_iter()
            .find_map(|slot| {
                persistent::lookup_evaluation(
                    store,
                    invocation,
                    cx,
                    slot,
                    wide_req_fp,
                    active_model,
                )
            })?;
        let response = wide_builder
            .request()
            .decode_response(&pair.wide.response_bytes)
            .ok()?;
        let outcome = wide::evaluate(&wide_builder, &response, gate_threshold, sizes).ok()?;
        let mut rerank = None;
        if let WideDecision::Shortlist(list) = &outcome.decision {
            let ids: Vec<SkillId> = list.iter().map(|s| s.skill.binding.id.clone()).collect();
            let builder = rerank::build_with_variant(
                &roster,
                &ids,
                &rendered_context,
                active_model,
                wire_variant,
            )
            .ok()?;
            // Keyed to this wide answer, so only the rerank recorded with it
            // can complete the pair (sr-z1u0).
            let rerank_fp = fingerprint(
                RequestStage::Rerank,
                &shortlist_digests(list),
                builder.bytes(),
                rerank::RERANK_POLICY_VERSION,
                Some(&wide_req_fp),
            );
            let entry = pair.rerank?;
            if entry.request_fingerprint != rerank_fp
                || !entry
                    .evaluate_freshness(wall_clock_ms(), active_model, None)
                    .is_fresh()
            {
                return None;
            }
            let rerank_response = builder
                .request()
                .decode_response(&entry.response_bytes)
                .ok()?;
            // Fresh provider stages pass RetrySession's identity check. Cache
            // reuse must enforce the same rule; matching identifiers still do
            // not establish an immutable model pin.
            if response.requested_model != rerank_response.requested_model
                || response.returned_model != rerank_response.returned_model
            {
                return None;
            }
            rerank = Some(rerank_response);
        }
        Some((response, age_ms, rerank))
    };
    let mut cached = lookup_pair(&mut store);
    // A missing/refused store or failed database read cannot establish a miss.
    // Only a completed qualified lookup enters the cache-rate denominator.
    if store.completed_lookup {
        progress.evaluated.cache_status = crate::storage::ledger::CacheLookupStatus::Miss;
    }
    // Set only when another process leads this exact request and this run is
    // not taking over: then sending would duplicate its evaluation. A lease that
    // could not be read or acquired is no evidence of a leader, and the run
    // sends uncoordinated.
    let mut deferred_to_leader = false;
    // Single flight: on a miss, one process per exact request sends. Another
    // process with the same request waits for that lease and is then served
    // the pair it recorded; if the leader fails, the follower sends itself.
    // Leases need the persistent cache and persistent runtime state.
    // A cache-only consumer can use a completed evaluation immediately. On a
    // miss it has no provider work to share and must not wait for or own a lease.
    let send_admission = admit_provider_attempt(
        current_receipt.network_consent(),
        current_receipt.credential(),
    );
    if cached.is_none()
        && args.cursor.is_none()
        && send_admission.is_ok()
        && store.store.is_some()
        && matches!(gate.runtime_state(), StoreAccess::Enabled)
        && let Some(dir) = &args.cache_dir
    {
        let leases = dir.join(persistent::LEASES_FILE);
        let key = CoordinationKey::compute(&cache_key, &cache_ns, &wide_req_fp);
        let acquired = persistent::acquire(invocation, cx, clock, &leases, key).await;
        match coordinate_evaluation(invocation, cx, clock, &leases, key, acquired, || {
            lookup_pair(&mut store)
        })
        .await
        {
            CoordinatedEvaluation::Cached(pair) => cached = Some(pair),
            CoordinatedEvaluation::Leading(leader, pair) => {
                cached = pair;
                progress.lease = Some((leases, leader));
            }
            CoordinatedEvaluation::Uncoordinated => {}
            CoordinatedEvaluation::FollowerTimeout => deferred_to_leader = true,
        }
    }
    // Armed before any send. A run that fails after paying for an attempt unwinds
    // past every recording site, so what an unavailable event needs is captured
    // here, while the context that names it is still in scope.
    // The in-flight and failure paths share this optional recording state. Do
    // not even open an existing ledger when the user's effect policy disables it.
    if matches!(gate.ledger(), StoreAccess::Enabled) && progress.failed_recording.is_none() {
        progress.failed_recording = Some(FailureRecording::new(
            args.ledger_dir.as_deref(),
            &normalized_context,
            &record_identity,
            mode_channel,
        ));
    }
    // Written before the first send, so an invocation killed while waiting on the
    // provider is not simply absent from the ledger. `unavailable` and `generated`
    // are the truth at this moment: work has started, nothing has been decided, and
    // nothing has been delivered. A completing invocation updates both fields; one
    // that dies leaves this row behind as the only evidence that it ran and may have
    // incurred cost. A reader treats a `generated` row older than the invocation
    // deadline as died in flight, with unknown cost rather than none.
    // A journal is possible only once that row is durably in place, because every attempt
    // row references it. When the row did not land there is nothing to attach attempts to,
    // and the invocation proceeds with no durable per-attempt record rather than failing.
    let rerank_fingerprint_for_journal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let attempt_journal: Option<Arc<Mutex<dyn crate::jev::AttemptJournal + Send + '_>>> = progress
        .failed_recording
        .as_ref()
        .filter(|recording| record_inflight_ranking(invocation, cx, recording))
        .map(
            |recording| -> Arc<Mutex<dyn crate::jev::AttemptJournal + Send + '_>> {
                Arc::new(Mutex::new(LedgerAttemptJournal {
                    invocation,
                    cx: cx.clone(),
                    location: match recording.ledger_dir.as_deref() {
                        Some(dir) => crate::storage::LedgerLocation::Directory(dir.to_path_buf()),
                        None => crate::storage::LedgerLocation::Platform,
                    },
                    owner_event_id: recording.event_id.clone(),
                    invocation_token: clock.invocation_row_mark(),
                    entry_wall_clock_unix_ms: clock.entry_wall_clock_unix_ms(),
                    wide_fingerprint: wide_req_fp.to_hex(),
                    rerank_fingerprint: Arc::clone(&rerank_fingerprint_for_journal),
                }))
            },
        );

    // Build a partial explanation only on failure. Resuming a cursor
    // still requires the exact original evaluation. Superseded inputs cannot
    // establish a current exclusion.
    let explain_failure =
        |error: PipelineFailure, wide: Option<&WideOutcome<'_>>, evaluated: &mut Evaluated| {
            if (args.explain || args.why_not.is_some())
                && args.cursor.is_none()
                && error.1 != ErrorKind::Superseded.as_str()
            {
                evaluated.unavailable_trace = generate_trace(
                    &args,
                    &roster,
                    &trace_query_scope,
                    Some(&policy_view),
                    &retrieval_view,
                    wide,
                    gate_threshold,
                    None,
                    fits_threshold,
                    None,
                    None,
                    false,
                )
                .ok()
                .flatten();
            }
            error
        };

    let mut cached_rerank: Option<Response> = None;
    let wide_fresh = cached.is_none();
    let cached = cached.map(|(response, age_ms, rerank)| {
        progress.metrics.cache_hit = true;
        progress.evaluated.cache_status = crate::storage::ledger::CacheLookupStatus::Hit;
        progress.metrics.wide_hit = true;
        progress.metrics.cache_age_ms = Some(age_ms);
        cached_rerank = rerank;
        response
    });
    let wide_response = match cached {
        Some(response) => response,
        None => {
            if args.cursor.is_some() {
                return Err(failure(
                    ErrorKind::CacheMiss,
                    "Trace continuation requires exact cached evaluation evidence",
                ));
            }
            if deferred_to_leader {
                return Err(explain_failure(
                    failure(
                        ErrorKind::Timeout,
                        "Follower deadline reached while request was owned by active leader",
                    ),
                    None,
                    &mut progress.evaluated,
                ));
            }
            // Keep the original refusal for cache-only consumers. Eligible senders
            // also revalidate current policy after any wait and before using a client.
            send_admission.map_err(|refusal| {
                explain_failure(admission_refusal(refusal), None, &mut progress.evaluated)
            })?;
            authorize_send(
                clock,
                &config_files,
                &resolved_config,
                &current_receipt,
                &gate,
                RankingStage::Wide,
            )
            .map_err(|error| explain_failure(error, None, &mut progress.evaluated))?;
            let client: &dyn JevTransport = match transport {
                Some(transport) => transport,
                None => &*owned_client.insert(JevClient::new(endpoint.clone()).map_err(|e| {
                    failure(
                        ErrorKind::InvalidConfiguration,
                        format!("Client init failed: {e}"),
                    )
                })?),
            };
            let credential = match (resolved_config.credential(), client.origin()) {
                (Some(credential), Some(origin)) => Some(&*bound_credential.insert(
                    OriginScopedCredential::bind(credential.clone(), origin).map_err(|_| {
                        failure(ErrorKind::Authentication, "Credential origin mismatch")
                    })?,
                )),
                _ => None,
            };
            let active = session.insert({
                let opened = RetrySession::new(
                    client,
                    credential,
                    *clock,
                    AttemptBudget::default_invocation(),
                    "rank",
                )
                .map_err(|_| {
                    let kind = ErrorKind::BudgetState;
                    failure(kind, "The attempt allowance could not be opened")
                })?;
                // Attached here rather than passed to `new`, because a session is usable
                // without one: only a caller that wants crash evidence pays for it.
                match attempt_journal.as_ref() {
                    Some(journal) => opened.with_journal(Arc::clone(journal)),
                    None => opened,
                }
            });
            // An evaluation send bound to its disclosure preview goes out only
            // if its final wide request is byte-identical to what was previewed.
            // A preview that sent nothing binds too: no wide request may go.
            let unpreviewed = match progress.expected_wide_digest {
                None => false,
                Some(WidePreview::NoRequest | WidePreview::Roster(_)) => true,
                Some(WidePreview::Digest(expected)) => {
                    *blake3::hash(&wide_wire).as_bytes() != expected
                }
                Some(WidePreview::Bound { request, .. }) => {
                    request.is_none_or(|expected| *blake3::hash(&wide_wire).as_bytes() != expected)
                }
            };
            if unpreviewed {
                // Refused before any attempt: nothing was sent or charged.
                if let Some(evidence) = progress.stage_evidence.as_mut() {
                    evidence.preview_refused = true;
                }
                return Err(failure(
                    ErrorKind::Superseded,
                    "The request changed since its disclosure preview; not sent",
                ));
            }
            let stage = provider_stage(
                active,
                RankingStage::Wide,
                wide_builder.request(),
                &config_files,
                &resolved_config,
                &current_receipt,
                &gate,
                allowance_paths.as_ref(),
                &roster_source,
                &roster,
                progress.source_fence.as_ref(),
                progress.lease.as_ref(),
                &mut progress.metrics,
                invocation,
                cx,
                clock,
            )
            .await;
            // Before propagating: this attempt has settled either way, and a send
            // that failed is the one whose cost nothing else records.
            progress.stash_failed_attempts(session.as_ref(), &wide_req_fp, None, clock);
            stage.map_err(|error| explain_failure(error, None, &mut progress.evaluated))?
        }
    };

    // Evaluate Wide Response
    let wide_outcome = wide::evaluate(&wide_builder, &wide_response, gate_threshold, sizes)
        .map_err(|e| {
            explain_failure(
                failure(
                    ErrorKind::InvalidProviderResponse,
                    format!("Wide evaluation failed: {e:?}"),
                ),
                None,
                &mut progress.evaluated,
            )
        })?;
    if let Some(evidence) = progress.stage_evidence.as_mut() {
        evidence.wide = Some(WideEvidence {
            needs_skill: wide_outcome.needs_skill,
            none_probability: wide_outcome.none_probability,
            low_need: matches!(wide_outcome.decision, WideDecision::LowNeed),
            shortlist: match &wide_outcome.decision {
                WideDecision::Shortlist(list) => list
                    .iter()
                    .map(|s| (s.skill.binding.id.as_str().to_owned(), s.wide_probability))
                    .collect(),
                WideDecision::LowNeed => Vec::new(),
            },
            intrinsic_shortlist: wide_outcome
                .intrinsic_shortlist
                .iter()
                .map(|s| s.skill.binding.id.as_str().to_owned())
                .collect(),
        });
    }
    // A fresh wide answer is held and published together with the rerank it
    // leads to, or alone when it needs none (sr-ron8). A rerank failure then
    // caches no wide answer, which is the price of never mixing evaluations.
    let mut pending_wide = wide_fresh.then(|| {
        cache_entry(
            RequestStage::Wide,
            wide_req_fp,
            &wide_response,
            active_model,
        )
    });
    progress.evaluated.wide_returned = Some(wide_response.returned_model.clone());
    progress.evaluated.needs_skill = Some(wide_outcome.needs_skill);
    progress.evaluated.phase = dominant_phase(&wide_outcome.phase).map(str::to_owned);

    // A skill may declare several phases. Use their total distribution mass,
    // not the winning phase alone; repeated declarations cannot add votes.
    for skill in &candidate_skills {
        if let Some(input) = numeric_inputs.get_mut(&skill.binding.id) {
            input.phase_match = declared_phase_mass(&skill.record.phases, &wide_outcome.phase);
        }
    }

    if let Some(capture) = &mut progress.capture {
        if let Some(manifest) = &mut capture.manifest {
            manifest.stages_recorded.push("wide".to_string());
        }
        if let Some(frozen) = &mut capture.frozen_inputs {
            frozen.numeric_inputs = numeric_inputs.values().cloned().collect();
            if let Some(stage) = frozen.stages.iter_mut().find(|s| s.stage == "wide") {
                stage.record_response(&wide_response).map_err(|err| {
                    failure(err.kind(), format!("Response capture failed: {err}"))
                })?;
            }
        }
        if let Some(crate::jev::codec::Answer::Choice(which)) =
            wide_response.answers.get(wide::WHICH)
        {
            let choice_str = if which.choice() == wide::NONE_OPTION {
                "__none__".to_string()
            } else if let Ok(ResolvedOption::Skill(skill)) =
                wide_builder.options().resolve(which.choice())
            {
                skill.binding.id.as_str().to_string()
            } else {
                which.choice().to_string()
            };
            let mut distribution = Vec::new();
            for (opt_id, prob) in which.normalized_probabilities() {
                let mapped_id = if opt_id == wide::NONE_OPTION {
                    "__none__".to_string()
                } else if let Ok(ResolvedOption::Skill(skill)) =
                    wide_builder.options().resolve(&opt_id)
                {
                    skill.binding.id.as_str().to_string()
                } else {
                    continue;
                };
                distribution.push(ChoiceDistributionItem {
                    option_id: mapped_id,
                    probability: prob,
                });
            }
            distribution.sort_by(|a, b| a.option_id.cmp(&b.option_id));
            capture.recorded_responses.wide = Some(RecordedWideChoice {
                choice: choice_str,
                choices_probability: which.normalized_probability(which.choice()).unwrap_or(0.0),
                gate_score: Some(wide_outcome.needs_skill),
                distribution,
            });
        }
    }

    let low_need = matches!(wide_outcome.decision, WideDecision::LowNeed);
    // A complete-stage evaluation measures the same intrinsic shortlist even
    // when the production gate abstains. Ordinary ranking still stops below.
    let shortlisted = wide_outcome.intrinsic_shortlist.clone();
    let shortlisted_advisory: Vec<AdvisorySkill> = shortlisted.iter().map(|s| s.skill).collect();
    if let Some(frozen) = progress
        .capture
        .as_mut()
        .and_then(|c| c.frozen_inputs.as_mut())
    {
        let admitted = admit(&shortlisted_advisory, &excluded_refs, loaded_state);
        let eligible: BTreeSet<&SkillId> =
            admitted.admitted.iter().map(|s| &s.binding.id).collect();
        let shortlist: BTreeSet<&SkillId> =
            shortlisted_advisory.iter().map(|s| &s.binding.id).collect();
        for member in &mut frozen.visible_roster {
            if shortlist.iter().any(|id| id.as_str() == member.skill_id) {
                member.pre_fit_eligible = eligible.iter().any(|id| id.as_str() == member.skill_id);
            }
        }
    }

    let rerank_result = if !low_need || progress.complete_stages {
        let measurement_started = clock.now();
        let result = async {
            let shortlist_ids: Vec<SkillId> = shortlisted
                .iter()
                .map(|s| s.skill.binding.id.clone())
                .collect();

            // 12. Stage 2 (Rerank). The shortlist is committed to a request.
            progress.evaluated.shortlist = shortlisted.len();
            progress.evaluated.rerank_set_id = Some(candidate_set_id(
                "rerank",
                shortlisted.iter().map(|s| &s.skill),
            ));
            let passage_excerpts =
                if progress.ranking_experiment == Some(RankingExperiment::PassageExcerpts) {
                    let (excerpts, passages) = select_rerank_passages(
                        &roster,
                        &shortlist_ids,
                        QueryInput {
                            latest_request: normalized_context.current_request.text.as_str(),
                            active_task: task_anchor_text,
                            recent_errors: recent_errors.as_str(),
                        },
                        cx,
                        clock,
                    )
                    .await?;
                    if let Some(evidence) = progress.stage_evidence.as_mut() {
                        evidence.passages = passages;
                    }
                    excerpts
                } else {
                    BTreeMap::new()
                };
            let rerank_builder = rerank::build_with_excerpts(
                &roster,
                &shortlist_ids,
                &rendered_context,
                effective.model().as_str(),
                wire_variant,
                &passage_excerpts,
            )
            .map_err(|e| failure(e.kind(), format!("Rerank build failed: {e:?}")))?;
            progress.evaluated.quality.history_windowed |=
                rerank_builder.trimming().dropped_messages > 0;
            progress.evaluated.rerank_trimming = Some(rerank_builder.trimming());
            if let Some(evidence) = progress.stage_evidence.as_mut() {
                for passage in &mut evidence.passages {
                    passage.rerank_body_cap = Some(rerank_builder.trimming().body_cap);
                    passage.selected_passage_included =
                        passage.rerank_body_cap.is_some_and(|cap| cap > 0)
                            && passage.selection_mode == "quill-heading-passage";
                }
            }

            if let Some(frozen) = progress
                .capture
                .as_mut()
                .and_then(|c| c.frozen_inputs.as_mut())
            {
                frozen.stages.push(
                    FrozenStage::capture(
                        "rerank",
                        rerank_builder.request(),
                        rerank_builder.options(),
                        &frozen.provider,
                    )
                    .map_err(|err| failure(err.kind(), format!("Rerank capture failed: {err}")))?,
                );
            }

            // A cached wide answer arrives with its cached rerank answer. Otherwise
            // rerank pairs with the wide answer this session produced; a wide answer
            // from elsewhere is never paired with a fresh rerank.
            let rerank_fresh = cached_rerank.is_none();
            // Computed before the send rather than after it: an attempt row names the
            // request it served, and a rerank send that fails still made an attempt.
            let rerank_fp = rerank_fresh.then(|| {
                fingerprint(
                    RequestStage::Rerank,
                    &shortlist_digests(&shortlisted),
                    rerank_builder.bytes(),
                    rerank::RERANK_POLICY_VERSION,
                    Some(&wide_req_fp),
                )
            });
            let rerank_req_fp: Option<String> = rerank_fp.map(|fp| fp.to_hex());
            // Published before any rerank attempt can be admitted, so a rerank attempt's durable
            // row names the request it was made for rather than going unrecorded.
            if let Some(fingerprint) = rerank_req_fp.as_ref()
                && let Ok(mut held) = rerank_fingerprint_for_journal.lock()
            {
                *held = Some(fingerprint.clone());
            }
            let rerank_response = match cached_rerank.take() {
                Some(response) => {
                    progress.metrics.rerank_hit = true;
                    response
                }
                None => {
                    if args.cursor.is_some() {
                        return Err(failure(
                            ErrorKind::CacheMiss,
                            "Trace continuation requires exact cached evaluation evidence",
                        ));
                    }
                    let Some(active) = session.as_mut() else {
                        return Err(failure(
                            ErrorKind::CacheMiss,
                            "A cached wide answer cannot be paired with a fresh rerank",
                        ));
                    };
                    let stage = provider_stage(
                        active,
                        RankingStage::Rerank,
                        rerank_builder.request(),
                        &config_files,
                        &resolved_config,
                        &current_receipt,
                        &gate,
                        allowance_paths.as_ref(),
                        &roster_source,
                        &roster,
                        progress.source_fence.as_ref(),
                        progress.lease.as_ref(),
                        &mut progress.metrics,
                        invocation,
                        cx,
                        clock,
                    )
                    .await;
                    progress.stash_failed_attempts(
                        session.as_ref(),
                        &wide_req_fp,
                        rerank_req_fp.as_deref(),
                        clock,
                    );
                    stage.map_err(|error| {
                        explain_failure(error, Some(&wide_outcome), &mut progress.evaluated)
                    })?
                }
            };

            let rerank_outcome =
                rerank::evaluate(&rerank_builder, &rerank_response).map_err(|e| {
                    explain_failure(
                        failure(
                            ErrorKind::InvalidProviderResponse,
                            format!("Rerank evaluation failed: {e:?}"),
                        ),
                        Some(&wide_outcome),
                        &mut progress.evaluated,
                    )
                })?;
            if let Some(evidence) = progress.stage_evidence.as_mut() {
                evidence.rerank = Some(RerankEvidence {
                    none_probability: rerank_outcome.none_probability,
                    candidates: rerank_outcome
                        .candidates
                        .iter()
                        .map(|(skill, estimate)| {
                            (
                                skill.binding.id.as_str().to_owned(),
                                estimate.rerank,
                                estimate.fit,
                            )
                        })
                        .collect(),
                });
            }

            if let Some(rerank_fp) = rerank_fp {
                let rerank_entry = cache_entry(
                    RequestStage::Rerank,
                    rerank_fp,
                    &rerank_response,
                    active_model,
                );
                match pending_wide.take() {
                    Some(wide) => publish_evaluation(
                        &mut store,
                        invocation,
                        cx,
                        evaluation_slot,
                        wide,
                        Some(rerank_entry),
                        progress,
                    )?,
                    // Not reached while the cache serves only complete pairs; kept so
                    // a fresh rerank is never silently dropped.
                    None => {
                        if !persistent::record(
                            &mut store,
                            invocation,
                            cx,
                            evaluation_slot,
                            rerank_entry,
                            progress.lease.as_ref(),
                        )? {
                            progress.cache_recording_failures += 1;
                        }
                    }
                }
            }
            progress.evaluated.rerank_returned = Some(rerank_response.returned_model.clone());
            progress.evaluated.choice_confidence = Some(rerank_outcome.choice_confidence);
            progress.evaluated.none_probability = Some(rerank_outcome.none_probability);

            if let Some(capture) = &mut progress.capture {
                if let Some(manifest) = &mut capture.manifest {
                    manifest.stages_recorded.push("rerank".to_string());
                }
                if let Some(frozen) = &mut capture.frozen_inputs
                    && let Some(stage) = frozen.stages.iter_mut().find(|s| s.stage == "rerank")
                {
                    stage.record_response(&rerank_response).map_err(|err| {
                        failure(err.kind(), format!("Response capture failed: {err}"))
                    })?;
                }
                if let Some(crate::jev::codec::Answer::Choice(choice)) =
                    rerank_response.answers.get(rerank::RERANK)
                {
                    let choice_str = if choice.choice() == wide::NONE_OPTION {
                        "__none__".to_string()
                    } else if let Ok(ResolvedOption::Skill(skill)) =
                        rerank_builder.options().resolve(choice.choice())
                    {
                        skill.binding.id.as_str().to_string()
                    } else {
                        choice.choice().to_string()
                    };
                    let mut distribution = Vec::new();
                    for (opt_id, prob) in choice.normalized_probabilities() {
                        let mapped_id = if opt_id == wide::NONE_OPTION {
                            "__none__".to_string()
                        } else if let Ok(ResolvedOption::Skill(skill)) =
                            rerank_builder.options().resolve(&opt_id)
                        {
                            skill.binding.id.as_str().to_string()
                        } else {
                            continue;
                        };
                        distribution.push(ChoiceDistributionItem {
                            option_id: mapped_id,
                            probability: prob,
                        });
                    }
                    distribution.sort_by(|a, b| a.option_id.cmp(&b.option_id));
                    let fits = rerank_outcome
                        .candidates
                        .iter()
                        .map(|(skill, estimate)| CandidateFitItem {
                            skill_id: skill.binding.id.as_str().to_string(),
                            fit: estimate.fit,
                        })
                        .collect();
                    capture.recorded_responses.rerank = Some(RecordedRerankChoice {
                        choice: choice_str,
                        choices_probability: choice
                            .normalized_probability(choice.choice())
                            .unwrap_or(0.0),
                        stated_confidence: Some(choice.confidence()),
                        fits,
                        distribution,
                    });
                }
            }
            Ok::<_, PipelineFailure>((
                rerank_builder,
                rerank_response,
                rerank_outcome,
                rerank_req_fp,
            ))
        }
        .await;
        if low_need && let Some(evidence) = progress.stage_evidence.as_mut() {
            evidence.measurement_elapsed_ms = clock
                .now()
                .as_millis()
                .saturating_sub(measurement_started.as_millis());
            if let Err(error) = &result {
                evidence.measurement_error = Some(error.1.to_owned());
            }
        }
        Some(result)
    } else {
        None
    };

    if low_need {
        if let Some(wide) = pending_wide.take() {
            publish_evaluation(
                &mut store,
                invocation,
                cx,
                evaluation_slot,
                wide,
                None,
                progress,
            )?;
        }
        progress.pending_ledger = prepare_ledger_record(
            &gate,
            args.ledger_dir.as_deref(),
            &roster,
            Some(&historical_eligibility),
            &normalized_context,
            &record_identity,
            crate::storage::DecisionKind::Abstain,
            "low-need",
            mode_channel,
            clock.now().as_millis(),
            &progress.metrics,
            &[],
            attempt_evidence(session.as_ref(), &wide_req_fp, None, clock).as_ref(),
        );
        let mut doc = build_abstain_document(
            "low-need",
            &normalized_context,
            &record_identity,
            &roster,
            clock.now().as_millis(),
            None,
            &Evaluated {
                metrics: progress.metrics.clone(),
                ..progress.evaluated.clone()
            },
        );
        if let Some(trace_val) = generate_trace(
            &args,
            &roster,
            &trace_query_scope,
            Some(&policy_view),
            &retrieval_view,
            Some(&wide_outcome),
            gate_threshold,
            None,
            fits_threshold,
            None,
            None,
            false,
        )? {
            doc = doc.with_trace(trace_val).map_err(|e| {
                failure(
                    ErrorKind::OutputLimit,
                    format!("Trace contract error: {e:?}"),
                )
            })?;
        }
        validate_advisory_publication(
            &roster_source,
            &dependencies,
            &config_files,
            &resolved_config,
            &current_receipt,
            &snooze_check,
            cx,
            clock,
        )
        .await?;
        return Ok(doc);
    }

    let (rerank_builder, rerank_response, rerank_outcome, rerank_req_fp) = rerank_result
        .ok_or_else(|| {
            failure(
                ErrorKind::InvalidProviderResponse,
                "Required rerank was not measured",
            )
        })??;

    // 13. Local Eligibility & Fit Filtering after Rerank
    let raw_estimates = rerank_outcome.estimates();

    let evaluation = after_rerank(
        &shortlisted_advisory,
        &raw_estimates,
        rerank_outcome.none_probability,
        fits_threshold,
        &excluded_refs,
        loaded_state,
    );

    // Retain the estimates that led to abstention as well as recommendation.
    // In particular, a low-fit decision needs its real Fits values; recording
    // only returned skills would erase the evidence coverage analysis needs.
    let wide_raw = raw_skill_probabilities(
        wide_response.answers.get(wide::WHICH),
        wide_builder.options(),
    );
    let rerank_raw = raw_skill_probabilities(
        rerank_response.answers.get(rerank::RERANK),
        rerank_builder.options(),
    );
    let mut ranking_candidates = Vec::new();
    for s in &shortlisted {
        ranking_candidates.push(crate::storage::NewRankingCandidate {
            event_id: record_identity.event_id.clone(),
            stage: crate::storage::CandidateStage::Wide,
            skill_id: s.skill.binding.id.as_str().to_string(),
            skill_version: s.skill.record.source_content.as_str().to_string(),
            raw_probability: wide_raw.get(&s.skill.binding.id).copied(),
            normalized_probability: Some(s.wide_probability),
            fit_score: None,
            rank_score: None,
            rank_position: None,
            excluded: false,
            exclusion_reason: None,
        });
    }
    for (skill, estimate) in &rerank_outcome.candidates {
        let exclusion = evaluation
            .removed
            .iter()
            .find(|(id, _)| *id == skill.binding.id)
            .map(|(_, reason)| *reason);
        ranking_candidates.push(crate::storage::NewRankingCandidate {
            event_id: record_identity.event_id.clone(),
            stage: crate::storage::CandidateStage::Rerank,
            skill_id: skill.binding.id.as_str().to_string(),
            skill_version: skill.record.source_content.as_str().to_string(),
            raw_probability: rerank_raw.get(&skill.binding.id).copied(),
            normalized_probability: Some(estimate.rerank),
            fit_score: Some(estimate.fit),
            rank_score: None,
            rank_position: None,
            excluded: exclusion.is_some(),
            exclusion_reason: exclusion.map(|reason| reason.as_str().to_string()),
        });
    }

    if let Some(verdict) = evaluation.verdict {
        match verdict {
            Verdict::Abstain(reason) => {
                progress.pending_ledger = prepare_ledger_record(
                    &gate,
                    args.ledger_dir.as_deref(),
                    &roster,
                    Some(&historical_eligibility),
                    &normalized_context,
                    &record_identity,
                    crate::storage::DecisionKind::Abstain,
                    reason.as_str(),
                    mode_channel,
                    clock.now().as_millis(),
                    &progress.metrics,
                    &ranking_candidates,
                    attempt_evidence(
                        session.as_ref(),
                        &wide_req_fp,
                        rerank_req_fp.as_deref(),
                        clock,
                    )
                    .as_ref(),
                );
                let mut doc = build_abstain_document(
                    reason.as_str(),
                    &normalized_context,
                    &record_identity,
                    &roster,
                    clock.now().as_millis(),
                    None,
                    &Evaluated {
                        metrics: progress.metrics.clone(),
                        ..progress.evaluated.clone()
                    },
                );
                if let Some(trace_val) = generate_trace(
                    &args,
                    &roster,
                    &trace_query_scope,
                    Some(&policy_view),
                    &retrieval_view,
                    Some(&wide_outcome),
                    gate_threshold,
                    Some(&rerank_outcome),
                    fits_threshold,
                    Some(&evaluation),
                    None,
                    false,
                )? {
                    doc = doc.with_trace(trace_val).map_err(|e| {
                        failure(
                            ErrorKind::OutputLimit,
                            format!("Trace contract error: {e:?}"),
                        )
                    })?;
                }
                validate_advisory_publication(
                    &roster_source,
                    &dependencies,
                    &config_files,
                    &resolved_config,
                    &current_receipt,
                    &snooze_check,
                    cx,
                    clock,
                )
                .await?;
                return Ok(doc);
            }
            Verdict::Unavailable(reason) => {
                progress.pending_ledger = prepare_ledger_record(
                    &gate,
                    args.ledger_dir.as_deref(),
                    &roster,
                    Some(&historical_eligibility),
                    &normalized_context,
                    &record_identity,
                    crate::storage::DecisionKind::Unavailable,
                    reason.as_str(),
                    mode_channel,
                    clock.now().as_millis(),
                    &progress.metrics,
                    &ranking_candidates,
                    attempt_evidence(
                        session.as_ref(),
                        &wide_req_fp,
                        rerank_req_fp.as_deref(),
                        clock,
                    )
                    .as_ref(),
                );
                let doc = OutputDocument::failure_with_details(
                    reason.kind(),
                    &format!("Candidate unavailable after rerank: {}", reason.as_str()),
                    "Check candidate eligibility after rerank.",
                    false,
                );
                return Ok(doc);
            }
        }
    }

    // 14. Scoring of surviving eligible candidates
    let scoring_inputs: Vec<ScoringInput> = evaluation
        .eligible
        .iter()
        .map(|el| {
            let mut inp = ScoringInput::from_eligible(el);
            let numeric = &numeric_inputs[&el.skill.binding.id];
            inp.prior_delta = numeric.prior_delta;
            inp.phase_match = numeric.phase_match;
            inp
        })
        .collect();

    let weights = Weights::new(effective.w_fit(), effective.w_prior(), effective.w_phase())
        .map_err(|_| {
            failure(
                ErrorKind::InvalidConfiguration,
                "Ranking weights are out of bounds",
            )
        })?;
    let scored_ranking = rank(&scoring_inputs, weights, top).map_err(|e| {
        failure(
            ErrorKind::InvalidProviderResponse,
            format!("Scoring failed: {e:?}"),
        )
    })?;

    // Attach final scores only where local scoring actually returned a skill.
    // All other validated candidate estimates remain available without claiming
    // that those candidates were recommended or given a final rank.
    for (i, scored) in scored_ranking.returned.iter().enumerate() {
        let el = &evaluation.eligible[scored.index];
        if let Some(candidate) = ranking_candidates.iter_mut().find(|candidate| {
            candidate.stage == crate::storage::CandidateStage::Rerank
                && candidate.skill_id == el.skill.binding.id.as_str()
        }) {
            candidate.rank_score = Some(scored.rank_score);
            candidate.rank_position = Some((i + 1) as u32);
        }
    }

    progress.pending_ledger = prepare_ledger_record(
        &gate,
        args.ledger_dir.as_deref(),
        &roster,
        Some(&historical_eligibility),
        &normalized_context,
        &record_identity,
        crate::storage::DecisionKind::Ranked,
        "eligible-candidates",
        mode_channel,
        clock.now().as_millis(),
        &progress.metrics,
        &ranking_candidates,
        attempt_evidence(
            session.as_ref(),
            &wide_req_fp,
            rerank_req_fp.as_deref(),
            clock,
        )
        .as_ref(),
    );

    let mut doc = build_ranked_document(
        &evaluation.eligible,
        &scored_ranking,
        &shortlisted,
        &wide_outcome,
        &rerank_outcome,
        &normalized_context,
        &record_identity,
        &roster,
        &Evaluated {
            metrics: progress.metrics.clone(),
            ..progress.evaluated.clone()
        },
        clock.now().as_millis(),
    )?;

    if let Some(trace_val) = generate_trace(
        &args,
        &roster,
        &trace_query_scope,
        Some(&policy_view),
        &retrieval_view,
        Some(&wide_outcome),
        gate_threshold,
        Some(&rerank_outcome),
        fits_threshold,
        Some(&evaluation),
        Some(&scored_ranking),
        true,
    )? {
        doc = doc.with_trace(trace_val).map_err(|e| {
            failure(
                ErrorKind::OutputLimit,
                format!("Trace contract error: {e:?}"),
            )
        })?;
    }

    validate_advisory_publication(
        &roster_source,
        &dependencies,
        &config_files,
        &resolved_config,
        &current_receipt,
        &snooze_check,
        cx,
        clock,
    )
    .await?;
    // A calibration apply/rollback can replace the active prior file while
    // Jev runs or the final roster revalidation awaits, without changing the
    // scalar weights. Check after that await so superseded learning evidence
    // cannot pass publication or be silently replaced in the computed result.
    let current_priors = load_active_priors_for_pipeline(
        &gate,
        args.ledger_dir.as_deref(),
        effective.w_prior(),
        prior_cutoff_unix_ms,
        cx,
        clock,
    )
    .await
    .map_err(|error| match error {
        ActivePriorError::Evidence(_) => failure(
            ErrorKind::Superseded,
            "The active prior snapshot became unavailable before publication",
        ),
        error => error.into_failure(),
    })?;
    if active_priors != current_priors {
        return Err(failure(
            ErrorKind::Superseded,
            "The active prior snapshot changed before publication",
        ));
    }
    // The final evidence read and comparison share the invocation deadline.
    admit_publication(clock.deadline(), clock.now(), clock.now()).map_err(|error| {
        failure(
            ErrorKind::Timeout,
            format!("Runtime suppressed late result: {error}"),
        )
    })?;
    Ok(doc)
}

/// Revalidate every advisory outcome, including a negative recommendation.
/// Cache reuse never bypasses this boundary: its responses still feed the same
/// evaluation paths. Run after rendering so trace work shares the deadline too.
/// The snooze controls a decision used, rechecked at publication.
struct SnoozeCheck<'a> {
    scope: Option<&'a crate::snooze::SnoozeScope>,
    used: &'a crate::snooze::ScopeControls,
}

/// This context's snooze scope, as the ledger records its events. A context
/// without a session identity has none, so no snooze can apply to it.
fn current_snooze_scope(
    context: &NormalizedContext,
    record_identity: &RankingRecordIdentity,
) -> Option<crate::snooze::SnoozeScope> {
    context.session_id.as_ref()?;
    crate::snooze::SnoozeScope::from_event(
        "current",
        &record_identity.workspace_root,
        &record_identity.session_id,
        context.branch_id.as_ref().map_or("main", |b| b.as_str()),
    )
    .ok()
}

#[allow(clippy::too_many_arguments)]
async fn validate_advisory_publication(
    source: &roster::Source<'_>,
    dependencies: &crate::roster::revalidation::Dependencies,
    config_files: &ConfigFiles,
    config: &ResolvedConfig,
    receipt: &PolicyReceipt,
    snoozes: &SnoozeCheck<'_>,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<(), PipelineFailure> {
    source.validate_concurrent(dependencies, cx, clock).await?;
    // A snooze applied while this ranking ran withholds it: advice computed
    // without that mute is stale. An expiry only relaxes the controls, and a
    // decision made under the stricter ones stays publishable.
    if let Some(scope) = snoozes.scope {
        let current = config_files
            .snoozes(clock)?
            .controls(scope, crate::snooze::wall_clock_ms());
        if (current.all && !snoozes.used.all) || !current.skills.is_subset(&snoozes.used.skills) {
            return Err(failure(
                ErrorKind::Superseded,
                "An advisory snooze was applied before publication",
            ));
        }
    }
    let (_, revalidation) = config_files.refresh(
        clock,
        config,
        receipt,
        PolicyBoundary::CliPublication(PublicationKind::Advisory),
    )?;
    match revalidation {
        Revalidation::Superseded(fields) => {
            return Err(failure(
                ErrorKind::Superseded,
                format!("Policy superseded before publication: {fields:?}"),
            ));
        }
        Revalidation::InvalidConfiguration => {
            return Err(failure(
                ErrorKind::InvalidConfiguration,
                "Configuration became invalid before publication",
            ));
        }
        _ => {}
    }
    admit_publication(clock.deadline(), clock.now(), clock.now()).map_err(|error| {
        failure(
            ErrorKind::Timeout,
            format!("Runtime suppressed late result: {error}"),
        )
    })?;
    Ok(())
}

/// Roster coverage gaps as bounded warnings: records excluded while resolving
/// discovered files, and sources that could not be fully observed, by stable
/// code and count. A normally absent optional root is not a gap. Paths and
/// skill text never appear.
fn roster_warnings(roster: &ResolvedRoster, source: Option<&Value>) -> (Vec<Value>, usize) {
    let mut records: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (_, error) in roster.diagnostics() {
        *records
            .entry(crate::roster::evidence::record_code(*error))
            .or_insert(0) += 1;
    }
    let mut sources: BTreeMap<&'static str, usize> = BTreeMap::new();
    for diagnostic in roster.source_diagnostics() {
        let code = crate::roster::evidence::source_code(diagnostic);
        if code != "root-missing" {
            *sources.entry(code).or_insert(0) += 1;
        }
    }
    let provisional = roster
        .skills()
        .iter()
        .flat_map(|skill| skill.bindings())
        .filter(|binding| visibility_label(&binding.visibility) == "unverified")
        .count();
    let caveat = (provisional > 0).then(|| {
        json!({
            "kind": "unverified-visibility",
            "count": provisional,
            "message": "Skill loading and name precedence are not conformance-verified; confirm a suggested skill loads before relying on it",
        })
    });
    // The session-selection disclosure and the provisional precedence caveat
    // come first so neither is truncated.
    let mut warnings: Vec<Value> = source
        .cloned()
        .into_iter()
        .chain(caveat)
        .chain(records.into_iter().map(|(code, count)| {
            json!({
                "kind": code,
                "count": count,
                "message": "Skill records were excluded while resolving the roster",
            })
        }))
        .chain(sources.into_iter().map(|(code, count)| {
            json!({
                "kind": code,
                "count": count,
                "message": "A skill source was not fully observed",
            })
        }))
        .collect();
    let omitted = warnings
        .len()
        .saturating_sub(crate::output::MAX_WARNING_DETAILS);
    warnings.truncate(crate::output::MAX_WARNING_DETAILS);
    (warnings, omitted)
}

/// A typed input failure whose exit comes from its public error kind.
/// One previewed provider request: the exact serialized bytes as text.
fn preview_stage(stage: &str, request: &[u8], candidates: usize) -> Result<Value, PipelineFailure> {
    let text = std::str::from_utf8(request).map_err(|_| {
        let kind = ErrorKind::OutputLimit;
        failure(kind, "The request is not valid UTF-8")
    })?;
    Ok(json!({
        "stage": stage,
        "request_bytes": request.len(),
        "request": text,
        "candidates": candidates,
    }))
}

/// The non-actionable dry-run artifact. Exactly one of `provider_request` and
/// `local_decision` is present; nothing was sent, published or stored.
fn preview_document(
    provider_request: Option<Value>,
    local_decision: Option<Value>,
    disclosure: Option<Value>,
    effects: &crate::effects::EffectReceipt,
) -> Result<OutputDocument, PipelineFailure> {
    OutputDocument::from_value(json!({
        "schema_version": SCHEMA_VERSION,
        "kind": "preview",
        "actionable": false,
        "stateless": true,
        "effects": effects,
        "provider_request": provider_request,
        "local_decision": local_decision,
        "disclosure": disclosure,
    }))
    .map_err(|_| {
        let kind = ErrorKind::OutputLimit;
        failure(kind, "The preview exceeds the output contract")
    })
}

/// Wall-clock milliseconds for cache receipt and freshness. A clock before the
/// epoch reads as zero, which no stored entry can be fresh against.
fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Retained case prose uses the same bounded redaction as provider fields.
/// Failure reveals neither the original field nor matched secret text.
fn capture_prose(text: &str) -> Result<String, PipelineFailure> {
    Redactor::default()
        .redact_field(text)
        .map(|field| field.into_string())
        .map_err(|_| {
            failure(
                ErrorKind::UnsupportedInput,
                "Case prose could not be safely redacted",
            )
        })
}

fn shortlist_digests(shortlisted: &[wide::Shortlisted<'_>]) -> Vec<CandidateDigest> {
    shortlisted
        .iter()
        .map(|s| CandidateDigest {
            skill_id: s.skill.binding.id.clone(),
            content_hash: s.skill.record.source_content.clone(),
            excerpt_hash: None,
        })
        .collect()
}

/// A validated response as it is cached: received now, for at most the
/// ten-minute TTL, under the requested model alias it answered.
fn cache_entry(
    stage: RequestStage,
    fingerprint: RequestFingerprint,
    response: &Response,
    model: &str,
) -> CachedResponseEntry {
    CachedResponseEntry {
        stage,
        request_fingerprint: fingerprint,
        response_bytes: response.to_wire_bytes(),
        received_at_unix_ms: wall_clock_ms(),
        ttl_seconds: DEFAULT_CACHE_TTL_SECS,
        model: model.to_owned(),
        model_revision: None,
        original_usage: response.usage,
        attempt_id: None,
    }
}

/// Each skill's probability as the provider returned it in one Choice answer,
/// before renormalization. Option IDs resolve only through the request's own
/// option map.
fn raw_skill_probabilities(
    answer: Option<&crate::jev::codec::Answer>,
    options: &crate::roster::resolution::OptionMap<'_>,
) -> BTreeMap<SkillId, f64> {
    let Some(crate::jev::codec::Answer::Choice(choice)) = answer else {
        return BTreeMap::new();
    };
    choice
        .raw_probabilities()
        .iter()
        .filter_map(|(option, &probability)| match options.resolve(option) {
            Ok(ResolvedOption::Skill(skill)) => Some((skill.binding.id.clone(), probability)),
            _ => None,
        })
        .collect()
}

enum ActivePriorError {
    Evidence(priors::LoadError),
    Runtime(crate::runtime::RuntimeError),
}

impl ActivePriorError {
    fn into_failure(self) -> PipelineFailure {
        match self {
            Self::Evidence(error) => failure(
                ErrorKind::StorageFailure,
                format!(
                    "{}; restore the calibrated snapshot or explicitly disable ranking.w_prior before learned scoring",
                    error.description()
                ),
            ),
            Self::Runtime(error) => {
                let kind = match error {
                    crate::runtime::RuntimeError::Cancelled
                    | crate::runtime::RuntimeError::Deadline(_)
                    | crate::runtime::RuntimeError::LateResultSuppressed => ErrorKind::Timeout,
                    _ => ErrorKind::StorageFailure,
                };
                failure(
                    kind,
                    "The active prior snapshot could not be read within the invocation work budget",
                )
            }
        }
    }
}

async fn load_active_priors_for_pipeline(
    gate: &EffectGate,
    ledger_dir: Option<&Path>,
    w_prior: f64,
    cutoff_unix_ms: u64,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<Option<priors::LoadedPriors>, ActivePriorError> {
    if w_prior <= 0.0 || matches!(gate.ledger(), crate::privacy::StoreAccess::Disabled(_)) {
        return Ok(None);
    }
    let dir = match ledger_dir {
        Some(d) => d.to_path_buf(),
        None => crate::storage::default_ledger_directory()
            .map_err(|_| ActivePriorError::Evidence(priors::LoadError::Unavailable))?,
    };
    crate::blocking::run_blocking_leaf_async(
        *clock,
        cx,
        BlockingLeafKind::Filesystem,
        false,
        move || priors::load(&dir, cutoff_unix_ms),
    )
    .await
    .map_err(ActivePriorError::Runtime)?
    .value
    .map(Some)
    .map_err(ActivePriorError::Evidence)
}

/// A local admission outcome does not use learned scores. Its optional replay
/// still needs to disclose why it lacks the active learned baseline.
fn with_prior_capture_warning(
    doc: OutputDocument,
    warning: priors::LoadError,
) -> Result<OutputDocument, PipelineFailure> {
    let mut value = doc.as_value().clone();
    let warnings = value
        .get_mut("warnings")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| failure(ErrorKind::OutputLimit, "Missing learning warning field"))?;
    if warnings.len() < crate::output::MAX_WARNING_DETAILS {
        warnings.push(json!({
            "kind":warning.warning_kind(), "count":1,
            "message":format!(
                "{}; this local decision did not use priors and its replay cannot establish a learned baseline",
                warning.description()
            )
        }));
    } else {
        value["warnings_omitted"] = json!(
            value["warnings_omitted"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1)
        );
    }
    OutputDocument::from_value(value)
        .map_err(|_| failure(ErrorKind::OutputLimit, "Invalid learning evidence warning"))
}

/// Claude's exact wrapper for a background task's completion message, as
/// every live delivery measured it: `<task-notification>` then a `<task-id>`
/// element, closing with `</task-notification>`.
fn is_task_notification_envelope(prompt: &str) -> bool {
    let prompt = prompt.trim();
    prompt
        .strip_prefix("<task-notification>")
        .is_some_and(|rest| rest.trim_start().starts_with("<task-id>"))
        && prompt.ends_with("</task-notification>")
}

/// The run's response-cache store. A store operation consumes the store, and a
/// failed one does not return it, so the slot remembers the loss. Later
/// recordings are then reported as skipped rather than as written.
/// Publish a complete evaluation through the run's cache slot. A skipped
/// publication is counted, and a lease completed inside the publishing
/// transaction is dropped from `progress`, so the final release does not
/// complete it again.
fn publish_evaluation(
    store: &mut CacheSlot,
    invocation: &ProcessInvocation,
    cx: &Cx,
    namespace: [u8; 32],
    wide: crate::cache::CachedResponseEntry,
    rerank: Option<crate::cache::CachedResponseEntry>,
    progress: &mut Progress,
) -> Result<(), PipelineFailure> {
    let (recorded, lease_completed) = persistent::publish(
        store,
        invocation,
        cx,
        namespace,
        wide,
        rerank,
        progress.lease.as_ref(),
    )?;
    if !recorded {
        progress.cache_recording_failures += 1;
    }
    if lease_completed {
        progress.lease = None;
    }
    Ok(())
}

struct CacheSlot {
    store: Option<persistent::Store>,
    lost: bool,
    /// At least one read completed against the qualified store, including a
    /// missing/expired entry. A refused or failed read supplies no cache fact.
    completed_lookup: bool,
}

/// The persistent exact response cache. Linux and macOS use the qualified store;
/// elsewhere every run keys fingerprints with fresh randomness and caches
/// nothing. Store failures never fail ranking: the store is dropped and the
/// run continues uncached.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod persistent {
    use super::{EffectGate, ProcessInvocation, wall_clock_ms};
    use crate::cache::{
        CacheKey, CachedEvaluation, CachedResponseEntry, CoordinationKey, FreshnessStatus,
        LeaderContext, LeaseAcquisition, PublishOutcome, RequestFingerprint,
    };
    use crate::runtime::EntryClock;
    use crate::storage::{CacheAccess, CacheLocation, CacheOpen, CacheStore, StoreError};
    use asupersync::Cx;
    use std::path::Path;
    use std::time::Duration;

    /// Leases and validated response rows share the qualified cache database.
    pub(super) const LEASES_FILE: &str = crate::storage::CACHE_FILE;

    fn coordinator(invocation: &ProcessInvocation, cx: &Cx, path: &Path) -> Option<CacheStore> {
        open_coordinator(invocation, cx, path).ok().flatten()
    }

    /// The lease store, `Ok(None)` when there is none to use, or the error
    /// that opening it met, so callers can tell busy from permanent.
    fn open_coordinator(
        invocation: &ProcessInvocation,
        cx: &Cx,
        path: &Path,
    ) -> Result<Option<CacheStore>, crate::storage::StoreError> {
        let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
            return Ok(None);
        };
        if name != crate::storage::CACHE_FILE {
            return Ok(None);
        }
        match crate::storage::open_cache(
            invocation,
            cx,
            CacheAccess::ExistingOnly,
            CacheLocation::Directory(parent.to_owned()),
        )? {
            CacheOpen::Ready(store) => Ok(Some(*store)),
            CacheOpen::Disabled | CacheOpen::Missing => Ok(None),
        }
    }

    /// Acquire the lease, retrying briefly: two processes opening the lease
    /// store at once can meet SQLite busy beyond its 25 ms wait. Without a
    /// lease the run sends uncoordinated, a duplicate evaluation, so keep
    /// trying for a bounded time rather than a fixed count, which a loaded
    /// host exhausts in a few busy waits (sr-azlc). Stop on cancellation or
    /// once less than a second of budget remains for the run's own work.
    pub(super) async fn acquire(
        invocation: &ProcessInvocation,
        cx: &Cx,
        clock: &EntryClock,
        path: &Path,
        key: CoordinationKey,
    ) -> Option<LeaseAcquisition> {
        let started = clock.now().as_millis();
        loop {
            match try_acquire(invocation, cx, path, key) {
                Ok(acquisition) => return Some(acquisition),
                // A missing, full, corrupt or unsupported store will not heal
                // within this run: send uncoordinated at once.
                Err(error) if error != crate::storage::StoreError::Busy => return None,
                Err(_) => {}
            }
            if cx.is_cancel_requested()
                || clock.remaining_before_cleanup().as_millis() < 1_000
                || clock.now().as_millis().saturating_sub(started) >= LEASE_ACQUIRE_BUDGET_MS
            {
                return None;
            }
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(10)).await;
        }
    }

    /// How long a run keeps trying to open and take a contended lease.
    const LEASE_ACQUIRE_BUDGET_MS: u64 = 400;

    /// One attempt. `Err(Busy)` is worth retrying; every other error is not.
    fn try_acquire(
        invocation: &ProcessInvocation,
        cx: &Cx,
        path: &Path,
        key: CoordinationKey,
    ) -> Result<LeaseAcquisition, crate::storage::StoreError> {
        open_coordinator(invocation, cx, path)?
            .ok_or(crate::storage::StoreError::Missing)?
            .acquire_lease(invocation, cx, key, false)
            .map(|(_, result)| result)
    }

    /// True once the lease is gone, completed or expired. A failed read (for
    /// example SQLite busy) is not settlement: the caller keeps waiting within
    /// the lease and its budget rather than sending a duplicate evaluation.
    fn settled(invocation: &ProcessInvocation, cx: &Cx, path: &Path, key: CoordinationKey) -> bool {
        match coordinator(invocation, cx, path)
            .and_then(|store| store.lease(invocation, cx, key).ok())
        {
            Some((_, Some(lease))) => {
                lease.is_completed || wall_clock_ms() >= lease.expires_at_unix_ms
            }
            Some((_, None)) => true,
            None => false,
        }
    }

    /// Wait while the leader's lease is active.
    ///
    /// The one-second remainder is a takeover reserve, not a reason to stop
    /// waiting. Returning as soon as less than a second remained made a short
    /// follower skip the wait and left a contended start no time to arrive.
    /// While the lease is still held, wait until it settles or this
    /// invocation's cleanup reserve. Once it has settled or expired, return
    /// so a follower that still has a second can take over.
    pub(super) async fn wait_for_leader(
        invocation: &ProcessInvocation,
        cx: &Cx,
        clock: &EntryClock,
        path: &Path,
        key: CoordinationKey,
        expires_at_unix_ms: u64,
    ) {
        let path = path.to_path_buf();
        loop {
            if cx.is_cancel_requested() || wall_clock_ms() >= expires_at_unix_ms {
                return;
            }
            let remaining = clock.remaining_before_cleanup().as_millis();
            if remaining < 25 || settled(invocation, cx, &path, key) {
                return;
            }
            let slice = remaining.min(25);
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(slice))
                .await;
        }
    }

    pub(super) fn force_reacquire(
        invocation: &ProcessInvocation,
        cx: &Cx,
        path: &Path,
        key: CoordinationKey,
    ) -> Option<LeaseAcquisition> {
        coordinator(invocation, cx, path)?
            .acquire_lease(invocation, cx, key, true)
            .ok()
            .map(|(_, result)| result)
    }

    pub(super) fn complete(
        invocation: &ProcessInvocation,
        cx: &Cx,
        path: &Path,
        leader: &LeaderContext,
    ) -> Option<PublishOutcome> {
        coordinator(invocation, cx, path)?
            .complete_lease(invocation, cx, leader.clone())
            .ok()
            .map(|(_, result)| result)
    }

    /// Whether this run still holds its lease: same owner and fencing
    /// generation, not completed, not expired. A read without a writer lock.
    /// When the store cannot answer, `true`: the fenced publication still
    /// refuses a superseded owner, so this check only saves spend.
    pub(super) fn still_leads(
        invocation: &ProcessInvocation,
        cx: &Cx,
        path: &Path,
        leader: &LeaderContext,
    ) -> bool {
        let Some(store) = coordinator(invocation, cx, path) else {
            return true;
        };
        match store.lease(invocation, cx, leader.key) {
            Ok((_, Some(record))) => {
                record.owner_token == leader.owner_token
                    && record.fencing_generation == leader.fencing_generation
                    && !record.is_completed
                    && wall_clock_ms() < record.expires_at_unix_ms
            }
            Ok((_, None)) => false,
            Err(_) => true,
        }
    }

    /// How long a run keeps trying to open a store another run is initializing.
    const STORE_OPEN_BUDGET_MS: u64 = 400;

    pub(super) struct Store(CacheStore);

    impl Store {
        /// Open the store, retrying briefly while another process holds its
        /// lock (two processes initializing it at once): an unopened store
        /// means no cache and no single flight for this run.
        /// `Ok(Some)` opened the store, `Ok(None)` means an effect flag turned
        /// it off, and `Err` keeps the reason it could not be used. Callers
        /// disclose that reason: a silently missing cache is indistinguishable
        /// from a correct refusal, and costs every later run a fresh pair.
        pub(super) async fn open(
            invocation: &ProcessInvocation,
            cx: &Cx,
            clock: &EntryClock,
            gate: &EffectGate,
            dir: &Path,
        ) -> Result<Option<Self>, StoreError> {
            // Keep trying for a bounded time rather than a fixed count, like
            // lease acquisition (a5bda88): the first of two concurrent runs can
            // hold the store's initialization lock longer than a few quick
            // tries on a loaded host, and the second then ranks with no cache
            // and no single flight, sending the same evaluation again (sr-azlc).
            let started = clock.now().as_millis();
            let mut last = StoreError::Busy;
            while clock.now().as_millis().saturating_sub(started) < STORE_OPEN_BUDGET_MS {
                match gate.open_cache(
                    invocation,
                    cx,
                    CacheAccess::Initialize,
                    CacheLocation::Directory(dir.to_path_buf()),
                ) {
                    Ok(CacheOpen::Ready(store)) => return Ok(Some(Self(*store))),
                    Ok(_) => return Ok(None),
                    Err(StoreError::Busy)
                        if !cx.is_cancel_requested()
                            && clock.remaining_before_cleanup().as_millis() >= 1_000 =>
                    {
                        asupersync::time::sleep(
                            asupersync::time::wall_now(),
                            Duration::from_millis(10),
                        )
                        .await;
                    }
                    Err(error) => {
                        last = error;
                        break;
                    }
                }
            }
            Err(last)
        }
        pub(super) const fn key(&self) -> CacheKey {
            self.0.fingerprint_key()
        }
        pub(super) const fn generation(&self) -> u64 {
            self.0.stamp().generation()
        }
    }

    /// One atomic evaluation snapshot whose wide answer is fresh. The caller
    /// derives and checks the rerank identity and freshness before using it.
    pub(super) fn lookup_evaluation(
        slot: &mut super::CacheSlot,
        invocation: &ProcessInvocation,
        cx: &Cx,
        namespace: [u8; 32],
        fingerprint: RequestFingerprint,
        model: &str,
    ) -> Option<(CachedEvaluation, u64)> {
        let Store(store) = slot.store.take()?;
        let Ok((store, evaluation)) = store.evaluation(invocation, cx, namespace, fingerprint)
        else {
            slot.lost = true;
            return None;
        };
        slot.store = Some(Store(store));
        slot.completed_lookup = true;
        let evaluation = evaluation?;
        match evaluation
            .wide
            .evaluate_freshness(wall_clock_ms(), model, None)
        {
            FreshnessStatus::Fresh { age_ms, .. } => Some((evaluation, age_ms)),
            _ => None,
        }
    }

    /// Whether the entry was written, or nothing was required: `false` when a
    /// store this run opened failed now or earlier.
    pub(super) fn record(
        slot: &mut super::CacheSlot,
        invocation: &ProcessInvocation,
        cx: &Cx,
        namespace: [u8; 32],
        entry: CachedResponseEntry,
        fence: Option<&(std::path::PathBuf, LeaderContext)>,
    ) -> Result<bool, super::PipelineFailure> {
        let Some(Store(store)) = slot.store.take() else {
            return Ok(!slot.lost);
        };
        let result = match fence {
            Some(fence) => {
                store.record_response_fenced(invocation, cx, namespace, entry, fence.clone())
            }
            None => {
                let now = entry.received_at_unix_ms;
                store.record_response(invocation, cx, namespace, entry, now)
            }
        };
        match result {
            Ok(store) => slot.store = Some(Store(store)),
            Err(StoreError::LeaseSuperseded) => {
                slot.lost = true;
                return Err(super::failure(
                    super::ErrorKind::Timeout,
                    "Leader cache publication could not verify and retain lease ownership",
                ));
            }
            Err(_) => {
                slot.lost = true;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Publish one complete evaluation (the wide answer and, when the wide
    /// decision needed one, its rerank) in a single transaction that also
    /// completes a led lease (sr-ron8). The rerank key names only the wide
    /// request, so publishing the stages separately let a crash or an
    /// interleaved writer pair a newer wide answer with an older rerank.
    /// Returns (written or nothing required, lease completed here); `false`
    /// in the first place when a store this run opened failed now or earlier.
    pub(super) fn publish(
        slot: &mut super::CacheSlot,
        invocation: &ProcessInvocation,
        cx: &Cx,
        namespace: [u8; 32],
        wide: CachedResponseEntry,
        rerank: Option<CachedResponseEntry>,
        fence: Option<&(std::path::PathBuf, LeaderContext)>,
    ) -> Result<(bool, bool), super::PipelineFailure> {
        let Some(Store(store)) = slot.store.take() else {
            return Ok((!slot.lost, false));
        };
        match store.publish_evaluation(invocation, cx, namespace, wide, rerank, fence.cloned()) {
            Ok(store) => {
                slot.store = Some(Store(store));
                Ok((true, fence.is_some()))
            }
            Err(StoreError::LeaseSuperseded) => {
                slot.lost = true;
                Err(super::failure(
                    super::ErrorKind::Timeout,
                    "Leader cache publication could not verify and retain lease ownership",
                ))
            }
            Err(_) => {
                slot.lost = true;
                Ok((false, false))
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod persistent {
    use super::{EffectGate, ProcessInvocation};
    use crate::cache::{
        CacheKey, CachedEvaluation, CachedResponseEntry, CoordinationKey, LeaderContext,
        LeaseAcquisition, PublishOutcome, RequestFingerprint,
    };
    use crate::runtime::EntryClock;
    use asupersync::Cx;
    use std::path::Path;

    pub(super) const LEASES_FILE: &str = "leases.sqlite3";

    pub(super) async fn acquire(
        _: &ProcessInvocation,
        _: &Cx,
        _: &EntryClock,
        _: &Path,
        _: CoordinationKey,
    ) -> Option<LeaseAcquisition> {
        None
    }

    pub(super) fn force_reacquire(
        _: &ProcessInvocation,
        _: &Cx,
        _: &Path,
        _: CoordinationKey,
    ) -> Option<LeaseAcquisition> {
        None
    }

    pub(super) async fn wait_for_leader(
        _: &ProcessInvocation,
        _: &Cx,
        _: &EntryClock,
        _: &Path,
        _: CoordinationKey,
        _: u64,
    ) {
    }

    pub(super) fn complete(
        _: &ProcessInvocation,
        _: &Cx,
        _: &Path,
        _: &LeaderContext,
    ) -> Option<PublishOutcome> {
        None
    }

    pub(super) fn still_leads(_: &ProcessInvocation, _: &Cx, _: &Path, _: &LeaderContext) -> bool {
        true
    }

    pub(super) enum Store {}

    impl Store {
        /// No qualified store exists off Linux, so persistence is genuinely
        /// unavailable rather than disabled by choice.
        pub(super) async fn open(
            _: &ProcessInvocation,
            _: &Cx,
            _: &EntryClock,
            _: &EffectGate,
            _: &Path,
        ) -> Result<Option<Self>, StoreError> {
            Err(StoreError::UnqualifiedEngine)
        }
        pub(super) const fn key(&self) -> CacheKey {
            match *self {}
        }
        pub(super) const fn generation(&self) -> u64 {
            match *self {}
        }
    }

    pub(super) fn lookup_evaluation(
        _: &mut super::CacheSlot,
        _: &ProcessInvocation,
        _: &Cx,
        _: [u8; 32],
        _: RequestFingerprint,
        _: &str,
    ) -> Option<(CachedEvaluation, u64)> {
        None
    }

    pub(super) fn record(
        _: &mut super::CacheSlot,
        _: &ProcessInvocation,
        _: &Cx,
        _: [u8; 32],
        _: CachedResponseEntry,
        _: Option<&(std::path::PathBuf, LeaderContext)>,
    ) -> Result<bool, super::PipelineFailure> {
        Ok(true)
    }

    pub(super) fn publish(
        _: &mut super::CacheSlot,
        _: &ProcessInvocation,
        _: &Cx,
        _: [u8; 32],
        _: CachedResponseEntry,
        _: Option<CachedResponseEntry>,
        _: Option<&(std::path::PathBuf, LeaderContext)>,
    ) -> Result<(bool, bool), super::PipelineFailure> {
        Ok((true, false))
    }
}

/// Refresh trusted policy immediately before a provider attempt. Invalid
/// configuration fails; offline, withdrawn consent or a missing credential
/// refuse with their typed error; any other relevant change supersedes.
fn authorize_send(
    clock: &EntryClock,
    config_files: &ConfigFiles,
    resolved_config: &ResolvedConfig,
    receipt: &PolicyReceipt,
    gate: &EffectGate,
    stage: RankingStage,
) -> Result<NetworkConsent, PipelineFailure> {
    let (refreshed, reval) = config_files.refresh(
        clock,
        resolved_config,
        receipt,
        PolicyBoundary::ProviderAdmission,
    )?;
    if let Revalidation::InvalidConfiguration = reval {
        return Err(failure(
            ErrorKind::InvalidConfiguration,
            format!("Configuration invalid before {} send", stage.as_str()),
        ));
    }
    let current = refreshed.receipt(gate.policy());
    let consent = current.network_consent();
    admit_provider_attempt(consent, current.credential()).map_err(admission_refusal)?;
    if let Revalidation::Superseded(fields) = reval {
        return Err(failure(
            ErrorKind::Superseded,
            format!("Policy changed before {} send: {fields:?}", stage.as_str()),
        ));
    }
    Ok(consent)
}

/// Charges one attempt to the trusted shared allowance, when one is
/// configured, after policy re-authorization and before the send. The debit
/// is durable and never refunded; a spent window is `request-budget`, and
/// unusable or incomplete enforcement state is `budget-state`, both exit 4.
fn debit_allowance(
    allowance: Option<&crate::allowance::AllowancePaths>,
    origin: &crate::jev::CanonicalOrigin,
    stage: RankingStage,
    gate: &EffectGate,
    clock: &EntryClock,
) -> Result<(), PipelineFailure> {
    let Some(paths) = allowance else {
        return Ok(());
    };
    let persistent = matches!(gate.runtime_state(), StoreAccess::Enabled);
    let lock_budget =
        std::time::Duration::from_millis(clock.remaining_before_cleanup().as_millis().min(250));
    match crate::allowance::admit(paths, origin, stage, persistent, lock_budget) {
        Ok(_) => Ok(()),
        Err(error @ crate::allowance::AllowanceError::Exhausted { .. }) => {
            Err(failure(ErrorKind::RequestBudget, error.to_string()))
        }
        Err(error) => Err(failure(ErrorKind::BudgetState, error.to_string())),
    }
}

/// Run one logical stage through the invocation's retry session. Policy is
/// re-authorized and native context revalidated before every attempt, retries
/// included. A source change stops spend before breaker admission or allowance
/// debit; the final publication fence still checks changes during a response.
/// Usage comes from the allowance's receipt, so unknown usage from attempts
/// that returned nothing is kept, never counted as zero.
#[allow(clippy::too_many_arguments)]
async fn provider_stage(
    session: &mut RetrySession<'_>,
    stage: RankingStage,
    request: &Request,
    config_files: &ConfigFiles,
    resolved_config: &ResolvedConfig,
    receipt: &PolicyReceipt,
    gate: &EffectGate,
    allowance: Option<&crate::allowance::AllowancePaths>,
    roster_source: &roster::Source<'_>,
    roster: &ResolvedRoster,
    source: Option<&crate::context::freshness::SourceFence>,
    lease: Option<&(PathBuf, LeaderContext)>,
    metrics: &mut ExecutionMetrics,
    invocation: &ProcessInvocation,
    cx: &Cx,
    clock: &EntryClock,
) -> Result<Response, PipelineFailure> {
    let sent_before = session.receipt().sent_attempts;
    let origin = session.origin().clone();
    // The breaker shares the allowance's private runtime directory; with
    // persistent runtime state disabled it protects this process only.
    let shared_dir = allowance
        .filter(|_| matches!(gate.runtime_state(), StoreAccess::Enabled))
        .and_then(|paths| paths.accounting.parent());
    let breaker = crate::breaker::Breaker::for_cache_dir(shared_dir, origin.as_str())
        .with_busy_wait(std::time::Duration::from_millis(
            clock.remaining_before_cleanup().as_millis(),
        ));
    let now = || crate::allowance::wall_clock_ms().unwrap_or(0);
    let mut refusal = None;
    let mut guard_refusal = None;
    let result = session
        .send_stage_guarded(
            stage,
            request,
            cx,
            || {
                authorize_send(clock, config_files, resolved_config, receipt, gate, stage)
                    .map_err(|failure| refusal = Some(failure))
            },
            || {
                // Recheck prepared requests at the transport's last pre-send
                // boundary. A new turn, successor or policy change can arrive
                // during serialization or admission-journal writes.
                let validate_prepared = || -> Result<(), PipelineFailure> {
                    if let Some(source) = source {
                        source.validate(invocation, cx).map_err(|error| match error {
                            crate::context::freshness::FreshnessError::Changed => failure(
                                ErrorKind::Superseded,
                                "The selected transcript changed before the provider attempt; capture the current turn again",
                            ),
                            crate::context::freshness::FreshnessError::Deadline => failure(
                                ErrorKind::Timeout,
                                "The transcript admission check exceeded the invocation deadline",
                            ),
                        })?;
                    }
                    if let Some((path, leader)) = lease
                        && !persistent::still_leads(invocation, cx, path, leader)
                    {
                        return Err(failure(
                            ErrorKind::Timeout,
                            "Leader was superseded before its provider attempt",
                        ));
                    }
                    roster_source
                        .validate_provider_settings(roster, invocation, cx, clock)?;
                    authorize_send(clock, config_files, resolved_config, receipt, gate, stage)?;
                    Ok(())
                };
                validate_prepared().map_err(|failure| guard_refusal = Some(failure))?;
                let lease = clock.remaining_before_cleanup().as_millis();
                let admitted = breaker.admit(now(), lease).map_err(|why| {
                    guard_refusal = Some(cooldown_refusal(why));
                })?;
                debit_allowance(allowance, &origin, stage, gate, clock).map_err(|failure| {
                    breaker.settle(&admitted, crate::breaker::Outcome::Neutral, now());
                    guard_refusal = Some(failure);
                })?;
                Ok(admitted)
            },
            |ticket, settled| {
                if let Some(admitted) = ticket {
                    breaker.settle(&admitted, breaker_outcome(settled), now());
                }
            },
        )
        .await;
    metrics.breaker_process_local |=
        shared_dir.is_some() && breaker.protection() == crate::breaker::Protection::ProcessLocal;
    let cost = session.receipt();
    if cost.sent_attempts > sent_before {
        metrics.requests += 1;
    }
    metrics.http_attempts = u64::from(cost.sent_attempts);
    metrics.input_tokens = cost.known_usage.input_tokens;
    metrics.output_tokens = cost.known_usage.output_tokens;
    metrics.unknown_usage_attempts = u64::from(cost.unknown_usage_attempts);
    match result {
        Ok(answer) => Ok(answer.response),
        Err(error) => Err(match (error.kind, refusal.or(guard_refusal)) {
            (RetryErrorKind::PolicyChanged, Some(refusal)) => refusal,
            (kind, _) => retry_failure(kind, error.last_transport.map(|t| t.kind)),
        }),
    }
}

/// How an attempt bears on endpoint health: only a valid response or a
/// retryable transport/HTTP failure. Authentication, validation, cancellation
/// and local errors are not evidence about the endpoint.
fn breaker_outcome(
    settled: Result<(), &crate::jev::client::TransportError>,
) -> crate::breaker::Outcome {
    use crate::breaker::Outcome;
    match settled {
        Ok(()) => Outcome::Success,
        Err(error) if crate::jev::retry::retryable(error.kind) => Outcome::Transient {
            retry_after_ms: match error.retry_after {
                // Saturate rather than drop: a delay too large for u64
                // milliseconds is the longest Retry-After, which the breaker
                // caps at MAX_RETRY_AFTER_MS instead of ignoring.
                crate::jev::retry::RetryAfter::Delay(delay) => {
                    Some(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX))
                }
                _ => None,
            },
        },
        Err(_) => Outcome::Neutral,
    }
}

fn cooldown_refusal(refusal: crate::breaker::Refusal) -> PipelineFailure {
    let message = match refusal {
        crate::breaker::Refusal::CoolingDown { until_unix_ms } => format!(
            "The provider circuit is cooling down after repeated failures, until {until_unix_ms} \
             (Unix ms)"
        ),
        crate::breaker::Refusal::ProbeInFlight => {
            "Another process is probing the recovering provider; not sent".to_owned()
        }
    };
    failure(ErrorKind::ProviderCooldown, message)
}

/// The terminal reason for a stage that exhausted or stopped its retries.
fn retry_failure(kind: RetryErrorKind, last: Option<TransportErrorKind>) -> PipelineFailure {
    match kind {
        RetryErrorKind::Transport(kind) => map_transport_error(kind),
        RetryErrorKind::Admission(refusal) => {
            let kind = refusal.error_kind();
            failure(kind, refusal.to_string())
        }
        RetryErrorKind::Accounting => {
            let kind = ErrorKind::BudgetState;
            failure(kind, "Attempt accounting failed")
        }
        RetryErrorKind::PolicyChanged => {
            failure(ErrorKind::Superseded, "Policy changed before send")
        }
        // A transient provider failure with no retry left: report that failure.
        RetryErrorKind::RetryStopped(_) => last.map_or_else(
            || failure(ErrorKind::ProviderFailure, "The provider request failed"),
            map_transport_error,
        ),
        RetryErrorKind::ModelPairMismatch => failure(
            ErrorKind::InvalidProviderResponse,
            "Wide and rerank answers came from different models",
        ),
    }
}

/// Offline is a cache miss (exit 11), not an authorization failure; missing
/// consent is a privacy denial (8). A missing credential is `credential-absent`
/// (4): an environment gap, kept apart from a key the provider rejected.
fn admission_refusal(refusal: ProviderAdmissionRefusal) -> PipelineFailure {
    let kind = refusal.kind();
    failure(kind, refusal.to_string())
}

fn map_transport_error(kind: TransportErrorKind) -> PipelineFailure {
    match kind {
        TransportErrorKind::Deadline | TransportErrorKind::Cancelled => {
            failure(ErrorKind::Timeout, "Jev request exceeded deadline")
        }
        TransportErrorKind::Admission(refusal) => admission_refusal(refusal),
        TransportErrorKind::Response(_) => failure(
            ErrorKind::InvalidProviderResponse,
            "The provider response failed validation",
        ),
        TransportErrorKind::CredentialOriginMismatch => {
            failure(ErrorKind::Authentication, "Credential origin mismatch")
        }
        TransportErrorKind::HttpStatus(401 | 403) => {
            failure(ErrorKind::Authentication, "Invalid credentials")
        }
        TransportErrorKind::HttpStatus(429) => {
            failure(ErrorKind::ProviderCooldown, "Rate limited by provider")
        }
        TransportErrorKind::HttpStatus(code) => {
            failure(ErrorKind::ProviderFailure, format!("HTTP error {code}"))
        }
        _ => failure(
            ErrorKind::NetworkFailure,
            format!("Transport error: {kind:?}"),
        ),
    }
}

fn resolved_explicit_binding<'a>(
    roster: &'a ResolvedRoster,
    id: &SkillId,
) -> Result<AdvisorySkill<'a>, PipelineFailure> {
    roster
        .skills()
        .iter()
        .find_map(|skill| {
            skill
                .bindings()
                .iter()
                .find(|binding| &binding.id == id)
                .map(|binding| AdvisorySkill {
                    record: skill.record(),
                    binding,
                })
        })
        .ok_or_else(|| {
            failure(
                ErrorKind::RosterChanged,
                "An explicitly resolved binding is absent from its roster snapshot",
            )
        })
}

fn build_explicit_document(
    skills: &[ResolvedExplicitSkill],
    context: &NormalizedContext,
    record_identity: &RankingRecordIdentity,
    roster: &ResolvedRoster,
    elapsed_ms: u64,
    evaluated: &Evaluated,
) -> Result<OutputDocument, PipelineFailure> {
    let quality = &evaluated.quality;
    let (warnings, warnings_omitted) = roster_warnings(roster, evaluated.source_warning.as_ref());
    let skill_values: Vec<Value> = skills
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let skill = resolved_explicit_binding(roster, &s.id)?;
            let record = skill.record;
            let path = (!s.manual_only).then(|| match &record.target {
                LoadTarget::File(path) => path.as_path().display().to_string(),
                LoadTarget::Harness(target) => target.as_str().to_string(),
            });
            Ok(json!({
                "rank": i + 1,
                "skill_id": s.id.as_str(),
                "name": record.display_name.as_str(),
                "invocation_name": s.invocation.as_str(),
                "invocation_kind": if s.manual_only { "manual-only" } else { "agent" },
                "manual_only": s.manual_only,
                "rank_score": null,
                "rerank_probability": null,
                "wide_probability": null,
                "fits": null,
                "path": path,
                "content_hash": record.source_content.as_str(),
                "visibility": visibility_label(&skill.binding.visibility),
            }))
        })
        .collect::<Result<_, PipelineFailure>>()?;

    let event_id = record_identity.event_id.as_str();

    let val = json!({
        "schema_version": SCHEMA_VERSION,
        "event_id": event_id,
        "decision": "explicit",
        "reason": "user-required",
        "harness": context.harness.as_str(),
        "context_quality": quality.summary(),
        "quality": quality.flags(),
        "roster": {
            "total": roster.skills().len(),
            "eligible": roster.skills().len(),
            "wide_candidates": 0,
            "shortlist": 0,
            "partial": roster.is_partial(),
            "retrieval": "not-evaluated",
            "provenance": {
                "snapshot_id": crate::roster::evidence::snapshot_id(roster).as_str(),
                "policy_version": "ranking-v1",
                "wide_set_id": null,
                "rerank_set_id": null,
            }
        },
        "needs_skill": null,
        "choice_confidence": null,
        "none_probability": null,
        "phase": null,
        "skills": skill_values,
        "omitted_rank_mass": null,
        "cache": {
            "hit": false,
            "wide_hit": false,
            "rerank_hit": false,
            "age_ms": null,
            "stale": false,
        },
        "model": {
            "requested": null,
            "wide_returned": null,
            "rerank_returned": null,
            "immutable_revision": null,
        },
        "usage": {
            "requests": 0,
            "http_attempts": 0,
            "input_tokens": 0,
            "output_tokens": 0,
            "unknown_usage_attempts": 0,
        },
        "persistence": evaluated.persistence(),
        "warnings": warnings,
        "warnings_omitted": warnings_omitted,
        "elapsed_ms": elapsed_ms,
    });

    OutputDocument::from_value(val).map_err(|error| {
        failure(
            ErrorKind::OutputLimit,
            format!("Explicit output: {error:?}"),
        )
    })
}

/// The admitted input's quality. Before rendering it describes the full
/// bounded input that explicit resolution and local policy read; afterwards,
/// the rendered context and its disclosure receipt.
#[derive(Clone)]
struct Quality {
    summary: crate::output::ContextQuality,
    prompt_complete: bool,
    task_anchor_known: bool,
    history_windowed: bool,
    attachments_omitted: bool,
    source_gaps: bool,
}

impl Default for Quality {
    fn default() -> Self {
        Self {
            summary: crate::output::ContextQuality::Complete,
            prompt_complete: true,
            task_anchor_known: true,
            history_windowed: false,
            attachments_omitted: false,
            source_gaps: false,
        }
    }
}

impl Quality {
    fn summary(&self) -> Value {
        serde_json::to_value(self.summary).unwrap_or(Value::Null)
    }
    fn flags(&self) -> Value {
        json!({
            "prompt_complete": self.prompt_complete,
            "task_anchor_known": self.task_anchor_known,
            "history_windowed": self.history_windowed,
            "attachments_omitted": self.attachments_omitted,
            "source_gaps": self.source_gaps,
        })
    }
}

/// What an invocation actually executed before its decision: real counts and
/// usage, and only the stage estimates and model identities that exist.
#[derive(Clone, Default)]
struct Evaluated {
    quality: Quality,
    /// `Quality::default()` is an output fallback, not observed input evidence.
    /// Set only once normalized context and its task anchor have been assessed.
    context_assessed: bool,
    /// The ledger effect is disabled for this run (`--no-ledger`,
    /// `--no-persist` or `--dry-run`). Otherwise recording is unavailable:
    /// this build has no observation ledger yet.
    ledger_disabled: bool,
    /// A qualified persistent store backed this run's cache lookups and
    /// records. Reported as `recorded`.
    store_backed: bool,
    /// Persistence was permitted, but no store could be used: a refused
    /// directory, a replaced store, or an unqualified engine. Disclosed as a
    /// warning so an uncached run is never silent.
    store_refused: bool,
    /// An effect flag turned the response cache off, so nothing persisted by
    /// choice rather than by failure.
    store_disabled: bool,
    /// A qualified persistent ledger recorded this run's event and snapshot.
    ledger_recorded: bool,
    /// Observed response-cache behavior, separate from provider-attempt counts.
    cache_status: crate::storage::ledger::CacheLookupStatus,
    metrics: ExecutionMetrics,
    eligible: usize,
    wide: usize,
    shortlist: usize,
    quill: bool,
    wide_set_id: Option<ContentHash>,
    rerank_set_id: Option<ContentHash>,
    requested_model: Option<String>,
    wide_returned: Option<String>,
    rerank_returned: Option<String>,
    needs_skill: Option<f64>,
    phase: Option<String>,
    choice_confidence: Option<f64>,
    none_probability: Option<f64>,
    /// Evidence for the requested explanation when a provider stage could not finish.
    unavailable_trace: Option<Value>,
    /// All failed exact requirements. OutputDocument sanitizes each target.
    unresolved: Vec<crate::output::UnresolvedReference>,
    /// The rendered context precedes request-specific cuts. Prepared stages
    /// can be served from cache or refused, so neither field implies a send.
    disclosure: Option<crate::privacy::DisclosureReceipt>,
    wide_trimming: Option<wide::Trimming>,
    rerank_trimming: Option<rerank::RerankTrimming>,
    /// How a discovered session was chosen, disclosed first among warnings.
    source_warning: Option<Value>,
}

impl Evaluated {
    fn explain_disclosure(&self, doc: OutputDocument) -> Result<OutputDocument, PipelineFailure> {
        let Some(receipt) = &self.disclosure else {
            return Ok(doc);
        };
        let mut value = doc.as_value().clone();
        value["disclosure"] = json!(receipt);
        value["stage_trimming"] = json!({
            "wide": self.wide_trimming,
            "rerank": self.rerank_trimming,
        });
        OutputDocument::from_value(value).map_err(|_| {
            failure(
                ErrorKind::OutputLimit,
                "Disclosure details exceed the output contract",
            )
        })
    }

    fn ranking_evidence(&self) -> crate::storage::RankingEvidence {
        let quality = &self.quality;
        crate::storage::RankingEvidence {
            cache_status: Some(self.cache_status),
            needs_skill: self.needs_skill,
            phase: self.phase.clone(),
            context_complete: self.context_assessed.then_some(
                quality.summary == crate::output::ContextQuality::Complete
                    && quality.prompt_complete
                    && quality.task_anchor_known
                    && !quality.history_windowed
                    && !quality.attachments_omitted
                    && !quality.source_gaps,
            ),
        }
    }

    /// `disabled` when an effect flag turned persistence off, `recorded` when a
    /// qualified store actually backed this run, `unavailable` otherwise. It
    /// reported `unavailable` unconditionally before, which said nothing true
    /// about a run whose cache was serving hits.
    fn persistence(&self) -> &'static str {
        if self.ledger_disabled || self.store_disabled {
            "disabled"
        } else if self.store_backed || self.ledger_recorded {
            "recorded"
        } else {
            "unavailable"
        }
    }
    fn retrieval(&self) -> &'static str {
        if self.quill {
            "quill-bm25"
        } else if self.wide == 0 {
            "not-evaluated"
        } else {
            "full"
        }
    }
    fn usage(&self) -> Value {
        json!({
            "requests": self.metrics.requests,
            "http_attempts": self.metrics.http_attempts,
            "input_tokens": self.metrics.input_tokens,
            "output_tokens": self.metrics.output_tokens,
            "unknown_usage_attempts": self.metrics.unknown_usage_attempts,
        })
    }
    fn cache(&self) -> Value {
        json!({
            "hit": self.metrics.cache_hit,
            "wide_hit": self.metrics.wide_hit,
            "rerank_hit": self.metrics.rerank_hit,
            "age_ms": self.metrics.cache_age_ms,
            "stale": false,
        })
    }
    fn model(&self) -> Value {
        json!({
            "requested": self.requested_model,
            "wide_returned": self.wide_returned,
            "rerank_returned": self.rerank_returned,
            "immutable_revision": null,
        })
    }
}

/// Digest of one evaluated candidate set: its stage and every member's stable
/// ID and content hash, in stable-ID order.
fn candidate_set_id<'a>(
    stage: &str,
    members: impl IntoIterator<Item = &'a AdvisorySkill<'a>>,
) -> ContentHash {
    let mut members: Vec<(&str, &str)> = members
        .into_iter()
        .map(|m| (m.binding.id.as_str(), m.record.source_content.as_str()))
        .collect();
    members.sort_unstable();
    let mut bytes = Vec::new();
    for part in std::iter::once(stage)
        .chain(std::iter::once("skillranker.candidate-set.v1"))
        .chain(members.iter().flat_map(|(id, hash)| [*id, *hash]))
    {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    ContentHash::from_bytes(&bytes)
}

/// The dominant declared phase, when the wide stage evaluated one.
fn dominant_phase(phase: &BTreeMap<String, f64>) -> Option<&str> {
    phase
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(p, _)| p.as_str())
}

fn declared_phase_mass(phases: &[PrivateText], distribution: &BTreeMap<String, f64>) -> f64 {
    let declared: BTreeSet<&str> = phases.iter().map(PrivateText::as_str).collect();
    // Iterate the distribution in its canonical order. Clamp only roundoff at
    // one: the codec has already validated and normalized the full distribution.
    distribution
        .iter()
        .filter(|(phase, _)| declared.contains(phase.as_str()))
        .map(|(_, probability)| probability)
        .sum::<f64>()
        .clamp(0.0, 1.0)
}

impl TuiScope {
    fn from_context(
        context: &NormalizedContext,
        source: &SourceTarget,
        workspace: &Path,
    ) -> Result<Self, PipelineFailure> {
        let source_kind = match source {
            SourceTarget::NormalizedFile(_) => "normalized",
            SourceTarget::ClaudeTranscript(_) => "claude",
            SourceTarget::PiTranscript(_) => "pi",
            SourceTarget::CodexTranscript(_) => "codex",
            _ => {
                return Err(failure(
                    ErrorKind::InvalidUsage,
                    "Live TUI ranking requires a repeatable source file",
                ));
            }
        };
        if context.session_id.is_none() {
            return Err(failure(
                ErrorKind::InsufficientContext,
                "Live TUI ranking requires an explicit session identity",
            ));
        }
        // Request IDs and compaction epochs may advance within this pinned
        // session. Producer/agent/source namespaces and branches may not.
        let identity = serde_json::to_vec(&json!([
            "skillranker.live-tui-scope.v1",
            workspace.to_string_lossy(),
            context.workspace_root.as_str(),
            source_kind,
            context.harness.as_str(),
            context.producer_id,
            context.session_id,
            context.agent_id,
            context.branch_id,
        ]))
        .map_err(|_| {
            failure(
                ErrorKind::MalformedInput,
                "The live TUI source identity could not be established",
            )
        })?;
        Ok(Self(blake3::hash(&identity).to_hex().to_string()))
    }
}

/// Ledger and public decision identity are separate from transcript event IDs.
/// Normalized imports cannot merge turns, costs or snoozes by using the same
/// opaque session/event IDs. Native IDs and historical rows remain unchanged;
/// missing import provenance is invocation-local, never inferred from those rows.
struct RankingRecordIdentity {
    workspace_root: String,
    event_id: String,
    session_id: String,
}

/// Early failures have no paid attempt to account for. Require the source's
/// real turn identity instead of creating a durable record from a fallback
/// session, a guessed branch or a prompt-text hash. Normalized producers remain
/// isolated by `RankingRecordIdentity`; their IDs never identify native events.
fn attributable_failure_context(context: &NormalizedContext, source: &SourceTarget) -> bool {
    if context.session_id.is_none()
        || context.current_request.event_id.is_none()
        || context.branch_id.is_none()
    {
        return false;
    }
    match source {
        SourceTarget::NormalizedFile(_) | SourceTarget::NormalizedStdin => {
            context.producer_id.is_some()
                && context.agent_id.is_some()
                && context.context_epoch.is_some()
        }
        SourceTarget::ClaudeTranscript(_)
        | SourceTarget::ClaudeHookStdin
        | SourceTarget::PiTranscript(_)
        | SourceTarget::CodexTranscript(_) => true,
        // Cass exports do not establish the native session's attribution.
        // Their existing provider-attempt accounting remains separate.
        SourceTarget::CassSession(_) => false,
    }
}

impl RankingRecordIdentity {
    /// A producer can select two different continuations of the same prompt.
    /// Keep their decisions and feedback distinct without changing legacy IDs.
    fn with_normalized_leaf(mut self, leaf: Option<&crate::identity::EventId>) -> Self {
        if let Some(leaf) = leaf {
            let identity = serde_json::to_vec(&json!([
                "skillranker.normalized-ranking-leaf.v1",
                self.event_id,
                leaf.as_str(),
            ]))
            .expect("identity JSON");
            self.event_id = format!("ranking-leaf-v1-{}", blake3::hash(&identity).to_hex());
        }
        self
    }

    fn with_channel(mut self, channel: &str) -> Self {
        // A shadow evaluation, interactive display and injected advisory are
        // different publication outcomes even when they describe one source
        // turn. Keep same-channel retries stable without relabeling another
        // channel's decision or exposure. The source context/event IDs remain
        // unchanged for transcript ordering and observation attribution.
        self.event_id = crate::storage::ledger::channel_event_id(&self.event_id, channel);
        self
    }

    fn new(
        context: &NormalizedContext,
        source: &SourceTarget,
        workspace: &Path,
        clock: &EntryClock,
    ) -> Self {
        let raw_event = context.current_request.event_id.as_ref().map_or_else(
            || derive_request_event_id(context),
            |id| id.as_str().to_owned(),
        );
        let raw_session = context
            .session_id
            .as_ref()
            .map_or("session-0", |id| id.as_str());
        if matches!(source, SourceTarget::PiTranscript(_)) {
            let session_id = crate::context::pi::ledger_session_id(workspace, raw_session);
            let event_bytes = serde_json::to_vec(&json!([
                "skillranker.pi-ranking-event.v1",
                session_id,
                context.branch_id,
                context.context_epoch,
                raw_event,
                context
                    .events
                    .last()
                    .and_then(|event| event.event_id.as_ref()),
            ]))
            .expect("fixed identity encoding");
            return Self {
                workspace_root: workspace.to_string_lossy().into_owned(),
                event_id: format!("native-pi-event-{}", blake3::hash(&event_bytes).to_hex()),
                session_id,
            };
        }
        if matches!(source, SourceTarget::CodexTranscript(_)) {
            let session_id = crate::context::codex::ledger_session_id(workspace, raw_session);
            let event_bytes = serde_json::to_vec(&json!([
                "skillranker.codex-ranking-event.v1",
                session_id,
                context.branch_id,
                context.context_epoch,
                raw_event,
                context
                    .events
                    .last()
                    .and_then(|event| event.event_id.as_ref()),
            ]))
            .expect("fixed identity encoding");
            return Self {
                workspace_root: workspace.to_string_lossy().into_owned(),
                event_id: format!("native-codex-event-{}", blake3::hash(&event_bytes).to_hex()),
                session_id,
            };
        }
        if !matches!(
            source,
            SourceTarget::NormalizedFile(_) | SourceTarget::NormalizedStdin
        ) {
            return Self {
                workspace_root: context.workspace_root.as_str().to_owned(),
                event_id: raw_event,
                session_id: raw_session.to_owned(),
            };
        }
        let workspace_root = workspace.to_string_lossy().into_owned();
        // Unknown attribution is invocation-local; do not turn missing fields
        // into a durable namespace shared by unrelated imports.
        let invocation = (context.producer_id.is_none()
            || context.current_request.event_id.is_none()
            || context.session_id.is_none()
            || context.agent_id.is_none()
            || context.branch_id.is_none()
            || context.context_epoch.is_none())
        .then(|| clock.invocation_row_mark());
        let namespace = json!([
            "skillranker.normalized-ranking.v2",
            context.schema_version,
            workspace_root,
            context.harness.as_str(),
            context.producer_id,
            context.agent_id,
            context.session_id,
        ]);
        // JSON framing keeps delimiter-containing IDs and null fields distinct.
        let session_bytes = serde_json::to_vec(&namespace).expect("identity JSON");
        let session_id = if context.session_id.is_some() {
            format!(
                "ranking-session-v2-{}",
                blake3::hash(&session_bytes).to_hex()
            )
        } else {
            "session-0".to_owned()
        };
        let event_bytes = serde_json::to_vec(&json!([
            namespace,
            context.branch_id,
            context.context_epoch,
            raw_event,
            invocation,
        ]))
        .expect("identity JSON");
        Self {
            workspace_root,
            event_id: format!("ranking-event-v2-{}", blake3::hash(&event_bytes).to_hex()),
            session_id,
        }
    }
}

pub(crate) fn derive_request_event_id(context: &NormalizedContext) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"skillranker.ranking-event-id.v1\n");
    if let Some(session) = &context.session_id {
        hasher.update(session.as_str().as_bytes());
    }
    hasher.update(b"\n");

    // Native transcripts may retain assistant or tool work after the selected
    // user message. That continuation belongs to this turn and cannot change
    // its feedback target. A pending hook prompt is the final user message.
    let current = context.events.iter().rposition(|event| {
        event.role == Role::User
            && event.kind == crate::context::EventKind::Message
            && event.event_id == context.current_request.event_id
            && event.text == context.current_request.text
    });
    let prior_events: &[NormalizedEvent] =
        &context.events[..current.unwrap_or(context.events.len())];

    let last_event_id = prior_events
        .iter()
        .rev()
        .find_map(|e| e.event_id.as_ref().map(|id| id.as_str()));
    if let Some(last_id) = last_event_id {
        hasher.update(last_id.as_bytes());
    }
    hasher.update(b"\n");

    let prior_count = prior_events.iter().filter(|e| e.event_id.is_some()).count();
    hasher.update(&prior_count.to_le_bytes());
    if prior_count < prior_events.len() {
        // Legacy transcripts can contain entire turns without UUIDs. Their
        // position in the observed prefix distinguishes repeated prompts;
        // delivering the same prefix again must still find the same event.
        hasher.update(b"\nanonymous-history-v1\n");
        let anonymous_count = (prior_events.len() - prior_count) as u64;
        hasher.update(&anonymous_count.to_le_bytes());
        for event in prior_events.iter().filter(|event| event.event_id.is_none()) {
            if let Some(timestamp) = event.timestamp_unix_ms {
                hasher.update(&timestamp.to_le_bytes());
            }
        }
    }
    hasher.update(b"\n");
    hasher.update(context.current_request.text.as_str().as_bytes());

    format!("ev-{}", &hasher.finalize().to_hex()[..16])
}

/// Write this invocation down before it sends anything.
///
/// Best effort, like every other optional recording: a store that cannot take the
/// row does not change the ranking. The row carries no snapshot and no candidates,
/// because neither exists yet, and no attempts, because none have been admitted —
/// what it establishes is that an invocation with this identity was in flight.
/// Returns whether the row was durably written, which decides whether per-attempt rows
/// can follow it: `provider_attempts.owner_event_id` references this event, so without
/// it there is nothing for an attempt to belong to.
fn record_inflight_ranking(
    invocation: &ProcessInvocation,
    cx: &Cx,
    recording: &FailureRecording,
) -> bool {
    let event = crate::storage::NewRankingEvent {
        event_id: recording.event_id.clone(),
        verified_delivery_key: None,
        workspace_root: recording.workspace_root.clone(),
        session_id: recording.session_id.clone(),
        agent_branch: recording.agent_branch.clone(),
        mode_channel: recording.mode_channel.clone(),
        policy_version: recording.policy_version.to_string(),
        schema_version: SCHEMA_VERSION as u32,
        decision: crate::storage::DecisionKind::Unavailable,
        reason: crate::storage::ledger::IN_FLIGHT_REASON.to_string(),
        exposure_state: crate::storage::ExposureState::Generated,
        elapsed_ms: 0,
        created_at_unix_ms: wall_clock_ms(),
        input_tokens: None,
        output_tokens: None,
        snapshot_id: None,
    };
    let location = match recording.ledger_dir.as_deref() {
        Some(dir) => crate::storage::LedgerLocation::Directory(dir.to_path_buf()),
        None => crate::storage::LedgerLocation::Platform,
    };
    // `Ok(false)` means a store was not available to write to, which is not a recorded
    // row: only `Ok(true)` establishes that an attempt may now reference this event.
    matches!(
        crate::storage::record_ranking_with_attempts(
            invocation,
            invocation.clock(),
            cx,
            crate::storage::LedgerAccess::ExistingOnly,
            location,
            &event,
            &[],
            None,
            &[],
        ),
        Ok(true)
    )
}

/// Record an unavailable event owning the attempts a failed run already made.
///
/// The event carries no roster snapshot, because a run that failed mid-flight has
/// no decision whose membership it could describe; `snapshot_id` is nullable for
/// exactly this case. `reason` is the failure's own typed kind, never its message,
/// so nothing free-form reaches the ledger.
/// An overrun run may still record its own failure row within this window
/// from the moment it fails, ending at most `LATE_FAILURE_RECORD_LIMIT_MS`
/// past its total deadline. Its work must also finish before that window's
/// half-reserve, so at the default 3 s deadline every late write is bounded by
/// about 3.5 s, inside the installed hook's 4 s outer timeout (and the
/// harness's measured SIGTERM-to-SIGKILL grace beyond it). A tighter limit
/// left too little time for the write itself on a loaded host.
const LATE_FAILURE_RECORD_GRACE_MS: u64 = 300;
const LATE_FAILURE_RECORD_LIMIT_MS: u64 = 600;

/// Some local admission failures already carry a validated output document.
/// They are operational failures just like an error tuple, not successful
/// rankings that can disappear from the ledger. Retain only the contract kind,
/// never the document's diagnostics or other free-form input.
fn terminal_failure_kind(result: &Result<OutputDocument, PipelineFailure>) -> Option<&str> {
    match result {
        Err(error) => Some(error.1),
        Ok(document)
            if matches!(
                document.kind(),
                OutputKind::Decision(crate::output::Decision::Unavailable)
            ) =>
        {
            document.as_value()["error"]["kind"].as_str()
        }
        Ok(_) => None,
    }
}

/// Take each failure record once, including local decisions whose deferred
/// outcome has not yet written an in-flight row. Storage's duplicate-delivery
/// rules stay intact: a later invocation cannot overwrite a prepared success.
fn finalize_failed_recording(
    invocation: &ProcessInvocation,
    progress: &mut Progress,
    error_kind: Option<&str>,
) {
    let Some(error_kind) = error_kind else { return };
    if let Some(pending) = progress.pending_ledger.take() {
        progress.failed_recording = Some(FailureRecording {
            ledger_dir: match pending.location {
                crate::storage::LedgerLocation::Platform => None,
                crate::storage::LedgerLocation::Directory(dir) => Some(dir),
            },
            workspace_root: pending.event.workspace_root,
            session_id: pending.event.session_id,
            agent_branch: pending.event.agent_branch,
            mode_channel: pending.event.mode_channel,
            policy_version: "ranking-v1",
            event_id: pending.event.event_id,
            attempts: pending.attempts,
        });
    }
    if let Some(recording) = progress.failed_recording.take() {
        match record_failed_attempts(
            invocation,
            &recording,
            error_kind,
            invocation.clock().now().as_millis(),
            &progress.metrics,
            &progress.evaluated.ranking_evidence(),
        ) {
            Ok(true) => progress.evaluated.ledger_recorded = true,
            _ => progress.ledger_finalization_unconfirmed += 1,
        }
    }
}

fn record_failed_attempts(
    invocation: &ProcessInvocation,
    recording: &FailureRecording,
    reason: &str,
    elapsed_ms: u64,
    metrics: &ExecutionMetrics,
    evidence: &crate::storage::RankingEvidence,
) -> Result<bool, crate::storage::StoreError> {
    let event = crate::storage::NewRankingEvent {
        event_id: recording.event_id.clone(),
        verified_delivery_key: None,
        workspace_root: recording.workspace_root.clone(),
        session_id: recording.session_id.clone(),
        agent_branch: recording.agent_branch.clone(),
        mode_channel: recording.mode_channel.clone(),
        policy_version: recording.policy_version.to_string(),
        schema_version: SCHEMA_VERSION as u32,
        decision: crate::storage::DecisionKind::Unavailable,
        reason: reason.to_string(),
        exposure_state: crate::storage::ExposureState::Prepared,
        elapsed_ms,
        created_at_unix_ms: wall_clock_ms(),
        input_tokens: (metrics.input_tokens > 0).then_some(metrics.input_tokens),
        output_tokens: (metrics.output_tokens > 0).then_some(metrics.output_tokens),
        snapshot_id: None,
    };
    let location = match recording.ledger_dir.as_deref() {
        Some(dir) => crate::storage::LedgerLocation::Directory(dir.to_path_buf()),
        None => crate::storage::LedgerLocation::Platform,
    };
    // The run may have failed because its work deadline passed, which would refuse this
    // write too and drop the failure from the availability denominator. Record it inside
    // the cleanup reserve on a cleanup context instead (sr-73b6). A run whose work
    // overran the whole deadline has missed that window as well; it gets a short grace
    // for this row alone, inside the hook's outer timeout (sr-9fzp). If even that
    // bounded work window has passed, recording is refused and the caller exposes
    // the unconfirmed outcome; it cannot promise to finalize an arbitrarily late run.
    let finalization = invocation.clock().for_failure_finalization();
    let clock = if finalization.admit_new_work().is_ok() {
        finalization
    } else {
        invocation
            .clock()
            .for_late_failure_record(LATE_FAILURE_RECORD_GRACE_MS, LATE_FAILURE_RECORD_LIMIT_MS)
    };
    // Use this clock's remaining work budget rather than an already expired
    // invocation budget (which becomes an unrelated 100-poll MINIMAL budget).
    // This does not widen the existing grace or authorize recommendation work.
    let budget = clock
        .work_budget()
        .map_err(crate::storage::StoreError::Runtime)?;
    let cleanup_cx = invocation.runtime().request_cx_with_budget(budget);
    crate::storage::record_ranking_with_evidence(
        invocation,
        clock,
        &cleanup_cx,
        crate::storage::LedgerAccess::ExistingOnly,
        location,
        &event,
        &[],
        None,
        &recording.attempts,
        Some(evidence),
    )
}

/// What a recorded event needs in order to attribute the provider cost it caused:
/// the attempts this invocation admitted, the request identity each stage actually
/// sent, and the single wall-clock reading their monotonic times convert against.
///
/// A cache-served invocation admits no attempt and produces no evidence, so a
/// follower reusing an owner's response cannot appear to have paid for it.
struct AttemptEvidence<'a> {
    attempts: Vec<&'a crate::jev::AttemptProvenance>,
    wide_fingerprint: String,
    rerank_fingerprint: Option<String>,
    entry_wall_clock_unix_ms: u64,
    /// Distinguishes this invocation's attempts from another invocation's under the
    /// same event. A duplicate delivery is deliberately the same event, so without
    /// this a repeat that paid again would collide with the first delivery's rows.
    invocation_token: String,
}

impl AttemptEvidence<'_> {
    fn rows(&self, owner_event_id: &str) -> Vec<crate::storage::NewProviderAttempt> {
        self.attempts
            .iter()
            .filter_map(|attempt| {
                let fingerprint = match attempt.stage {
                    RankingStage::Wide => Some(self.wide_fingerprint.as_str()),
                    RankingStage::Rerank => self.rerank_fingerprint.as_deref(),
                    // A breaker probe or an evaluation batch is not one of this
                    // event's ranking requests, so it has no fingerprint here to
                    // claim and no row to occupy.
                    RankingStage::Probe | RankingStage::Evaluation => None,
                }?;
                crate::storage::NewProviderAttempt::from_provenance(
                    owner_event_id,
                    &self.invocation_token,
                    fingerprint,
                    self.entry_wall_clock_unix_ms,
                    attempt,
                )
            })
            .collect()
    }
}

/// Collect admitted attempts using the same entry-clock accounting metadata as
/// the sending journal, so admission and settlement identify the same rows.
fn attempt_evidence<'a>(
    session: Option<&'a RetrySession<'_>>,
    wide_fingerprint: &RequestFingerprint,
    rerank_fingerprint: Option<&str>,
    clock: &EntryClock,
) -> Option<AttemptEvidence<'a>> {
    let session = session?;
    let attempts: Vec<_> = session.attempts().collect();
    if attempts.is_empty() {
        return None;
    }
    let entry_wall_clock_unix_ms = clock.entry_wall_clock_unix_ms();
    Some(AttemptEvidence {
        attempts,
        wide_fingerprint: wide_fingerprint.to_hex(),
        rerank_fingerprint: rerank_fingerprint.map(str::to_owned),
        entry_wall_clock_unix_ms,
        invocation_token: clock.invocation_row_mark(),
    })
}

/// Local advisory restrictions in force for this ranking. Model retrieval,
/// fit and shortlist misses deliberately do not make a historical alternative
/// ineligible for corrective feedback.
struct HistoricalEligibility {
    excluded: BTreeSet<SkillId>,
    snoozed: BTreeSet<SkillId>,
    already_loaded: BTreeSet<SkillId>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_ledger_record(
    gate: &EffectGate,
    ledger_dir: Option<&Path>,
    roster: &ResolvedRoster,
    eligibility: Option<&HistoricalEligibility>,
    context: &NormalizedContext,
    record_identity: &RankingRecordIdentity,
    decision: crate::storage::DecisionKind,
    reason: &str,
    mode_channel: &str,
    elapsed_ms: u64,
    metrics: &ExecutionMetrics,
    candidates: &[crate::storage::NewRankingCandidate],
    attempts: Option<&AttemptEvidence<'_>>,
) -> Option<PendingLedgerRecording> {
    if matches!(gate.ledger(), crate::privacy::StoreAccess::Disabled(_)) {
        return None;
    }
    let candidate_ids: BTreeSet<&str> = candidates.iter().map(|c| c.skill_id.as_str()).collect();
    let mut snapshot_members = Vec::with_capacity(roster.skills().len());
    for skill in roster.skills() {
        let rec = skill.record();
        // A provider option or explicit request names a binding, which can be
        // an alias rather than the record's arbitrary canonical file binding.
        // Preserve that observed identity as the judgment key for this event.
        let primary = skill
            .bindings()
            .iter()
            .find(|binding| candidate_ids.contains(binding.id.as_str()))
            .or_else(|| {
                skill.bindings().iter().find(|binding| {
                    matches!(binding.visibility, Visibility::Verified { .. })
                        && binding.restrictions.agent_invocable
                })
            })
            .or_else(|| skill.bindings().first())?;
        let contains = |ids: &BTreeSet<SkillId>| {
            ids.contains(&rec.id) || skill.bindings().iter().any(|b| ids.contains(&b.id))
        };
        let local_reason = match eligibility {
            Some(state) if contains(&state.snoozed) => Some("snoozed"),
            Some(state) if contains(&state.excluded) => Some("excluded"),
            Some(state) if contains(&state.already_loaded) => Some("already-loaded"),
            Some(_) => None,
            // Explicit resolution exits before advisory controls and loaded
            // evidence are assessed. Do not invent eligibility for that path.
            None => Some("eligibility-not-assessed"),
        };
        let exclusion_reason =
            |binding: &crate::roster::resolution::Binding| match &binding.visibility {
                Visibility::Shadowed { .. } => Some("shadowed"),
                Visibility::Ambiguous => Some("ambiguous"),
                Visibility::Unverified => Some("unverified"),
                Visibility::Verified { .. } if !binding.restrictions.agent_invocable => {
                    Some("not-agent-invocable")
                }
                Visibility::Verified { .. } => local_reason,
            };
        let primary_reason = exclusion_reason(primary);
        let mut aliases: Vec<_> = skill
            .bindings()
            .iter()
            .filter(|binding| binding.id != primary.id)
            .map(|binding| {
                let reason = exclusion_reason(binding);
                crate::storage::SnapshotAlias {
                    skill_id: binding.id.as_str().to_owned(),
                    invocation_name: binding.invocation.as_str().to_owned(),
                    source: binding.source.as_str().to_owned(),
                    eligible: reason.is_none(),
                    exclusion_reason: reason.map(str::to_owned),
                }
            })
            .collect();
        aliases.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
        snapshot_members.push(crate::storage::SnapshotMember {
            skill_id: primary.id.as_str().to_owned(),
            invocation_name: Some(primary.invocation.as_str().to_owned()),
            content_hash: Some(rec.source_content.as_str().to_owned()),
            source: primary.source.as_str().to_owned(),
            eligible: primary_reason.is_none(),
            exclusion_reason: primary_reason.map(str::to_owned),
            aliases,
        });
    }
    snapshot_members.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));

    let members_json = match serde_json::to_string(&snapshot_members) {
        Ok(j) => j,
        Err(_) => return None,
    };

    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let adapter = context.harness.as_str();
    // Identical disk rosters may have different exclusions, snoozes or loaded
    // evidence in two turns. Include the actual recorded eligibility in the
    // immutable snapshot identity so neither turn overwrites the other's facts.
    let membership_identity = format!(
        "eligibility-v1:{}:{}:{}",
        crate::roster::evidence::snapshot_id(roster).as_str(),
        if roster.is_partial() {
            "partial"
        } else {
            "complete"
        },
        ContentHash::from_bytes(members_json.as_bytes()).as_str(),
    );
    let snapshot_id = crate::storage::NewRosterSnapshot::scoped_id(
        &record_identity.workspace_root,
        adapter,
        &membership_identity,
    );
    let total_candidates = snapshot_members.len() as u64;
    let eligible_candidates = snapshot_members.iter().filter(|m| m.eligible).count() as u64;

    let snapshot = crate::storage::NewRosterSnapshot {
        snapshot_id: snapshot_id.clone(),
        workspace_root: record_identity.workspace_root.clone(),
        adapter: adapter.to_string(),
        total_candidates,
        eligible_candidates,
        membership_coverage: if roster.is_partial() {
            crate::storage::MembershipCoverage::Partial
        } else {
            crate::storage::MembershipCoverage::Complete
        },
        members_json,
        created_at_unix_ms: now_unix_ms,
    };

    let event_id = record_identity.event_id.clone();

    // Built against the id this event is about to be written under, so cost cannot
    // be attributed to an event that does not exist.
    let attempt_rows = attempts
        .map(|evidence| evidence.rows(&event_id))
        .unwrap_or_default();

    let event = crate::storage::NewRankingEvent {
        event_id,
        verified_delivery_key: None,
        workspace_root: record_identity.workspace_root.clone(),
        session_id: record_identity.session_id.clone(),
        agent_branch: context
            .branch_id
            .as_ref()
            .map(|b| b.as_str().to_string())
            .unwrap_or_else(|| "main".to_string()),
        mode_channel: mode_channel.to_string(),
        policy_version: "ranking-v1".to_string(),
        schema_version: SCHEMA_VERSION as u32,
        decision,
        reason: reason.to_string(),
        exposure_state: crate::storage::ExposureState::Prepared,
        elapsed_ms,
        created_at_unix_ms: now_unix_ms,
        input_tokens: if metrics.input_tokens > 0 {
            Some(metrics.input_tokens)
        } else {
            None
        },
        output_tokens: if metrics.output_tokens > 0 {
            Some(metrics.output_tokens)
        } else {
            None
        },
        snapshot_id: Some(snapshot_id),
    };

    let location = match ledger_dir {
        Some(dir) => crate::storage::LedgerLocation::Directory(dir.to_path_buf()),
        None => crate::storage::LedgerLocation::Platform,
    };

    Some(PendingLedgerRecording {
        location,
        event,
        candidates: candidates.to_vec(),
        snapshot,
        attempts: attempt_rows,
    })
}

fn build_abstain_document(
    reason: &str,
    context: &NormalizedContext,
    record_identity: &RankingRecordIdentity,
    roster: &ResolvedRoster,
    elapsed_ms: u64,
    dry_run: Option<Value>,
    evaluated: &Evaluated,
) -> OutputDocument {
    let quality = &evaluated.quality;
    let (warnings, warnings_omitted) = roster_warnings(roster, evaluated.source_warning.as_ref());
    let event_id = record_identity.event_id.as_str();

    let mut val = json!({
        "schema_version": SCHEMA_VERSION,
        "event_id": event_id,
        "decision": "abstain",
        "reason": reason,
        "harness": context.harness.as_str(),
        "context_quality": quality.summary(),
        "quality": quality.flags(),
        "roster": {
            "total": roster.skills().len(),
            "eligible": evaluated.eligible,
            "wide_candidates": evaluated.wide,
            "shortlist": evaluated.shortlist,
            "partial": roster.is_partial(),
            "retrieval": evaluated.retrieval(),
            "provenance": {
                "snapshot_id": crate::roster::evidence::snapshot_id(roster).as_str(),
                "policy_version": "ranking-v1",
                "wide_set_id": evaluated.wide_set_id.as_ref().map(ContentHash::as_str),
                "rerank_set_id": evaluated.rerank_set_id.as_ref().map(ContentHash::as_str),
            }
        },
        "needs_skill": evaluated.needs_skill,
        "choice_confidence": evaluated.choice_confidence,
        "none_probability": evaluated.none_probability,
        "phase": evaluated.phase,
        "skills": [],
        "omitted_rank_mass": null,
        "cache": evaluated.cache(),
        "model": evaluated.model(),
        "usage": evaluated.usage(),
        "persistence": evaluated.persistence(),
        "warnings": warnings,
        "warnings_omitted": warnings_omitted,
        "elapsed_ms": elapsed_ms,
    });

    if let Some(dr) = dry_run {
        val["dry_run"] = dr;
    }

    OutputDocument::from_value(val).expect("valid abstain document")
}

#[allow(clippy::too_many_arguments)]
fn build_ranked_document(
    eligible: &[Eligible<'_>],
    ranking: &Ranking,
    shortlisted: &[wide::Shortlisted<'_>],
    wide_outcome: &WideOutcome<'_>,
    rerank_outcome: &RerankOutcome<'_>,
    context: &NormalizedContext,
    record_identity: &RankingRecordIdentity,
    roster: &ResolvedRoster,
    evaluated: &Evaluated,
    elapsed_ms: u64,
) -> Result<OutputDocument, PipelineFailure> {
    let quality = &evaluated.quality;
    let (warnings, warnings_omitted) = roster_warnings(roster, evaluated.source_warning.as_ref());
    let mut skill_values = Vec::new();
    for (i, scored) in ranking.returned.iter().enumerate() {
        let el = &eligible[scored.index];
        let wide_prob = shortlisted
            .iter()
            .find(|s| s.skill.binding.id == el.skill.binding.id)
            .map(|s| s.wide_probability)
            .unwrap_or(0.0);

        let rec = el.skill.record;
        let path_str = match &rec.target {
            LoadTarget::File(p) => p.as_path().display().to_string(),
            LoadTarget::Harness(h) => h.as_str().to_string(),
        };

        skill_values.push(json!({
            "rank": i + 1,
            "skill_id": el.skill.binding.id.as_str(),
            "name": rec.display_name.as_str(),
            "invocation_name": el.skill.binding.invocation.as_str(),
            "rank_score": scored.rank_score,
            "rerank_probability": el.rerank,
            "wide_probability": wide_prob,
            "fits": el.fit,
            "path": path_str,
            "content_hash": rec.source_content.as_str(),
            "visibility": visibility_label(&el.skill.binding.visibility),
        }));
    }

    let event_id = record_identity.event_id.as_str();

    let val = json!({
        "schema_version": SCHEMA_VERSION,
        "event_id": event_id,
        "decision": "ranked",
        "reason": "eligible-candidates",
        "harness": context.harness.as_str(),
        "context_quality": quality.summary(),
        "quality": quality.flags(),
        "roster": {
            "total": roster.skills().len(),
            "eligible": evaluated.eligible,
            "wide_candidates": evaluated.wide,
            "shortlist": evaluated.shortlist,
            "partial": roster.is_partial(),
            "retrieval": evaluated.retrieval(),
            "provenance": {
                "snapshot_id": crate::roster::evidence::snapshot_id(roster).as_str(),
                "policy_version": "ranking-v1",
                "wide_set_id": evaluated.wide_set_id.as_ref().map(ContentHash::as_str),
                "rerank_set_id": evaluated.rerank_set_id.as_ref().map(ContentHash::as_str),
            }
        },
        "needs_skill": wide_outcome.needs_skill,
        "choice_confidence": rerank_outcome.choice_confidence,
        "none_probability": rerank_outcome.none_probability,
        "phase": dominant_phase(&wide_outcome.phase).unwrap_or("other"),
        "skills": skill_values,
        "omitted_rank_mass": ranking.omitted_mass,
        "cache": evaluated.cache(),
        "model": evaluated.model(),
        "usage": evaluated.usage(),
        "persistence": evaluated.persistence(),
        "warnings": warnings,
        "warnings_omitted": warnings_omitted,
        "elapsed_ms": elapsed_ms,
    });

    OutputDocument::from_value(val).map_err(|e| {
        failure(
            ErrorKind::InvalidProviderResponse,
            format!("Output contract validation failed: {e:?}"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn generate_trace(
    args: &RankArgs,
    roster: &ResolvedRoster,
    query_scope: &TraceQueryScope<'_>,
    policy: Option<&PolicyView<'_>>,
    retrieval: &RetrievalView<'_>,
    wide_outcome: Option<&WideOutcome<'_>>,
    gate_threshold: f64,
    rerank_outcome: Option<&RerankOutcome<'_>>,
    fits_threshold: f64,
    evaluation: Option<&Evaluation<'_>>,
    ranking: Option<&Ranking>,
    publication_passed: bool,
) -> Result<Option<Value>, PipelineFailure> {
    if !args.explain && args.why_not.is_none() {
        return Ok(None);
    }

    let mut targets: Vec<SkillId> = Vec::new();
    if let Some(target) = &args.why_not {
        targets.push(target.clone());
    } else {
        if let Some(r) = ranking
            && let Some(eval) = evaluation
        {
            for scored in &r.returned {
                let id = eval.eligible[scored.index].skill.binding.id.clone();
                if !targets.contains(&id) {
                    targets.push(id);
                }
            }
        }
        if let Some(wo) = wide_outcome
            && let WideDecision::Shortlist(ref list) = wo.decision
        {
            for s in list {
                let id = s.skill.binding.id.clone();
                if !targets.contains(&id) && targets.len() < 16 {
                    targets.push(id);
                }
            }
        }
        if targets.is_empty() {
            for s in roster.skills() {
                for b in s.bindings() {
                    if !targets.contains(&b.id) && targets.len() < 16 {
                        targets.push(b.id.clone());
                    }
                }
            }
        }
    }

    let mut entries = Vec::new();
    for target in &targets {
        let skill_entries = compute_stage_trace(
            target,
            roster,
            policy,
            retrieval,
            wide_outcome,
            gate_threshold,
            rerank_outcome,
            fits_threshold,
            evaluation,
            ranking,
            publication_passed,
        );
        entries.extend(skill_entries);
    }

    let eval_hash = crate::output::compute_entries_hash(&entries);
    let mut scope = query_scope.clone();
    scope.evaluation_hash = Some(eval_hash);
    let query_id = scope.compute_id();

    let snapshot_id = crate::roster::evidence::snapshot_id(roster);
    trace_page(args.cursor.as_ref(), snapshot_id, query_id, entries)
}

/// Explicit resolution bypasses advisory admission and every inference stage.
/// Its trace must come from the resolved targets, not a hypothetical advisory
/// run (which would reject manual-only skills the user is allowed to request).
fn generate_explicit_trace(
    args: &RankArgs,
    roster: &ResolvedRoster,
    query_scope: &TraceQueryScope<'_>,
    resolved: &[ResolvedExplicitSkill],
) -> Result<Option<Value>, PipelineFailure> {
    if !args.explain && args.why_not.is_none() {
        return Ok(None);
    }
    let targets: Vec<&SkillId> = match &args.why_not {
        Some(target) => vec![target],
        None => resolved.iter().map(|skill| &skill.id).collect(),
    };
    let mut entries = Vec::new();
    for target in targets {
        let resolution = match roster.exact_id(target) {
            ExactResolution::Missing => roster.exact_name(target.as_str()),
            other => other,
        };
        let selected = match resolution {
            ExactResolution::Resolved { id, .. } => resolved.iter().any(|skill| &skill.id == id),
            _ => false,
        };
        let present = selected
            || roster.skills().iter().any(|skill| {
                skill.record().id == *target
                    || skill.bindings().iter().any(|binding| {
                        binding.id == *target || binding.invocation.as_str() == target.as_str()
                    })
            });
        entries.push(if present {
            TraceEntry::passed(
                target.clone(),
                TraceStage::Discovery,
                "discovered",
                None,
                None,
            )
        } else {
            TraceEntry::not_in_snapshot(target.clone())
        });
        for stage in &TraceStage::ALL[1..] {
            let reason = if selected {
                match stage {
                    TraceStage::Visibility => Some("explicit-invocation-permitted"),
                    TraceStage::LocalPolicy => Some("explicit-requirement-resolved"),
                    // This is the prepared decision, not proof of stdout delivery.
                    TraceStage::Publication => Some("explicit-ready-for-publication"),
                    _ => None,
                }
            } else {
                None
            };
            entries.push(match reason {
                Some(reason) => TraceEntry::passed(target.clone(), *stage, reason, None, None),
                None => TraceEntry::not_evaluated(target.clone(), *stage),
            });
        }
    }
    let eval_hash = crate::output::compute_entries_hash(&entries);
    let mut scope = query_scope.clone();
    scope.evaluation_hash = Some(eval_hash);
    let query_id = scope.compute_id();

    let snapshot_id = crate::roster::evidence::snapshot_id(roster);
    trace_page(args.cursor.as_ref(), snapshot_id, query_id, entries)
}

fn trace_page(
    cursor: Option<&TraceCursor>,
    snapshot_id: ContentHash,
    query_id: ContentHash,
    entries: Vec<TraceEntry>,
) -> Result<Option<Value>, PipelineFailure> {
    let total = entries.len() as u64;

    let offset = match cursor {
        Some(c) => match c.resume(&snapshot_id, &query_id, total) {
            Ok(off) => off as usize,
            Err(ContractError::SnapshotChanged) => {
                return Err(failure(
                    ErrorKind::RosterChanged,
                    "The roster or query changed between trace pages.",
                ));
            }
            Err(ContractError::UnsupportedVersion) => {
                return Err(failure(
                    ErrorKind::InvalidUsage,
                    "Unsupported trace cursor schema version.",
                ));
            }
            Err(ContractError::InvalidField) | Err(_) => {
                return Err(failure(
                    ErrorKind::InvalidUsage,
                    "Cursor offset exceeds total trace entries.",
                ));
            }
        },
        None => 0,
    };

    let start = offset;
    let end = (start + crate::output::MAX_TRACE_PAGE_ITEMS).min(entries.len());
    let page_entries = if start <= entries.len() {
        entries[start..end].to_vec()
    } else {
        Vec::new()
    };
    let next_offset = if end < entries.len() {
        Some(end as u64)
    } else {
        None
    };

    let next_cursor = next_offset.map(|off| {
        TraceCursor {
            schema_version: SCHEMA_VERSION,
            snapshot_id: snapshot_id.clone(),
            query_id: query_id.clone(),
            offset: off,
        }
        .to_token()
    });

    let trace_cursor = TraceCursor {
        schema_version: SCHEMA_VERSION,
        snapshot_id,
        query_id,
        offset: start as u64,
    };

    let stage_trace = StageTrace {
        cursor: trace_cursor,
        total,
        next_offset,
        next_cursor,
        entries: page_entries,
    };

    serde_json::to_value(stage_trace).map(Some).map_err(|e| {
        failure(
            ErrorKind::OutputLimit,
            format!("Trace serialization error: {e:?}"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn compute_stage_trace(
    target: &SkillId,
    roster: &ResolvedRoster,
    policy: Option<&PolicyView<'_>>,
    retrieval: &RetrievalView<'_>,
    wide_outcome: Option<&WideOutcome<'_>>,
    gate_threshold: f64,
    rerank_outcome: Option<&RerankOutcome<'_>>,
    fits_threshold: f64,
    evaluation: Option<&Evaluation<'_>>,
    ranking: Option<&Ranking>,
    publication_passed: bool,
) -> Vec<TraceEntry> {
    let mut entries = Vec::with_capacity(8);

    // 1. discovery
    let matching_skill = roster.skills().iter().find(|s| {
        s.bindings().iter().any(|b| {
            &b.id == target || b.invocation.as_str() == target.as_str() || s.record().id == *target
        })
    });

    if matching_skill.is_none() {
        entries.push(TraceEntry::not_in_snapshot(target.clone()));
        for stage in &TraceStage::ALL[1..] {
            entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
        }
        return entries;
    }

    entries.push(TraceEntry::passed(
        target.clone(),
        TraceStage::Discovery,
        "discovered",
        None,
        None,
    ));

    // 2. visibility
    let exact_res = match roster.exact_id(target) {
        ExactResolution::Missing => roster.exact_name(target.as_str()),
        other => other,
    };
    match exact_res {
        ExactResolution::Missing => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Visibility,
                "missing",
                None,
                None,
                Some("inspect-roster".into()),
            ));
            for stage in &TraceStage::ALL[2..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        ExactResolution::Shadowed => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Visibility,
                "shadowed",
                None,
                None,
                Some("inspect-precedence".into()),
            ));
            for stage in &TraceStage::ALL[2..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        ExactResolution::Ambiguous => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Visibility,
                "ambiguous",
                None,
                None,
                Some("inspect-precedence".into()),
            ));
            for stage in &TraceStage::ALL[2..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        ExactResolution::Unverified => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Visibility,
                "unverified",
                None,
                None,
                Some("verify-adapter-visibility".into()),
            ));
            for stage in &TraceStage::ALL[2..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        ExactResolution::Forbidden => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Visibility,
                "forbidden",
                None,
                None,
                Some("check-invocation-restrictions".into()),
            ));
            for stage in &TraceStage::ALL[2..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        ExactResolution::Resolved { kind, .. } => match kind {
            InvocationKind::Forbidden => {
                entries.push(TraceEntry::excluded(
                    target.clone(),
                    TraceStage::Visibility,
                    "forbidden",
                    None,
                    None,
                    Some("check-invocation-restrictions".into()),
                ));
                for stage in &TraceStage::ALL[2..] {
                    entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
                }
                return entries;
            }
            InvocationKind::ManualOnly => {
                entries.push(TraceEntry::excluded(
                    target.clone(),
                    TraceStage::Visibility,
                    "manual-only",
                    None,
                    None,
                    Some("request-explicitly".into()),
                ));
                for stage in &TraceStage::ALL[2..] {
                    entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
                }
                return entries;
            }
            InvocationKind::Agent => {
                entries.push(TraceEntry::passed(
                    target.clone(),
                    TraceStage::Visibility,
                    "verified",
                    None,
                    None,
                ));
            }
        },
    }

    // 3. local-policy
    let siblings: Vec<SkillId> = if let Some(sk) = matching_skill {
        sk.bindings().iter().map(|b| b.id.clone()).collect()
    } else {
        vec![target.clone()]
    };

    if let Some(pv) = policy {
        let is_excluded =
            siblings.iter().any(|id| pv.excluded.contains(id)) || pv.excluded.contains(target);
        let is_snoozed =
            siblings.iter().any(|id| pv.snoozed.contains(id)) || pv.snoozed.contains(target);
        let is_loaded = siblings.iter().any(|id| pv.already_loaded.contains(id))
            || pv.already_loaded.contains(target);
        if is_excluded || is_snoozed {
            let (reason, hint) = if is_excluded {
                ("excluded", "review-exclusions")
            } else {
                ("snoozed", "review-snoozes")
            };
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::LocalPolicy,
                reason,
                None,
                None,
                Some(hint.into()),
            ));
            for stage in &TraceStage::ALL[3..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        } else if is_loaded {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::LocalPolicy,
                "already-loaded",
                None,
                None,
                None,
            ));
            for stage in &TraceStage::ALL[3..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        } else {
            entries.push(TraceEntry::passed(
                target.clone(),
                TraceStage::LocalPolicy,
                "policy-admitted",
                None,
                None,
            ));
        }
    } else {
        entries.push(TraceEntry::not_evaluated(
            target.clone(),
            TraceStage::LocalPolicy,
        ));
    }

    // 4. quill-admission
    match retrieval {
        RetrievalView::Admitted { ids, .. } => {
            let admitted = siblings.iter().any(|id| ids.contains(id)) || ids.contains(target);
            if admitted {
                entries.push(TraceEntry::passed(
                    target.clone(),
                    TraceStage::QuillAdmission,
                    "quill-admitted",
                    None,
                    None,
                ));
            } else {
                entries.push(TraceEntry::excluded(
                    target.clone(),
                    TraceStage::QuillAdmission,
                    "not-retrieved",
                    None,
                    None,
                    Some("refine-request".into()),
                ));
                for stage in &TraceStage::ALL[4..] {
                    entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
                }
                return entries;
            }
        }
        RetrievalView::Empty => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::QuillAdmission,
                "retrieval-empty",
                None,
                None,
                Some("refine-request".into()),
            ));
            for stage in &TraceStage::ALL[4..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        RetrievalView::NotEvaluated => {
            entries.push(TraceEntry::passed(
                target.clone(),
                TraceStage::QuillAdmission,
                "full-roster",
                None,
                None,
            ));
        }
        RetrievalView::Failed => {
            entries.push(TraceEntry::not_evaluated(
                target.clone(),
                TraceStage::QuillAdmission,
            ));
            for stage in &TraceStage::ALL[4..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
    }

    // 5. wide-shortlist
    let Some(wo) = wide_outcome else {
        for stage in &TraceStage::ALL[4..] {
            entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
        }
        return entries;
    };

    match &wo.decision {
        WideDecision::LowNeed => {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::WideShortlist,
                "gate-not-met",
                Some(wo.needs_skill),
                Some(gate_threshold),
                Some("refine-request".into()),
            ));
            for stage in &TraceStage::ALL[5..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        }
        WideDecision::Shortlist(list) => {
            // The gate applies to the turn's need for a skill. Individual skills
            // compete against the lowest retained probability, with ID order
            // breaking ties at that boundary.
            let cutoff = list.last().map(|item| item.wide_probability);
            if let Some(item) = list
                .iter()
                .find(|s| siblings.contains(&s.skill.binding.id) || &s.skill.binding.id == target)
            {
                entries.push(TraceEntry::passed(
                    target.clone(),
                    TraceStage::WideShortlist,
                    "shortlisted",
                    Some(item.wide_probability),
                    cutoff,
                ));
            } else {
                entries.push(TraceEntry::excluded(
                    target.clone(),
                    TraceStage::WideShortlist,
                    "shortlist-overflow",
                    None,
                    cutoff,
                    Some("refine-request".into()),
                ));
                for stage in &TraceStage::ALL[5..] {
                    entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
                }
                return entries;
            }
        }
    }

    // 6. fit-none
    let Some(ro) = rerank_outcome else {
        for stage in &TraceStage::ALL[5..] {
            entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
        }
        return entries;
    };

    let estimates = ro.estimates();
    let est_entry = siblings
        .iter()
        .find_map(|id| estimates.get(id))
        .or_else(|| estimates.get(target));

    if let Some(est) = est_entry {
        if est.fit < fits_threshold {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::FitNone,
                "fit-below-threshold",
                Some(est.fit),
                Some(fits_threshold),
                Some("refine-request".into()),
            ));
            for stage in &TraceStage::ALL[6..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        } else if est.rerank <= ro.none_probability {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::FitNone,
                "none-won",
                Some(est.rerank),
                Some(ro.none_probability),
                Some("refine-request".into()),
            ));
            for stage in &TraceStage::ALL[6..] {
                entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
            }
            return entries;
        } else {
            entries.push(TraceEntry::passed(
                target.clone(),
                TraceStage::FitNone,
                "fit-eligible",
                Some(est.fit),
                Some(fits_threshold),
            ));
        }
    } else {
        entries.push(TraceEntry::not_evaluated(
            target.clone(),
            TraceStage::FitNone,
        ));
        for stage in &TraceStage::ALL[6..] {
            entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
        }
        return entries;
    }

    // 7. ordering
    let Some(r) = ranking else {
        for stage in &TraceStage::ALL[6..] {
            entries.push(TraceEntry::not_evaluated(target.clone(), *stage));
        }
        return entries;
    };

    if let Some(eval) = evaluation {
        if let Some(scored) = r.returned.iter().find(|s| {
            let id = &eval.eligible[s.index].skill.binding.id;
            siblings.contains(id) || id == target
        }) {
            entries.push(TraceEntry::passed(
                target.clone(),
                TraceStage::Ordering,
                "top-k-selected",
                Some(scored.rank_score),
                None,
            ));
        } else {
            entries.push(TraceEntry::excluded(
                target.clone(),
                TraceStage::Ordering,
                "below-top-k",
                None,
                None,
                Some("refine-request".into()),
            ));
            entries.push(TraceEntry::not_evaluated(
                target.clone(),
                TraceStage::Publication,
            ));
            return entries;
        }
    } else {
        entries.push(TraceEntry::not_evaluated(
            target.clone(),
            TraceStage::Ordering,
        ));
        entries.push(TraceEntry::not_evaluated(
            target.clone(),
            TraceStage::Publication,
        ));
        return entries;
    }

    // 8. publication
    if publication_passed {
        entries.push(TraceEntry::passed(
            target.clone(),
            TraceStage::Publication,
            "published",
            None,
            None,
        ));
    } else {
        entries.push(TraceEntry::excluded(
            target.clone(),
            TraceStage::Publication,
            "revalidation-failed",
            None,
            None,
            Some("inspect-roster".into()),
        ));
    }

    entries
}

fn frozen_members(roster: &ResolvedRoster, admitted: &BTreeSet<&SkillId>) -> Vec<FrozenMember> {
    roster
        .skills()
        .iter()
        .flat_map(|s| {
            s.bindings().iter().map(move |binding| FrozenMember {
                skill_id: binding.id.as_str().into(),
                content_hash: s.record().source_content.as_str().into(),
                visibility: visibility_label(&binding.visibility).into(),
                pre_fit_eligible: admitted.contains(&binding.id),
            })
        })
        .collect()
}

#[cfg(test)]
mod live_tui_scope_tests {
    use super::*;

    #[test]
    fn publication_channels_have_distinct_stable_event_identities() {
        let identity = || RankingRecordIdentity {
            workspace_root: "/synthetic/workspace".into(),
            event_id: "original-source-event".into(),
            session_id: "existing-session-namespace".into(),
        };
        let mut distinct = BTreeSet::new();
        for channel in ["cli", "shadow", "advisory-hook", "tui"] {
            let first = identity().with_channel(channel);
            let repeated = identity().with_channel(channel);
            assert_eq!(first.event_id, repeated.event_id);
            if channel == "cli" {
                assert_eq!(first.event_id, identity().event_id);
            } else {
                assert_ne!(first.event_id, identity().event_id);
            }
            if channel == "tui" {
                assert!(first.event_id.starts_with("tui-event-v1-"));
            } else if channel != "cli" {
                assert!(first.event_id.starts_with("channel-event-v1-"));
            }
            assert_eq!(first.workspace_root, identity().workspace_root);
            assert_eq!(first.session_id, identity().session_id);
            let mut different = identity();
            different.event_id = "another-source-event".into();
            assert_ne!(first.event_id, different.with_channel(channel).event_id);
            assert!(distinct.insert(first.event_id));
        }
    }

    fn context_value() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/normalized-context.v1.json")).unwrap()
    }

    fn context(value: &Value) -> NormalizedContext {
        crate::context::parse_normalized_context(&serde_json::to_vec(value).unwrap()).unwrap()
    }

    fn source() -> SourceTarget {
        SourceTarget::NormalizedFile(crate::roster::LocalPath::new("context.json"))
    }

    #[test]
    fn scope_pins_private_attribution_but_allows_requests_and_compaction_to_advance() {
        let value = context_value();
        let workspace = Path::new("/synthetic/workspace");
        let original = TuiScope::from_context(&context(&value), &source(), workspace).unwrap();
        for field in [
            "workspace_root",
            "harness",
            "producer_id",
            "session_id",
            "agent_id",
            "branch_id",
        ] {
            let mut changed = value.clone();
            changed[field] = json!("different-attribution");
            assert_ne!(
                original,
                TuiScope::from_context(&context(&changed), &source(), workspace).unwrap(),
                "changing {field} must leave the pinned scope"
            );
        }
        assert_ne!(
            original,
            TuiScope::from_context(&context(&value), &source(), Path::new("/other/workspace"))
                .unwrap()
        );
        assert_ne!(
            original,
            TuiScope::from_context(
                &context(&value),
                &SourceTarget::PiTranscript(crate::roster::LocalPath::new("context.json")),
                workspace
            )
            .unwrap()
        );
        let mut next_turn = value;
        next_turn["current_request"]["event_id"] = json!("request-next");
        next_turn["current_request"]["text"] = json!("Inspect the next failing test.");
        next_turn["context_epoch"] = json!("compacted-next");
        assert_eq!(
            original,
            TuiScope::from_context(&context(&next_turn), &source(), workspace).unwrap()
        );
    }

    #[test]
    fn unidentified_sessions_and_nonrepeatable_sources_cannot_create_a_scope() {
        let mut value = context_value();
        value["session_id"] = Value::Null;
        assert_eq!(
            TuiScope::from_context(&context(&value), &source(), Path::new("/workspace"))
                .unwrap_err()
                .1,
            "insufficient-context"
        );
        assert_eq!(
            TuiScope::from_context(
                &context(&context_value()),
                &SourceTarget::NormalizedStdin,
                Path::new("/workspace")
            )
            .unwrap_err()
            .1,
            "invalid-usage"
        );
    }

    #[test]
    fn first_scope_survives_pre_admission_failure_and_rejects_later_source_drift() {
        use crate::effects::Scope;
        use crate::limits::DurationMillis;
        use crate::privacy::EffectFlags;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-live-scope-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source_path = root.join("context.json");
        let mut value = context_value();
        value["workspace_root"] = json!(root.to_string_lossy());
        let expected = TuiScope::from_context(&context(&value), &source(), &root).unwrap();
        std::fs::write(&source_path, serde_json::to_vec(&value).unwrap()).unwrap();
        let binding = TuiScopeBinding::default();
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 10_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let args = RankArgs {
            workspace: root.clone(),
            user_config_root: None,
            home: None,
            cache_dir: None,
            ledger_dir: None,
            sources: ConfigSources::default(),
            gate: EffectGate::new(
                EffectFlags {
                    offline: true,
                    no_cache: true,
                    no_ledger: true,
                    no_persist: true,
                    ..EffectFlags::default()
                },
                Scope::Rank,
            )
            .unwrap(),
            source_options: SourceOptions {
                context: Some(crate::roster::LocalPath::new(source_path.clone())),
                ..SourceOptions::default()
            },
            require_skills: Vec::new(),
            shortlist_ids: Vec::new(),
            // A roster failure follows source parsing but precedes the full
            // admission snapshot: it returns Err without a PipelineOutcome.
            roster_file: Some(root.join("must-not-read-roster.json")),
            explain: false,
            why_not: None,
            cursor: None,
            output_json: true,
            output_table: false,
            dry_run: false,
            save_case: None,
        };
        let first = invocation.runtime().block_on(execute_pipeline_for_tui(
            &invocation,
            &cx,
            args.clone(),
            None,
            &binding,
        ));
        assert!(invocation.shutdown());
        assert!(first.is_err());
        assert_eq!(binding.snapshot(), Some(expected));

        // The first result never reached the coordinator, but the binding
        // still prevents a later refresh from sending a different session.
        value["session_id"] = json!("foreign-session");
        std::fs::write(&source_path, serde_json::to_vec(&value).unwrap()).unwrap();
        let clock = EntryClock::capture_with(
            DurationMillis::new("test", 10_000, 30_000).unwrap(),
            DurationMillis::new("cleanup", 500, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let failure = invocation
            .runtime()
            .block_on(execute_pipeline_for_tui(
                &invocation,
                &cx,
                args,
                None,
                &binding,
            ))
            .err()
            .expect("a foreign source must not be admitted");
        assert!(invocation.shutdown());
        assert_eq!(failure.1, "superseded");
        assert!(!failure.2.contains("foreign-session"));
    }
}

#[cfg(test)]
mod roster_load_evidence_tests {
    use super::{
        RosterSkillResolver, SimpleSkillResolver, SkillEvidenceResolver, SkillMatch,
        preferred_advisory_binding, resolve_loaded_reference_aliases,
        skill_evidence_resolver_from_roster,
    };
    use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots};
    use crate::context::tool::{extract_load_observations, extract_loaded_skill_records};
    use crate::context::{
        EventKind, LoadState, NormalizedEvent, PrivateText, Role, SkillUsageKind, ToolEvent,
        ToolStatus,
    };
    use crate::identity::{
        ContentHash, ContextEpoch, EventId, HarnessId, LogicalSkillKey, SessionIdentity, SkillId,
        SourceId, SourceProvenance,
    };
    use crate::roster::resolution::{BindingSpec, ExactResolution, ResolvedRoster, SkillEntry};
    use crate::roster::{InvocationName, InvocationRestrictions, Visibility};
    use crate::runtime::ProcessInvocation;
    use std::path::{Path, PathBuf};

    const SOURCE: &str = "---\nname: docs\nusage: reference\n---\nComplete static reference.\nExample diagnostic: error: missing symbol\n";

    fn resolver() -> RosterSkillResolver {
        let mut inner = SimpleSkillResolver::new();
        let matched = SkillMatch {
            skill_id: SkillId::new("docs").unwrap(),
            usage_kind: SkillUsageKind::Reference,
            source_content: Some(ContentHash::from_bytes(SOURCE.as_bytes())),
            rendered_content: None,
            has_dynamic_arguments: false,
            turn_scoped: false,
        };
        inner.register_tool("docs", matched.clone());
        inner.register_path("/skills/docs/SKILL.md", matched);
        RosterSkillResolver {
            resolver: inner,
            native_pi_file_versions: Default::default(),
        }
    }

    fn event(result: Option<&str>, status: ToolStatus) -> NormalizedEvent {
        NormalizedEvent {
            event_id: Some(EventId::new("load").unwrap()),
            parent_id: None,
            turn_id: None,
            agent_id: None,
            branch_id: None,
            role: Role::Assistant,
            kind: EventKind::ToolInvocation,
            timestamp_unix_ms: None,
            text: PrivateText::new(""),
            tool: Some(ToolEvent {
                call_id: None,
                name: PrivateText::new("Skill"),
                status,
                arguments: Some(PrivateText::new(r#"{"skill":"docs"}"#)),
                result: result.map(PrivateText::new),
            }),
        }
    }

    fn identity() -> SessionIdentity {
        SessionIdentity {
            source: SourceProvenance::Normalized {
                producer: None,
                harness: HarnessId::new("claude_code").unwrap(),
                schema_version: 1,
            },
            workspace: None,
            session: None,
            agent: None,
            branch: None,
            epoch: None,
        }
    }

    fn files() -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-resolved-load-evidence-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        std::fs::write(root.join("first.md"), SOURCE).unwrap();
        std::fs::write(root.join("second.md"), SOURCE).unwrap();
        root
    }

    fn binding(file: &str, name: &str, priority: i32) -> BindingSpec {
        BindingSpec {
            source: SourceId::new("load-evidence-test").unwrap(),
            logical_key: LogicalSkillKey::new(file).unwrap(),
            invocation: InvocationName::new(name).unwrap(),
            priority: Some(priority),
            visibility: Visibility::Verified {
                contract_version: "load-evidence-test-v1".into(),
            },
            restrictions: InvocationRestrictions {
                agent_invocable: true,
                user_invocable: true,
            },
        }
    }

    fn roster(root: &Path, specs: Vec<BindingSpec>, inv: &ProcessInvocation) -> ResolvedRoster {
        let roots = AuthorizedRoots::single(AuthorizedRoot::open_absolute(root).unwrap());
        let entries = specs
            .into_iter()
            .map(|spec| {
                let read = roots
                    .read_bounded(
                        0,
                        Path::new(spec.logical_key.as_str()),
                        crate::limits::SKILL_FILE_BYTES,
                    )
                    .unwrap();
                SkillEntry::from_read(spec, read).unwrap()
            })
            .collect();
        ResolvedRoster::resolve(entries, false, &inv.request_cx().unwrap(), &inv.clock()).unwrap()
    }

    #[test]
    fn callable_evidence_obeys_precedence_regardless_of_roster_iteration_order() {
        let root = files();
        let inv = ProcessInvocation::enter().unwrap();
        for (first, second) in [(2, 1), (1, 2), (1, 1)] {
            let roster = roster(
                &root,
                vec![
                    binding("first.md", "docs", first),
                    binding("second.md", "docs", second),
                ],
                &inv,
            );
            let resolver = skill_evidence_resolver_from_roster(&roster, false);
            let matched =
                resolver.resolve_tool_result("Skill", Some(r#"{"skill":"docs"}"#), Some(SOURCE));
            if let ExactResolution::Resolved { id, .. } = roster.exact_name("docs") {
                let matched = matched.unwrap();
                assert_eq!(&matched.skill_id, id);
                assert_eq!(
                    matched.source_content,
                    Some(ContentHash::from_bytes(SOURCE.as_bytes()))
                );
            } else {
                assert!(matched.is_none(), "a tied name is not observable by name");
            }
        }
        let mut unverified = binding("first.md", "docs", 1);
        unverified.visibility = Visibility::Unverified;
        let roster = roster(&root, vec![unverified], &inv);
        let resolver = skill_evidence_resolver_from_roster(&roster, false);
        assert!(
            resolver
                .resolve_tool("Skill", Some(r#"{"skill":"docs"}"#))
                .is_none()
        );
        assert!(
            resolver
                .resolve_file_read(root.join("first.md").to_str().unwrap())
                .is_some()
        );
        assert!(inv.shutdown());
    }

    #[test]
    fn a_manual_canonical_alias_preserves_observation_identity_and_reference_proof() {
        let root = files();
        std::fs::hard_link(root.join("first.md"), root.join("alias.md")).unwrap();
        let mut specs = vec![
            binding("first.md", "first", 1),
            binding("alias.md", "alias", 1),
        ];
        specs.sort_by_key(|spec| SkillId::from_source(&spec.source, &spec.logical_key));
        specs[0].restrictions.agent_invocable = false;
        let inv = ProcessInvocation::enter().unwrap();
        let roster = roster(&root, specs, &inv);
        let skill = &roster.skills()[0];
        let observed = &skill.bindings()[0];
        let preferred = preferred_advisory_binding(skill).unwrap();
        assert_ne!(observed.id, preferred.id);
        let resolver = skill_evidence_resolver_from_roster(&roster, false);
        let mut event = event(Some(SOURCE), ToolStatus::Succeeded);
        event.tool.as_mut().unwrap().arguments = Some(PrivateText::new(
            serde_json::json!({"skill":observed.invocation.as_str()}).to_string(),
        ));
        let events = [event];
        let observations = extract_load_observations(&events, &identity(), &resolver, None);
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].skill_id, observed.id);
        let mut records = extract_loaded_skill_records(
            &events,
            &resolver,
            None,
            &ContextEpoch::new("epoch-0").unwrap(),
        );
        let mut expected = records[0].clone();
        expected.skill_id = preferred.id.clone();
        resolve_loaded_reference_aliases(&roster, &mut records);
        assert_eq!(records, vec![expected]);
        assert!(inv.shutdown());
    }

    #[test]
    fn both_consumers_require_complete_historical_bytes_to_verify_the_current_version() {
        let resolver = resolver();
        let epoch = ContextEpoch::new("epoch-0").unwrap();
        for (result, verified) in [
            (Some(SOURCE), true),
            (Some("Loaded successfully"), false),
            (Some("Complete static reference."), false),
            (Some("Previous static reference."), false),
            (None, false),
        ] {
            let events = [event(result, ToolStatus::Succeeded)];
            let observations = extract_load_observations(&events, &identity(), &resolver, None);
            let records = extract_loaded_skill_records(&events, &resolver, None, &epoch);
            assert_eq!(observations.len(), 1);
            assert_eq!(observations[0].state, LoadState::ObservedLoaded);
            assert_eq!(records.len(), 1);
            let expected = verified.then(|| ContentHash::from_bytes(SOURCE.as_bytes()));
            assert_eq!(observations[0].source_content, expected);
            assert_eq!(records[0].source_content, expected);
            assert!(observations[0].rendered_content.is_none());
            assert!(records[0].rendered_content.is_none());
        }
    }

    #[test]
    fn matching_documentation_examples_do_not_hide_actual_loader_failures() {
        let resolver = resolver();
        let epoch = ContextEpoch::new("epoch-0").unwrap();
        for (result, status) in [
            (SOURCE, ToolStatus::Failed),
            ("error: could not load docs", ToolStatus::Succeeded),
        ] {
            let events = [event(Some(result), status)];
            let observations = extract_load_observations(&events, &identity(), &resolver, None);
            assert_eq!(observations.len(), 1);
            assert_eq!(observations[0].state, LoadState::Attempted);
            assert!(extract_loaded_skill_records(&events, &resolver, None, &epoch).is_empty());
        }
    }

    #[test]
    fn inventory_identity_and_path_only_reads_cannot_claim_a_historical_version() {
        let resolver = resolver();
        for matched in [
            resolver.resolve_tool("Skill", Some(r#"{"skill":"docs"}"#)),
            resolver.resolve_tool_result(
                "Read",
                Some(r#"{"path":"/skills/docs/SKILL.md"}"#),
                Some(SOURCE),
            ),
            resolver.resolve_file_read("/skills/docs/SKILL.md"),
        ] {
            let matched = matched.expect("the load identity remains known");
            assert!(matched.source_content.is_none());
            assert!(matched.rendered_content.is_none());
        }
        let dynamic = resolver
            .resolve_tool_result(
                "Skill",
                Some(r#"{"skill":"docs","args":"production"}"#),
                Some(SOURCE),
            )
            .unwrap();
        assert!(dynamic.has_dynamic_arguments);
        assert!(dynamic.rendered_content.is_none());
    }
}

#[cfg(test)]
mod breaker_outcome_tests {
    use super::breaker_outcome;
    use crate::breaker::Outcome;
    use crate::jev::client::{TransportError, TransportErrorKind};
    use crate::jev::retry::RetryAfter;
    use std::time::Duration;

    fn throttled(delay: Duration) -> TransportError {
        TransportError {
            kind: TransportErrorKind::HttpStatus(429),
            http_attempt_started: true,
            retry_after: RetryAfter::Delay(delay),
        }
    }

    #[test]
    fn an_unrepresentable_retry_after_saturates_instead_of_vanishing() {
        // Too large for u64 milliseconds: kept as the longest delay, so the
        // breaker applies its one-hour cap rather than no cooldown at all.
        assert_eq!(
            breaker_outcome(Err(&throttled(Duration::MAX))),
            Outcome::Transient {
                retry_after_ms: Some(u64::MAX)
            }
        );
        assert_eq!(
            breaker_outcome(Err(&throttled(Duration::from_secs(120)))),
            Outcome::Transient {
                retry_after_ms: Some(120_000)
            }
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod coordination_refresh_tests;

#[cfg(test)]
mod live_tui_freshness_tests;
