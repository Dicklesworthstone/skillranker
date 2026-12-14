//! Local configuration and roster inspection. Roster discovery reads only the
//! documented skill roots; there are no child, network, or state writes.
use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots, ReadError};
use crate::config::{
    ConfigSources, MAX_LAYER_ENTRIES, RawValue, ResolvedConfig, SettingKey, ValueSource,
};
use crate::limits::{CONFIG_FILE_BYTES, DEFAULT_OUTPUT_CLEANUP_RESERVE_MS, DurationMillis};
use crate::output::OutputDocument;
use crate::runtime::EntryClock;
use clap::{Arg, ArgAction, Command};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

mod eval_rosters;
mod gaps_examples;
mod roster_manifest;

const HELP: &str = "SkillRanker — provider-backed skill ranking\n\nUsage: sr [rank] [--context FILE | --transcript FILE --harness NAME [--history-base FILE ...] | --session PATH | --latest]\n                 [--roster FILE] [--require-skill ID] [--exclude-skill NAME_OR_ID] [--dry-run [--shortlist-ids ID,...]]\n                 [--offline | --allow-network] [--json | --table]\n                 [--top N] [--shortlist M] [--gate FLOAT] [--fits FLOAT]\n                 [--explain] [--why-not ID] [--cursor TOKEN] [--no-tools] [--no-cache]\n                 [--save-case FILE]\n       sr doctor [--json | --table] [--offline | --allow-network]\n       sr doctor --config [--json | --table] [--top N] [--shortlist N]\n       sr doctor --descriptions [--roster FILE] [--json | --table]\n       sr roster [--harness NAME] [--roster FILE] [--json] [--limit N] [--cursor TOKEN]\n       sr roster [--harness NAME] [--roster FILE] (--snapshot FILE | --diff FILE)\n       sr roster --export-manifest FILE --harness NAME [--include-skill NAME ...]\n       sr capabilities [--json]\n       sr demo --case <useful|none|explicit|unavailable> [--json | --table]\n       sr replay FILE [--policy FILE] [--compare-policy FILE] [--json | --table]\n       sr eval --dataset FILE [--allow-network] [--max-runtime-ms MS] [--timeout-ms MS] [--policy FILE] [--compare-policy FILE] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE [--sample-size N [--seed S] | --sample-manifest FILE] [--online --allow-network --max-requests N [--max-runtime-ms MS] [--roster FILE] [--complete-stages] [--save-replay-evidence FILE] [--description-overlay FILE | --ranking-experiment multiview|passages] [--robustness [--decoy-roster FILE] [--lookalike-roster FILE] [--hostile-roster FILE]]] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE --replay-evidence FILE --compare-policy FILE [--sample-manifest FILE] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE --replay-evidence FILE --calibration-output FILE [--calibration-thresholds-only] [--min-split-cases N] [--json | --table]\n       sr calibrate (--evaluation FILE | --rollback REVISION | --monitor FILE) [--apply] [--dir DIR] [--json | --table]\n       sr feedback <EVENT_ID> --skill ID [--instead ID] [--verdict <useful|not-useful|unknown>] [--reason CODE] [--provenance TEXT] [--expected-version GEN] [--dir DIR] [--json]\n       sr budget [--max-attempts N --window 1h [--apply]] [--json]\n       sr snooze <EVENT_ID> (--skill ID --for DURATION | --all --for DURATION | --clear) [--apply] [--dir DIR] [--json]\n       sr ledger <init|migrate|status|prune|clear> [--before TIME] [--apply] [--json]\n       sr observe [--context FILE | --transcript FILE --harness NAME [--history-base FILE ...] | --session PATH] [--branch NAME] [--roster FILE] [--dir DIR] [--json]\n       sr stats [--since DURATION] [--by-skill] [--dir DIR] [--json | --table]\n       sr gaps [--dir DIR] [--input FILE] [--examples FILE [--roster FILE]] [--json | --table]\n       sr gaps --replay-case FILE [--replay-case FILE ...] [--roster FILE] [--json | --table]\n       sr tui [--dir DIR] [--event EVENT_ID] [--keys KEYS] [--rows N] [--json]\n       sr tui --live (--context FILE | --transcript FILE --harness NAME [--history-base FILE ...]) [--offline | --allow-network] [--json]\n       sr hook <claude> [--shadow] [--offline | --allow-network] [--dir DIR]\n       sr install-hook <claude> [--settings-file FILE] [--binary-path PATH] [--timeout-secs N] [--apply]\n       sr uninstall-hook <claude> [--settings-file FILE] [--binary-path PATH] [--timeout-secs N] [--apply]\n       sr --help | --version\n\nRank the next step of an agent session using the configured provider.\nTypeSafe is the default; Cloudflare-hosted TypeSafe Jev can be selected with SR_PROVIDER=cloudflare, CLOUDFLARE_ACCOUNT_ID, and CLOUDFLARE_API_TOKEN. Network consent (--allow-network) is still required.\n";

const EVAL_HELP: &str = "sr eval --dataset FILE [--allow-network] [--max-runtime-ms MS] [--timeout-ms MS] [--policy FILE] [--compare-policy FILE] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE [--sample-size N [--seed S] | --sample-manifest FILE] [--online --allow-network --max-requests N [--max-runtime-ms MS] [--roster FILE] [--complete-stages] [--save-replay-evidence FILE] [--description-overlay FILE | --ranking-experiment multiview|passages] [--robustness [--decoy-roster FILE] [--lookalike-roster FILE] [--hostile-roster FILE]]] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE --replay-evidence FILE --compare-policy FILE [--sample-manifest FILE] [--explain] [--json | --table]\n       sr eval --dataset FRAME --labels FILE --replay-evidence FILE --calibration-output FILE [--calibration-thresholds-only] [--min-split-cases N] [--json | --table]\n\nEvaluate recorded or synthetic replay batches against local or comparison policies with bounded runtime and explicit accounting.\nWith --labels, score a labeled case frame against independent judgments, optionally over a stratified sample frozen before labels are joined.\nWith --sample-manifest FILE, reuse the ordered sample from an earlier JSON report or its sample_manifest object after checking the frame and seed. A rerun makes no new draw.\nWith --description-overlay FILE, compare digest-bound description edits against untouched files on the same judged cases, using fresh requests and the shared budget. Requires --online --allow-network --max-requests; no source files or production defaults are changed.\nWith --ranking-experiment multiview|passages, pair the default policy with bounded multi-view overflow retrieval or heading-selected rerank body excerpts. Requires --online --allow-network --max-requests. Failed attempts remain in the fixed judged cohort; incomplete pairs have no full-cohort loss delta. This evaluates one intervention without promoting it.\nWith --complete-stages, measure rerank even below the production gate within the same request and runtime caps. Production low-need decisions still abstain; incomplete measurements are reported separately. Requires --labels --online --max-requests and trusted network authorization.\nWith --save-replay-evidence FILE, retain canonical primary live cases as private frozen replay JSONL at a new path. This opt-in export contains redacted request and skill prose; the report identifies missing evidence and the archive digest. Variants are excluded.\nWith --replay-evidence and --calibration-output, join independently judged labels to frozen replay evidence and publish a private schema-4 calibration artifact. The destination must not exist. Preparation uses no provider, applies no policy, and does not evaluate holdout quality; preview the artifact with sr calibrate --evaluation FILE.\nWith --calibration-thresholds-only, prepare only gate and fit threshold tuning from a pre-adjudicated benchmark. Captured weights and existing priors stay fixed; no labels become new prior training. The default export still requires every training judgment to follow its captured case.\nWith --labels, --replay-evidence and --compare-policy, score a local policy against the observed baseline on the original live frame, offline. With --sample-manifest, reproduce the frozen sample on the original frame and compare its selected primary cases. Uncaptured or unmeasurable pairs retain bounds for the selected cohort.\n";

const CALIBRATE_HELP: &str = "sr calibrate --evaluation FILE [--apply] [--dir DIR] [--json | --table]\n       sr calibrate --rollback POLICY_REVISION [--apply] [--dir DIR] [--json | --table]\n       sr calibrate --monitor FILE [--apply] [--dir DIR] [--json | --table]\n\nPreview and, with --apply, promote or roll back managed ranking-policy fields using separated training/validation/holdout evidence, or update the sequential composite-risk monitor.\nPrepare an evaluation artifact with sr eval --dataset FRAME --labels FILE --replay-evidence FILE --calibration-output FILE.\n";

const STATS_HELP: &str = "sr stats [--since DURATION] [--by-skill] [--dir DIR] [--json | --table]\n\nReport observation and operational metrics across honest cohorts (evaluations, suggestions, abstentions, latency, loads, judgments, tokens, and cost).\n";

const GAPS_HELP: &str = "sr gaps [--dir DIR] [--input FILE] [--examples FILE [--roster FILE]] [--json | --table]\n       sr gaps --replay-case FILE [--replay-case FILE ...] [--roster FILE] [--json | --table]\n\nReport suspected coverage or retrieval gaps from retained evidence. High-need/low-fit signals require measured estimates and complete context; unknown context and prospective proposals are reported separately.\nWith --examples FILE, analyze explicitly supplied excerpts with a retention window of at most seven days using local Quill neighbors and lexical clusters. Optional --roster FILE inspects only that authorized inventory for nearby skills. Reports include missing, expired, excluded and unclustered evidence; no provider calls, text retention or skill changes occur.\nWith --replay-case FILE (repeatable), derive observations and excerpts from private saved cases instead of --input/--examples or the ledger. At most 32 cases and 32 MiB total are read; original capture time controls the seven-day expiry. Missing measurements remain unknown.\n";

const TUI_HELP: &str = "sr tui [--dir DIR] [--event EVENT_ID] [--keys KEYS] [--rows N] [--json]\n       sr tui --live (--context FILE | --transcript FILE --harness NAME [--history-base FILE ...]) [--roster FILE] [--require-skill ID] [--exclude-skill NAME_OR_ID] [--offline | --allow-network] [--no-cache] [--no-ledger] [--no-persist] [--timeout-ms MS] [--rows N] [--json]\n\nInspect retained historical rankings, or explicitly rank one session file with --live. Live mode uses the ordinary provider and trusted network-consent gates, pins the selected session and branch, and requires optional --features tui support with its own controlling terminal. Live r/watch refreshes have fresh bounded deadlines and starts at least five seconds apart. Number keys revalidate the exact current local target without another provider call; no skill is executed. Historical selection remains non-actionable. Keys: 1-5 select, r refresh, w watch, e evidence, q/Escape quit. --keys is historical-only. Terminal output and machine-readable stdout remain separate.\n";

const BUDGET_HELP: &str = "sr budget [--max-attempts N --window 1h [--apply]] [--json]\n\nInspect the optional shared HTTP-attempt allowance and its accounting health, or preview and, with --apply, configure it: 1 to 10,000 admissions per fixed one-hour UTC window for each endpoint origin, across this user's local sr processes. No network request is made.\n";
const SNOOZE_HELP: &str = "sr snooze <EVENT_ID> (--skill ID --for DURATION | --all --for DURATION | --clear) [--apply] [--dir DIR] [--json]\n\nPreview, then with --apply write, a temporary advisory snooze in the recorded event's workspace, session and agent branch. DURATION is 1m to 24h (e.g. 30m, 2h). Explicit skill requests still resolve; a snooze is not a usefulness label.\n";
const FEEDBACK_HELP: &str = "sr feedback <EVENT_ID> --skill ID [--instead ID] [--verdict <useful|not-useful|unknown>] [--reason CODE] [--provenance TEXT] [--expected-version GEN] [--dir DIR] [--json]\n\nRecord explicit feedback or paired corrective labels for a historical ranking event.\n";

const OBSERVE_HELP: &str = "sr observe [--context FILE | --transcript FILE --harness NAME [--history-base FILE ...] | --session PATH] [--branch NAME] [--roster FILE] [--dir DIR] [--json]\n\nIngest session tool events, record loaded skill observations, attribute to recent emissions, and advance observation watermark.\n";

fn history_base_arg() -> Arg {
    Arg::new("history-base")
        .long("history-base")
        .value_name("FILE")
        .help("Authorize a Codex predecessor rollout; repeat from nearest to oldest")
        .requires_all(["transcript", "harness"])
        .action(ArgAction::Append)
}

fn history_bases(matches: &clap::ArgMatches) -> Result<Vec<crate::roster::LocalPath>, Failure> {
    let paths: Vec<_> = matches
        .get_many::<String>("history-base")
        .into_iter()
        .flatten()
        .map(|path| crate::roster::LocalPath::new(PathBuf::from(path)))
        .collect();
    let codex = matches
        .get_one::<String>("harness")
        .is_some_and(|id| id == crate::context::codex::HARNESS_ID)
        && matches.get_one::<String>("transcript").is_some();
    crate::context::source::validate_history_bases(&paths, codex).map_err(|_| {
        invalid("--history-base requires an explicit Codex transcript and a bounded list of predecessor files")
    })?;
    Ok(paths)
}

fn tui_parser() -> Command {
    let mut command = Command::new("tui")
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .long("help")
                .short('h')
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("live")
                .long("live")
                .conflicts_with_all(["dir", "event", "keys"])
                .help("Rank an explicitly selected session file with live refresh and watch")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("dir")
                .long("dir")
                .value_name("DIR")
                .help("Ledger directory containing historical ranking evidence")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("event")
                .long("event")
                .value_name("EVENT_ID")
                .help("Inspect this retained historical event")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("keys")
                .long("keys")
                .value_name("KEYS")
                .help("Headless historical inspection keys: 1-5, e, q")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("rows")
                .long("rows")
                .value_name("N")
                .help("Maximum inline row height (3 to 9, default 9)")
                .action(ArgAction::Set),
        )
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
        .arg(
            Arg::new("context")
                .long("context")
                .value_name("FILE")
                .requires("live")
                .conflicts_with("transcript")
                .action(ArgAction::Set),
        )
        .arg(history_base_arg())
        .arg(
            Arg::new("transcript")
                .long("transcript")
                .value_name("FILE")
                .requires_all(["live", "harness"])
                .conflicts_with("context")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("harness")
                .long("harness")
                .requires("transcript")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("roster")
                .long("roster")
                .value_name("FILE")
                .requires("live")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("require-skill")
                .long("require-skill")
                .value_name("ID")
                .requires("live")
                .action(ArgAction::Append),
        )
        .arg(
            Arg::new("offline")
                .long("offline")
                .requires("live")
                .conflicts_with("allow-network")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("allow-network")
                .long("allow-network")
                .requires("live")
                .conflicts_with("offline")
                .action(ArgAction::SetTrue),
        );
    for flag in ["no-cache", "no-ledger", "no-persist"] {
        command = command.arg(
            Arg::new(flag)
                .long(flag)
                .requires("live")
                .action(ArgAction::SetTrue),
        );
    }
    for key in SettingKey::ALL {
        if let Some(flag) = key.spec().cli_flag {
            let name = flag.trim_start_matches('-');
            command = command.arg(cli_setting_arg(name).requires("live"));
        }
    }
    command
}

fn cli_setting_arg(name: &'static str) -> Arg {
    let action = match name {
        "shadow" | "no-tools" => ArgAction::SetTrue,
        "exclude-skill" => ArgAction::Append,
        _ => ArgAction::Set,
    };
    Arg::new(name).long(name).action(action)
}

fn command() -> Command {
    let mut doctor = Command::new("doctor")
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .long("help")
                .short('h')
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("config").long("config").action(ArgAction::SetTrue))
        .arg(
            Arg::new("descriptions")
                .long("descriptions")
                .conflicts_with("config")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("dir")
                .long("dir")
                .value_name("DIR")
                .requires("descriptions")
                .help("Ledger directory for recorded description disagreements")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("roster")
                .long("roster")
                .value_name("FILE")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .conflicts_with("table")
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("table").long("table").action(ArgAction::SetTrue))
        .arg(
            Arg::new("offline")
                .long("offline")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("allow-network")
                .long("allow-network")
                .action(ArgAction::SetTrue),
        );
    for key in SettingKey::ALL {
        if let Some(flag) = key.spec().cli_flag {
            let name = flag.trim_start_matches('-');
            doctor = doctor.arg(cli_setting_arg(name));
        }
    }

    let mut rank = Command::new("rank")
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .long("help")
                .short('h')
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("context")
                .long("context")
                .action(ArgAction::Set)
                .conflicts_with_all(["transcript", "session"]),
        )
        .arg(history_base_arg())
        .arg(
            Arg::new("transcript")
                .long("transcript")
                .action(ArgAction::Set)
                .requires("harness")
                .conflicts_with_all(["context", "session"]),
        )
        .arg(
            Arg::new("harness")
                .long("harness")
                .action(ArgAction::Set)
                .requires("transcript")
                .conflicts_with_all(["context", "session"]),
        )
        .arg(
            Arg::new("session")
                .long("session")
                .action(ArgAction::Set)
                .conflicts_with_all(["context", "transcript", "harness"]),
        )
        .arg(
            Arg::new("latest")
                .long("latest")
                .action(ArgAction::SetTrue)
                .conflicts_with_all(["context", "transcript", "session"]),
        )
        .arg(Arg::new("roster").long("roster").action(ArgAction::Set))
        .arg(
            Arg::new("require-skill")
                .long("require-skill")
                .action(ArgAction::Append),
        )
        .arg(
            Arg::new("explain")
                .long("explain")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("why-not")
                .long("why-not")
                .action(ArgAction::Set)
                .requires("explain"),
        )
        .arg(
            Arg::new("cursor")
                .long("cursor")
                .action(ArgAction::Set)
                .requires("explain"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .conflicts_with("table")
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("table").long("table").action(ArgAction::SetTrue))
        .arg(
            Arg::new("offline")
                .long("offline")
                .conflicts_with("allow-network")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("allow-network")
                .long("allow-network")
                .conflicts_with("offline")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .conflicts_with_all(["allow-network", "save-case"])
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("shortlist-ids")
                .long("shortlist-ids")
                .value_name("ID")
                .num_args(1..)
                .value_delimiter(',')
                .action(ArgAction::Append)
                .requires("dry-run"),
        )
        .arg(
            Arg::new("no-cache")
                .long("no-cache")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no-ledger")
                .long("no-ledger")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no-persist")
                .long("no-persist")
                .conflicts_with("save-case")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("save-case")
                .long("save-case")
                .value_name("FILE")
                .help("Save a recorded case file atomically to the given path")
                .conflicts_with_all(["dry-run", "no-persist"])
                .action(ArgAction::Set),
        );
    for key in SettingKey::ALL {
        if let Some(flag) = key.spec().cli_flag {
            let name = flag.trim_start_matches('-');
            rank = rank.arg(cli_setting_arg(name));
        }
    }

    let mut app = Command::new("sr")
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .arg(
            Arg::new("help")
                .long("help")
                .short('h')
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("version")
                .long("version")
                .short('V')
                .action(ArgAction::SetTrue)
                .conflicts_with("help"),
        )
        .subcommand(doctor)
        .subcommand(rank)
        .subcommand(
            Command::new("capabilities")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("roster")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                .arg(Arg::new("limit").long("limit").action(ArgAction::Set))
                .arg(Arg::new("cursor").long("cursor").action(ArgAction::Set))
                .arg(
                    Arg::new("export-manifest")
                        .long("export-manifest")
                        .value_name("FILE")
                        .requires("harness")
                        .conflicts_with_all(["snapshot", "diff", "limit", "cursor", "roster"]),
                )
                .arg(
                    Arg::new("harness").long("harness").value_name("NAME"),
                )
                .arg(
                    Arg::new("roster").long("roster").value_name("FILE"),
                )
                .arg(
                    Arg::new("include-skill")
                        .long("include-skill")
                        .value_name("NAME")
                        .action(ArgAction::Append)
                        .requires("export-manifest"),
                )
                .arg(
                    Arg::new("snapshot")
                        .long("snapshot")
                        .action(ArgAction::Set)
                        .conflicts_with_all(["diff", "limit", "cursor"]),
                )
                .arg(
                    Arg::new("diff")
                        .long("diff")
                        .action(ArgAction::Set)
                        .conflicts_with_all(["limit", "cursor"]),
                ),
        )
        .subcommand(
            Command::new("demo")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("case").long("case").value_parser([
                    "useful",
                    "none",
                    "explicit",
                    "unavailable",
                ]))
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("replay")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("file")
                        .help("Path to the recorded or synthetic case file")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("policy")
                        .long("policy")
                        .value_name("FILE")
                        .help("Path to a local policy override file")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("compare-policy")
                        .long("compare-policy")
                        .value_name("FILE")
                        .help("Path to a comparison policy file")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("eval")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("dataset")
                        .long("dataset")
                        .value_name("FILE")
                        .help("Path to the evaluation dataset (JSONL / JSON)")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("labels")
                        .long("labels")
                        .value_name("FILE")
                        .help("Independent judged labels; the dataset is then a labeled case frame")
                        .conflicts_with_all(["policy", "timeout-ms"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("save-replay-evidence")
                        .long("save-replay-evidence")
                        .value_name("FILE")
                        .help("Opt in to private baseline replay JSONL, including redacted request and skill prose, at a new path")
                        .requires_all(["labels", "online", "max-requests"])
                        .conflicts_with_all(["replay-evidence", "calibration-output"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("replay-evidence")
                        .long("replay-evidence")
                        .value_name("FILE")
                        .help("Sealed replay JSONL for calibration preparation or judged policy comparison")
                        .requires("labels")
                        .conflicts_with_all(["online", "allow-network", "max-requests", "max-runtime-ms", "sample-size", "robustness", "ranking-experiment", "description-overlay", "roster", "decoy-roster", "lookalike-roster", "hostile-roster"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("calibration-thresholds-only")
                        .long("calibration-thresholds-only")
                        .help("Tune only gate and fit thresholds, retaining the captured weights and prior snapshot")
                        .requires("calibration-output")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("min-split-cases")
                        .long("min-split-cases")
                        .value_name("N")
                        .requires("calibration-output")
                        .value_parser(clap::value_parser!(u32).range(1..))
                        .help("Minimum independent judged cases in each calibration split (default 3)")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("calibration-output")
                        .long("calibration-output")
                        .value_name("FILE")
                        .help("Publish a private calibration artifact at a new path")
                        .requires_all(["labels", "replay-evidence"])
                        .conflicts_with_all([
                            "online",
                            "allow-network",
                            "sample-size",
                            "sample-manifest",
                            "seed",
                            "policy",
                            "compare-policy",
                            "timeout-ms",
                            "max-runtime-ms",
                            "explain",
                            "max-requests",
                            "robustness",
                            "roster",
                            "decoy-roster",
                            "lookalike-roster",
                            "hostile-roster",
                            "description-overlay",
                            "ranking-experiment",
                        ])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("sample-manifest")
                        .long("sample-manifest")
                        .value_name("FILE")
                        .help("Reuse a prior JSON report's frozen sample or a standalone manifest")
                        .requires("labels")
                        .conflicts_with_all(["sample-size", "seed"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("sample-size")
                        .long("sample-size")
                        .value_name("N")
                        .help("Freeze a stratified sample of N task-family representatives")
                        .requires("labels")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("online")
                        .long("online")
                        .help("Rank the labeled cases fresh with Jev (needs network authorization and --max-requests)")
                        .requires("labels")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("complete-stages")
                        .long("complete-stages")
                        .help("Measure rerank even below the production gate, within the same live request and runtime caps")
                        .requires_all(["labels", "online", "max-requests"])
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("robustness")
                        .long("robustness")
                        .help("Also rank request and wire variants and supplied roster arms on leftover budget")
                        .requires("online")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("description-overlay").long("description-overlay").value_name("FILE")
                    .help("Pair original descriptions with a digest-bound evaluation-only overlay")
                    .requires_all(["online", "allow-network", "max-requests"]).action(ArgAction::Set))
                .arg(Arg::new("ranking-experiment").long("ranking-experiment").value_name("multiview|passages")
                    .help("Pair default ranking with a bounded retrieval or body-excerpt experiment")
                    .value_parser(["multiview", "passages"])
                    .requires_all(["online", "allow-network", "max-requests"])
                    .conflicts_with("description-overlay").action(ArgAction::Set))
                .arg(Arg::new("roster").long("roster").value_name("FILE")
                    .help("Authorized file-backed baseline roster for a live batch")
                    .requires("online").action(ArgAction::Set))
                .arg(Arg::new("decoy-roster").long("decoy-roster").value_name("FILE")
                    .help("Authorized strict-superset roster for the added-candidate robustness arm")
                    .requires_all(["robustness", "roster"]).action(ArgAction::Set))
                .arg(Arg::new("lookalike-roster").long("lookalike-roster").value_name("FILE")
                    .help("Authorized strict-superset roster whose additions duplicate baseline descriptions")
                    .requires_all(["robustness", "roster"]).action(ArgAction::Set))
                .arg(Arg::new("hostile-roster").long("hostile-roster").value_name("FILE")
                    .help("Authorized strict-superset roster with prespecified hostile descriptions")
                    .requires_all(["robustness", "roster"]).action(ArgAction::Set))
                .arg(
                    Arg::new("max-requests")
                        .long("max-requests")
                        .value_name("N")
                        .help("Maximum HTTP attempts across the live batch, retries included")
                        .requires("online")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("explain")
                        .long("explain")
                        .help(
                            "Include equations, substituted values, assumptions and interpretation",
                        )
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("seed")
                        .long("seed")
                        .value_name("S")
                        .help("Reproduce a diagnostic selection instead of a fresh OS-random seed")
                        .requires("sample-size")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("allow-network")
                        .long("allow-network")
                        .help("Explicit network authorization consent")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("max-runtime-ms")
                        .long("max-runtime-ms")
                        .value_name("MS")
                        .help("Maximum runtime deadline for the batch in milliseconds")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("timeout-ms")
                        .long("timeout-ms")
                        .value_name("MS")
                        .help("Optional per-case deadline in milliseconds")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("policy")
                        .long("policy")
                        .value_name("FILE")
                        .help("Path to a local policy override file")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("compare-policy")
                        .long("compare-policy")
                        .value_name("FILE")
                        .help("Path to a comparison policy file")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("ledger")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                .subcommand(
                    Command::new("init")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("dir")
                                .long("dir")
                                .help("Custom ledger directory")
                                .action(ArgAction::Set),
                        ),
                )
                .subcommand(
                    Command::new("migrate")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("apply")
                                .long("apply")
                                .help("Apply migrations after backup")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("dir")
                                .long("dir")
                                .help("Custom ledger directory")
                                .action(ArgAction::Set),
                        ),
                )
                .subcommand(
                    Command::new("status")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("dir")
                                .long("dir")
                                .help("Custom ledger directory")
                                .action(ArgAction::Set),
                        ),
                )
                .subcommand(
                    Command::new("prune")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("before")
                                .long("before")
                                .help("Cutoff date (YYYY-MM-DD), timestamp, or duration (30d)")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("apply")
                                .long("apply")
                                .help("Apply the retention cleanup")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("dir")
                                .long("dir")
                                .help("Custom ledger directory")
                                .action(ArgAction::Set),
                        ),
                )
                .subcommand(
                    Command::new("clear")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("apply")
                                .long("apply")
                                .help("Apply clearing all history")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("dir")
                                .long("dir")
                                .help("Custom ledger directory")
                                .action(ArgAction::Set),
                        ),
                ),
        )
        .subcommand(
            Command::new("budget")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("max-attempts")
                        .long("max-attempts")
                        .help("Admissions per window, 1 to 10,000")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("window")
                        .long("window")
                        .help("Window length; only fixed one-hour UTC windows (1h)")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .help("Configure the previewed allowance")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("snooze")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("event_id")
                        .help("Recorded ranking event whose scope to snooze")
                        .index(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("skill")
                        .long("skill")
                        .help("Snooze one skill (stable ID or the event's invocation name)")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("all")
                        .long("all")
                        .help("Snooze every advisory candidate")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("clear")
                        .long("clear")
                        .help("Clear this scope's snoozes")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("for")
                        .long("for")
                        .help("Duration from 1m to 24h, e.g. 30m or 2h")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .help("Write the previewed change")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                .arg(
                    Arg::new("dir")
                        .long("dir")
                        .help("Custom ledger directory")
                        .action(ArgAction::Set),
                ),
        )
        .subcommand(
            Command::new("feedback")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("event_id")
                        .help("Attributed ranking event ID")
                        .index(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("event")
                        .long("event")
                        .help("Attributed ranking event ID")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("skill")
                        .long("skill")
                        .help("Original target skill ID")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("instead")
                        .long("instead")
                        .help("Better alternative skill ID for paired correction")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("verdict")
                        .long("verdict")
                        .help("Single skill judgment verdict (useful, not-useful, or unknown)")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("reason")
                        .long("reason")
                        .help("Optional bounded reason code")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("provenance")
                        .long("provenance")
                        .help("Optional user provenance or tag")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("expected-version")
                        .long("expected-version")
                        .help("Expected schema/data generation for revision fencing")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("dir")
                        .long("dir")
                        .help("Custom ledger directory")
                        .action(ArgAction::Set),
                )
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("observe")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("context")
                        .long("context")
                        .action(ArgAction::Set)
                        .conflicts_with_all(["transcript", "session"]),
                )
                .arg(history_base_arg())
                .arg(
                    Arg::new("transcript")
                        .long("transcript")
                        .action(ArgAction::Set)
                        .requires("harness")
                        .conflicts_with_all(["context", "session"]),
                )
                .arg(
                    Arg::new("harness")
                        .long("harness")
                        .action(ArgAction::Set)
                        .requires("transcript")
                        .conflicts_with_all(["context", "session"]),
                )
                .arg(
                    Arg::new("session")
                        .long("session")
                        .action(ArgAction::Set)
                        .conflicts_with_all(["context", "transcript", "harness"]),
                )
                .arg(Arg::new("branch").long("branch").action(ArgAction::Set))
                .arg(Arg::new("roster").long("roster").action(ArgAction::Set))
                .arg(Arg::new("dir").long("dir").action(ArgAction::Set))
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                .arg(
                    Arg::new("no-ledger")
                        .long("no-ledger")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-persist")
                        .long("no-persist")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("hook")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .subcommand(
                    Command::new("claude")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("shadow").long("shadow").action(ArgAction::SetTrue))
                        .arg(Arg::new("dir").long("dir").action(ArgAction::Set))
                        .arg(
                            Arg::new("workspace")
                                .long("workspace")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("user-config-root")
                                .long("user-config-root")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("allow-network")
                                .long("allow-network")
                                .conflicts_with("offline")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("offline")
                                .long("offline")
                                .conflicts_with("allow-network")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("no-cache")
                                .long("no-cache")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("no-ledger")
                                .long("no-ledger")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("no-persist")
                                .long("no-persist")
                                .action(ArgAction::SetTrue),
                        )
                        .arg(
                            Arg::new("timeout-ms")
                                .long("timeout-ms")
                                .action(ArgAction::Set),
                        ),
                ),
        )
        .subcommand(
            Command::new("install-hook")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .subcommand(
                    Command::new("claude")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("apply").long("apply").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("settings-file")
                                .long("settings-file")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("timeout-secs")
                                .long("timeout-secs")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("binary-path")
                                .long("binary-path")
                                .action(ArgAction::Set),
                        ),
                ),
        )
        .subcommand(
            Command::new("uninstall-hook")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .subcommand(
                    Command::new("claude")
                        .disable_help_flag(true)
                        .arg(
                            Arg::new("help")
                                .long("help")
                                .short('h')
                                .action(ArgAction::SetTrue),
                        )
                        .arg(Arg::new("apply").long("apply").action(ArgAction::SetTrue))
                        .arg(
                            Arg::new("settings-file")
                                .long("settings-file")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("timeout-secs")
                                .long("timeout-secs")
                                .action(ArgAction::Set),
                        )
                        .arg(
                            Arg::new("binary-path")
                                .long("binary-path")
                                .action(ArgAction::Set),
                        ),
                ),
        )
        .subcommand(
            Command::new("stats")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("since")
                        .long("since")
                        .value_name("DURATION")
                        .help("Time window cutoff, e.g. 7d, 24h, 30m, or ISO timestamp")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("by-skill")
                        .long("by-skill")
                        .help("Break down metrics per skill")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("dir")
                        .long("dir")
                        .help("Custom ledger directory")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("calibrate")
                .disable_help_flag(true)
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("evaluation")
                        .long("evaluation")
                        .value_name("FILE")
                        .help("Path to calibration evaluation artifact JSON")
                        .conflicts_with_all(["rollback", "monitor"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("rollback")
                        .long("rollback")
                        .value_name("REVISION")
                        .help("Policy revision identifier to roll back")
                        .conflicts_with_all(["evaluation", "monitor"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("monitor")
                        .long("monitor")
                        .value_name("FILE")
                        .help("Path to sequential composite-risk monitor batch JSON")
                        .conflicts_with_all(["evaluation", "rollback"])
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .help("Persist the previewed policy promotion, rollback, or monitor state")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("dir")
                        .long("dir")
                        .value_name("DIR")
                        .help("Custom state/ledger directory")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("gaps")
                .disable_help_flag(true)
                .group(
                    clap::ArgGroup::new("gap-text")
                        .args(["examples", "replay-case"])
                        .multiple(false),
                )
                .arg(
                    Arg::new("help")
                        .long("help")
                        .short('h')
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("dir")
                        .long("dir")
                        .value_name("DIR")
                        .help("Custom ledger directory")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("input")
                        .long("input")
                        .value_name("FILE")
                        .help("Path to gap observation events JSON array")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("examples")
                        .long("examples")
                        .value_name("FILE")
                        .help("Explicit expiring request excerpts for local lexical gap analysis")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("replay-case")
                        .long("replay-case")
                        .value_name("FILE")
                        .conflicts_with_all(["input", "dir", "examples"])
                        .help("Inspect a private saved replay case; repeat for up to 32 cases")
                        .action(ArgAction::Append),
                )
                .arg(
                    Arg::new("roster")
                        .long("roster")
                        .value_name("FILE")
                        .requires("gap-text")
                        .help("Authorized roster manifest for nearby-skill diagnostics")
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .conflicts_with("table")
                        .action(ArgAction::SetTrue),
                )
                .arg(Arg::new("table").long("table").action(ArgAction::SetTrue)),
        )
        .subcommand(tui_parser());
    for planned in crate::capabilities::PLANNED_FLAGS {
        app = app.mut_subcommand(planned.command, |command| {
            command.arg(Arg::new(planned.flag).long(planned.flag).hide(true).action(
                if planned.takes_value {
                    ArgAction::Set
                } else {
                    ArgAction::SetTrue
                },
            ))
        });
    }
    app
}

fn is_hook_claude_invocation(args: &[OsString]) -> bool {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if let Some(s) = arg.to_str() {
            if s.starts_with('-') {
                continue;
            }
            if s == "hook"
                && let Some(sub) = iter.next()
            {
                return sub.to_str() == Some("claude");
            }
            break;
        }
    }
    false
}

/// Exit and streams are deliberately separate; diagnostics never echo clap/TOML input.
pub fn run(clock: EntryClock) -> u8 {
    let args: Vec<OsString> = std::env::args_os().collect();
    let is_hook_claude = is_hook_claude_invocation(&args);
    let is_help = args.iter().any(|arg| arg == "--help" || arg == "-h");
    let wants_json = args.iter().any(|arg| arg == "--json") || !io::stdout().is_terminal();
    // Only the completed ranking can authorize delivery recording. Rendered
    // JSON (including a dry-run's nested decision) carries no such authority.
    let mut publication = CommandPublication::default();
    match execute(&clock, args, &mut publication) {
        Ok(output) => {
            if is_hook_claude && !is_help {
                0
            } else {
                let output_clock = publication.clock_for_output(false);
                match crate::runtime::output::write_stdout_before_expiry(
                    &output_clock,
                    output.as_bytes(),
                ) {
                    Ok(bytes_len) => {
                        if bytes_len > 0
                            && let Some(emission) = publication.emission
                        {
                            let _ = try_record_cli_emission(&emission, bytes_len);
                        }
                        0
                    }
                    Err(error)
                        if error.kind == crate::runtime::output::OutputWriteKind::Deadline =>
                    {
                        6
                    }
                    Err(_) => 1,
                }
            }
        }
        Err((code, kind, message)) => {
            let output_clock = publication.clock_for_output(true);
            if is_hook_claude {
                write_diagnostic(&output_clock, &message);
                return 0;
            } else if wants_json {
                if message.trim_start().starts_with('{')
                    && crate::output::OutputDocument::from_json(message.as_bytes()).is_ok()
                {
                    let wire = format!("{message}\n");
                    let _ = crate::runtime::output::write_stdout_before_expiry(
                        &output_clock,
                        wire.as_bytes(),
                    );
                } else {
                    let error_kind = crate::output::ErrorKind::ALL
                        .iter()
                        .copied()
                        .find(|k| k.as_str() == kind)
                        .unwrap_or(match code {
                            2 => crate::output::ErrorKind::InvalidUsage,
                            3 => crate::output::ErrorKind::MissingSession,
                            4 => crate::output::ErrorKind::ProviderFailure,
                            5 => crate::output::ErrorKind::EmptyRoster,
                            6 => crate::output::ErrorKind::Timeout,
                            7 => crate::output::ErrorKind::MalformedInput,
                            8 => crate::output::ErrorKind::NetworkDenied,
                            9 => crate::output::ErrorKind::StorageFailure,
                            10 => crate::output::ErrorKind::InvalidProviderResponse,
                            11 => crate::output::ErrorKind::CacheMiss,
                            _ => crate::output::ErrorKind::InvalidUsage,
                        });
                    let doc = crate::output::OutputDocument::failure_with_details(
                        error_kind,
                        &message,
                        "Use sr --help; inspect trusted-user and project configuration.",
                        false,
                    );
                    let mut wire = doc
                        .to_json()
                        .unwrap_or_else(|_| serde_json::to_vec(doc.as_value()).unwrap());
                    wire.push(b'\n');
                    let _ =
                        crate::runtime::output::write_stdout_before_expiry(&output_clock, &wire);
                }
            } else {
                write_diagnostic(&output_clock, &message);
            }
            code
        }
    }
}

/// Rank carries the same configured deadline through rendering and stdout,
/// independently of whether optional ledger recording was authorized. Other
/// commands (including long-running evaluation/TUI) publish their completed
/// report in a bounded output-only window. A failure receipt may use that same
/// window after an exhausted invocation, preserving incurred usage without
/// allowing late successful advice. A partial write never starts another one.
#[derive(Default)]
struct CommandPublication {
    rank_clock: Option<EntryClock>,
    emission: Option<EmissionRecording>,
}

impl CommandPublication {
    fn clock_for_output(&self, failure: bool) -> EntryClock {
        if let Some(clock) = self.rank_clock
            && (!failure || clock.remaining_until_expiry().as_millis() > 0)
        {
            return clock;
        }
        EntryClock::capture_with(
            DurationMillis::new(
                "output_window",
                DEFAULT_OUTPUT_CLEANUP_RESERVE_MS,
                DEFAULT_OUTPUT_CLEANUP_RESERVE_MS,
            )
            .expect("fixed output window"),
            DurationMillis::new("output_reserve", 1, DEFAULT_OUTPUT_CLEANUP_RESERVE_MS)
                .expect("fixed output reserve"),
        )
        .expect("fixed output deadline")
    }
}

fn write_diagnostic(clock: &EntryClock, message: &str) {
    let wire = format!("sr: {message}\n");
    let _ = crate::runtime::output::write_stderr_before_expiry(clock, wire.as_bytes());
}

/// Turns a storage refusal into something a person can act on.
///
/// The permission case is the one that was undiagnosable: "cache path does not satisfy owner-only
/// permissions" named no path, and the generic hint said to inspect trusted-user and project
/// configuration when the fix is a chmod on one directory. Locating it took four attempts in one
/// review and two in another, both times on a directory the harness had just created (sr-488b).
///
/// Everything else keeps its existing wording: this adds a sentence where one was missing rather
/// than rewriting error text across the CLI.
fn storage_failure(
    prefix: &str,
    error: &crate::storage::StoreError,
    location: &crate::storage::LedgerLocation,
) -> String {
    let base = format!("{prefix}: {error}");
    if !matches!(error, crate::storage::StoreError::Permissions) {
        return base;
    }
    let path = match location {
        crate::storage::LedgerLocation::Directory(dir) => Some(dir.clone()),
        crate::storage::LedgerLocation::Platform => crate::storage::default_ledger_directory().ok(),
    };
    // No path, or a chain that passes its own rules, means the refusal came from somewhere this
    // cannot see -- a read-only filesystem, say. Better to say nothing extra than to guess.
    let Some(refusal) = path
        .as_deref()
        .and_then(crate::storage::diagnose_owner_only)
    else {
        return base;
    };
    match refusal.remedy() {
        Some(remedy) => format!("{base}. {}. Fix with: {remedy}", refusal.describe()),
        None => format!("{base}. {}", refusal.describe()),
    }
}

/// Count a validated hook invocation beside the ledger before stdin is read, so a turn
/// that never records a row still reaches the denominator (sr-01h3). The same
/// flags that keep the hook out of the ledger keep it out of the counter, and
/// every failure is silent.
fn count_hook_entry(m: &clap::ArgMatches) {
    if m.get_flag("no-ledger") || m.get_flag("no-persist") {
        return;
    }
    let dir = m.get_one::<String>("dir").map(PathBuf::from);
    crate::storage::hook_entries::record_hook_invocation(
        dir.as_deref(),
        crate::storage::hook_entries::HookCounter::Entries,
    );
}

struct EmissionRecording {
    clock: EntryClock,
    location: crate::storage::LedgerLocation,
    prepared: crate::storage::PreparedEmission,
}

impl EmissionRecording {
    fn prepared(
        clock: EntryClock,
        gate: crate::effects::EffectGate,
        location: crate::storage::LedgerLocation,
        document: &OutputDocument,
        prepared: Option<crate::storage::PreparedEmission>,
    ) -> Option<Self> {
        let prepared = prepared?;
        if gate.ledger() != crate::privacy::StoreAccess::Enabled
            || document.as_value().get("event_id")?.as_str()? != prepared.event_id()
            || document.as_value().get("decision")?.as_str()? != prepared.decision().as_str()
            || !matches!(
                document.kind(),
                crate::output::OutputKind::Decision(
                    crate::output::Decision::Ranked
                        | crate::output::Decision::Explicit
                        | crate::output::Decision::Abstain
                )
            )
        {
            return None;
        }
        Some(Self {
            clock,
            location,
            prepared,
        })
    }
}

fn try_record_cli_emission(emission: &EmissionRecording, bytes_written: usize) -> bool {
    let Ok(invocation) = crate::runtime::ProcessInvocation::from_clock(emission.clock) else {
        return false;
    };
    let recorded = invocation.request_cx().is_ok_and(|cx| {
        crate::storage::record_emission(
            &invocation,
            &cx,
            crate::storage::LedgerAccess::ExistingOnly,
            emission.location.clone(),
            &emission.prepared,
            bytes_written,
        )
        .unwrap_or(false)
    });
    // Even an optional post-output write owns and drains its runtime. Failure
    // cannot retract output or establish confirmed delivery.
    finish_invocation(invocation, Ok(recorded)).unwrap_or(false)
}

pub type Failure = (u8, &'static str, String);

fn finish_invocation<T>(
    invocation: crate::runtime::ProcessInvocation,
    outcome: Result<T, Failure>,
) -> Result<T, Failure> {
    let clock = invocation.clock();
    // Capture operation errors before consuming the runtime too: an early `?`
    // here would bypass its bounded shutdown and fall back to Runtime::drop.
    if invocation.shutdown() && clock.now() < clock.deadline().expires_at() {
        outcome
    } else {
        Err((
            6,
            "timeout",
            "Runtime cleanup did not finish within the invocation deadline".into(),
        ))
    }
}

/// Drain the owned runtime before publication, retaining the accounting from a
/// completed ranking even when cleanup exceeds its deadline. A bounded failure
/// receipt may still be emitted; a late successful decision must lose its advice.
pub(crate) fn finish_rank_invocation(
    invocation: crate::runtime::ProcessInvocation,
    outcome: Result<OutputDocument, Failure>,
    ledger_recorded: bool,
) -> Result<OutputDocument, Failure> {
    let clock = invocation.clock();
    match (outcome, finish_invocation(invocation, Ok(()))) {
        (outcome, Ok(())) => outcome,
        (Err(_), Err(failure)) => Err(failure),
        (Ok(document), Err(failure)) => {
            rank_failure_receipt(document, failure, clock.now().as_millis(), ledger_recorded)
        }
    }
}

pub(crate) fn rank_failure_receipt(
    mut document: OutputDocument,
    failure: Failure,
    elapsed_ms: u64,
    ledger_recorded: bool,
) -> Result<OutputDocument, Failure> {
    match document.kind() {
        crate::output::OutputKind::Decision(crate::output::Decision::Unavailable) => {
            // Keep the original failure and measured/unknown usage.
        }
        crate::output::OutputKind::Decision(_) => {
            let mut value = document.as_value().clone();
            value["decision"] = serde_json::json!("unavailable");
            value["reason"] = serde_json::json!("timeout");
            value["skills"] = serde_json::json!([]);
            for field in [
                "needs_skill",
                "choice_confidence",
                "none_probability",
                "phase",
                "omitted_rank_mass",
            ] {
                value[field] = serde_json::Value::Null;
            }
            value["error"] = OutputDocument::failure_with_details(
                crate::output::ErrorKind::Timeout,
                &failure.2,
                "Retry when local work and cleanup can finish within the deadline.",
                false,
            )
            .as_value()["error"]
                .clone();
            if ledger_recorded {
                // This timeout happened after the pipeline's optional write.
                // Prepared rows are protected against duplicate deliveries;
                // neither a late overwrite nor `persistence` (also cache-backed)
                // can establish that the durable outcome matches this receipt.
                value["error"]["message"] = serde_json::json!(format!(
                    "{}. The prepared ledger outcome could not be reconciled.",
                    failure.2
                ));
                let Some(warnings) = value["warnings"].as_array_mut() else {
                    return Err(failure);
                };
                if !warnings
                    .iter()
                    .any(|warning| warning["kind"] == "ledger-finalization-unconfirmed")
                {
                    if warnings.len() < crate::output::MAX_WARNING_DETAILS {
                        warnings.push(serde_json::json!({
                            "kind": "ledger-finalization-unconfirmed", "count": 1,
                            "message": "Final timeout could not be reconciled with the prepared ledger outcome"
                        }));
                    } else {
                        value["warnings_omitted"] = serde_json::json!(
                            value["warnings_omitted"]
                                .as_u64()
                                .unwrap_or(0)
                                .saturating_add(1)
                        );
                    }
                }
            }
            document = OutputDocument::from_value(value).map_err(|_| failure)?;
        }
        _ => return Err(failure),
    }
    document.record_elapsed(elapsed_ms);
    Ok(document)
}

/// The work cutoff prevents late advice, not a bounded error receipt. Runtime
/// cleanup can replace successful advice with a timeout while retaining usage.
/// In particular, a follower can spend its work budget waiting for its leader;
/// do not replace that unavailable document and its usage with a preflight error.
pub(crate) fn validate_rank_completion(
    completed_in_time: Result<(), Failure>,
    document: &OutputDocument,
) -> Result<(), Failure> {
    if matches!(
        document.kind(),
        crate::output::OutputKind::Decision(crate::output::Decision::Unavailable)
    ) {
        Ok(())
    } else {
        completed_in_time
    }
}

/// `sr observe` running out of time while reading the roster. It is a timeout, not a broken or
/// malformed roster: under load, observe reported `unusable-roster` (exit 5) with the message
/// "Failed to resolve roster: Deadline", sending the user to inspect skills that were fine.
/// Rank's roster path already maps the same errors to `timeout`.
fn observe_roster_timeout() -> Failure {
    let kind = crate::output::ErrorKind::Timeout;
    (
        kind.exit_code() as u8,
        kind.as_str(),
        "Roster resolution reached the observation deadline".into(),
    )
}

fn invalid(message: impl Into<String>) -> Failure {
    (2, "invalid-configuration", message.into())
}

fn timely(clock: &EntryClock) -> Result<(), Failure> {
    clock
        .admit_new_work()
        .map(|_| ())
        .map_err(|_| (6, "timeout", "Local inspection deadline exceeded".into()))
}

pub(crate) fn rank_work_completed(
    clock: &EntryClock,
    completed_at: crate::limits::MonotonicMillis,
) -> Result<(), Failure> {
    crate::runtime::admit_publication(clock.deadline(), completed_at, clock.now())
        .map_err(|_| (6, "timeout", "Local inspection deadline exceeded".into()))
}

fn execute(
    clock: &EntryClock,
    mut args: Vec<OsString>,
    publication: &mut CommandPublication,
) -> Result<String, Failure> {
    timely(clock)?;
    // Bare `sr` is `sr rank`: rank flags may follow the program name directly.
    if args
        .get(1)
        .and_then(|first| first.to_str())
        .is_some_and(|first| {
            first.starts_with('-') && !matches!(first, "--help" | "-h" | "--version" | "-V")
        })
    {
        args.insert(1, OsString::from("rank"));
    }
    // A command this build plans but does not implement has no subcommand, so
    // the parser would refuse it as unrecognized arguments. Name the phase it
    // waits on instead, from the same inventory `sr capabilities` publishes.
    let planned = args
        .get(1)
        .and_then(|first| first.to_str())
        .and_then(crate::capabilities::planned_command_phase);
    let matches = command().try_get_matches_from(args).map_err(|_| match planned {
        Some(phase) => (
            2,
            "invalid-usage",
            format!(
                "This build does not implement that command; it is planned for phase {}. Run sr capabilities for command status.",
                phase.to_uppercase()
            ),
        ),
        None => (
            2,
            "invalid-usage",
            "Unsupported or conflicting arguments; use --help".into(),
        ),
    })?;
    if matches.get_flag("help") && matches.subcommand().is_none() {
        return Ok(HELP.into());
    }
    if matches.get_flag("version") && matches.subcommand().is_none() {
        return Ok(format!("sr {}\n", env!("CARGO_PKG_VERSION")));
    }
    if matches.get_flag("help") || matches.get_flag("version") {
        return Err((
            2,
            "invalid-usage",
            "Top-level flags cannot accompany a command".into(),
        ));
    }
    // Use parsed argument identity, not a raw argv scan: values may themselves
    // look like flags, and the same flag can be implemented on another command.
    if let Some((name, subcommand)) = matches.subcommand()
        && !subcommand.get_flag("help")
        && let Some(planned) = crate::capabilities::PLANNED_FLAGS.iter().find(|entry| {
            entry.command == name
                && subcommand.value_source(entry.flag)
                    == Some(clap::parser::ValueSource::CommandLine)
        })
    {
        return Err((
            2,
            "invalid-usage",
            format!(
                "This build does not implement {name} --{}; it is planned for phase {}. Run sr capabilities for flag status.",
                planned.flag,
                crate::capabilities::phase_name(planned.phase).to_uppercase()
            ),
        ));
    }
    if let Some(("roster", roster)) = matches.subcommand() {
        if roster.get_flag("help") {
            return Ok(HELP.into());
        }
        return roster_listing(clock, roster);
    }
    if let Some(("doctor", doctor)) = matches.subcommand() {
        if doctor.get_flag("help") {
            return Ok(HELP.into());
        }
        return doctor_command(clock, doctor);
    }
    if let Some(("rank", rank_matches)) = matches.subcommand() {
        if rank_matches.get_flag("help") {
            return Ok(HELP.into());
        }
        return rank_command(clock, Some(rank_matches), publication);
    }
    if let Some(("capabilities", capabilities)) = matches.subcommand() {
        if capabilities.get_flag("help") {
            return Ok(HELP.into());
        }
        // Always JSON: this is a machine-readable registry.
        return Ok(format!("{}\n", crate::capabilities::registry()));
    }
    if let Some(("demo", demo_matches)) = matches.subcommand() {
        if demo_matches.get_flag("help") {
            return Ok(HELP.into());
        }
        return demo_command(clock, demo_matches);
    }
    if let Some(("replay", replay_matches)) = matches.subcommand() {
        if replay_matches.get_flag("help") {
            return Ok(HELP.into());
        }
        return replay_command(clock, replay_matches);
    }
    if let Some(("eval", eval_matches)) = matches.subcommand() {
        if eval_matches.get_flag("help") {
            return Ok(EVAL_HELP.into());
        }
        return eval_command(clock, eval_matches);
    }
    if let Some(("ledger", ledger_matches)) = matches.subcommand() {
        if ledger_matches.get_flag("help") {
            return Ok(HELP.into());
        }
        return ledger_command(clock, ledger_matches);
    }
    if let Some(("budget", budget_matches)) = matches.subcommand() {
        if budget_matches.get_flag("help") {
            return Ok(BUDGET_HELP.into());
        }
        return budget_command(clock, budget_matches);
    }
    if let Some(("snooze", snooze_matches)) = matches.subcommand() {
        if snooze_matches.get_flag("help") {
            return Ok(SNOOZE_HELP.into());
        }
        return snooze_command(clock, snooze_matches);
    }
    if let Some(("feedback", feedback_matches)) = matches.subcommand() {
        if feedback_matches.get_flag("help") {
            return Ok(FEEDBACK_HELP.into());
        }
        return feedback_command(clock, feedback_matches);
    }
    if let Some(("observe", observe_matches)) = matches.subcommand() {
        if observe_matches.get_flag("help") {
            return Ok(OBSERVE_HELP.into());
        }
        return observe_command(clock, observe_matches);
    }
    if let Some(("stats", stats_matches)) = matches.subcommand() {
        if stats_matches.get_flag("help") {
            return Ok(STATS_HELP.into());
        }
        return stats_command(clock, stats_matches);
    }
    if let Some(("calibrate", calibrate_matches)) = matches.subcommand() {
        if calibrate_matches.get_flag("help") {
            return Ok(CALIBRATE_HELP.into());
        }
        return calibrate_command(clock, calibrate_matches);
    }
    if let Some(("gaps", gaps_matches)) = matches.subcommand() {
        if gaps_matches.get_flag("help") {
            return Ok(GAPS_HELP.into());
        }
        return gaps_command(clock, gaps_matches);
    }
    if let Some(("tui", tui_matches)) = matches.subcommand() {
        if tui_matches.get_flag("help") {
            return Ok(TUI_HELP.into());
        }
        return tui_command(clock, tui_matches);
    }
    if let Some(("hook", hook_matches)) = matches.subcommand() {
        if hook_matches.get_flag("help") && hook_matches.subcommand().is_none() {
            return Ok(HELP.into());
        }
        if let Some(("claude", claude_matches)) = hook_matches.subcommand() {
            if claude_matches.get_flag("help") {
                return Ok(HELP.into());
            }
            return hook_claude_command(clock, claude_matches);
        }
        return Err((2, "invalid-usage", "Use sr hook claude".into()));
    }
    if let Some(("install-hook", install_matches)) = matches.subcommand() {
        if install_matches.get_flag("help") && install_matches.subcommand().is_none() {
            return Ok(HELP.into());
        }
        return install_hook_command(clock, install_matches);
    }
    if let Some(("uninstall-hook", uninstall_matches)) = matches.subcommand() {
        if uninstall_matches.get_flag("help") && uninstall_matches.subcommand().is_none() {
            return Ok(HELP.into());
        }
        return uninstall_hook_command(clock, uninstall_matches);
    }
    // Bare `sr` ranks once, as documented.
    rank_command(clock, None, publication)
}

fn gaps_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::experiments::{
        GapObservationInput, analyze_coverage_gaps, validate_gap_observations,
    };
    timely(clock)?;
    let replay_cases = gaps_examples::load_replay_cases(clock, matches)?;
    let (events, source, proposals): (Vec<GapObservationInput>, Value, Value) = if let Some(
        replay,
    ) = &replay_cases
    {
        (
            replay.input.observations.clone(),
            replay.source(),
            json!([]),
        )
    } else if let Some(input_str) = matches.get_one::<String>("input") {
        let bytes = read_bounded_eval_bytes(
            input_str,
            "gap observations",
            crate::limits::GAP_OBSERVATION_BYTES.max(),
        )?;
        let value = crate::evaluation::parse_bounded_json(
            &bytes,
            crate::limits::EVALUATION_DATASET_DEPTH.max(),
        )
        .map_err(|_| {
            (
                7u8,
                "malformed-input",
                "Invalid gap observation JSON".into(),
            )
        })?;
        let events = serde_json::from_value(value).map_err(|_| {
            (
                7u8,
                "malformed-input",
                "Invalid gap observation schema".into(),
            )
        })?;
        (
            events,
            json!({"kind": "supplied", "events_truncated": false}),
            json!([]),
        )
    } else {
        let location = match matches.get_one::<String>("dir") {
            Some(dir) => crate::storage::LedgerLocation::Directory(PathBuf::from(dir)),
            None => crate::storage::LedgerLocation::Platform,
        };
        let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
            .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
        let result = invocation.request_cx()
                .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
                .and_then(|cx| {
                    crate::storage::ledger::ledger_gap_evidence(&invocation, &cx, location.clone())
                        .map_err(|error| match error {
                            crate::storage::StoreError::Missing | crate::storage::StoreError::Uninitialized => (
                                9u8, "storage-failure",
                                "Ledger store is missing; run sr ledger init or provide sr gaps --input FILE".into(),
                            ),
                            crate::storage::StoreError::Cancelled | crate::storage::StoreError::Runtime(_) => (
                                6u8, "timeout", "The coverage-gap query exceeded its deadline".into(),
                            ),
                            error => (9u8, "storage-failure", storage_failure("Cannot read coverage-gap evidence", &error, &location)),
                        })
                });
        let evidence = finish_invocation(invocation, result)?;
        let total = evidence.events.len();
        let missing_need = evidence
            .events
            .iter()
            .filter(|event| event.needs_skill.is_none())
            .count();
        let missing_context = evidence
            .events
            .iter()
            .filter(|event| event.context_complete.is_none())
            .count();
        let missing_phase = evidence
            .events
            .iter()
            .filter(|event| event.phase.is_none())
            .count();
        let unrecorded_fields: Vec<_> = [
            ("needs_skill", missing_need),
            ("context_complete", missing_context),
            ("phase", missing_phase),
        ]
        .into_iter()
        .filter_map(|(field, missing)| (missing == total).then_some(field))
        .collect();
        let source = json!({
            "kind": "ledger",
            "schema_version": evidence.schema_version,
            "as_of_unix_ms": evidence.as_of_unix_ms,
            "cutoff_unix_ms": evidence.cutoff_unix_ms,
            "events_truncated": evidence.events_truncated,
            "proposals_truncated": evidence.proposals_truncated,
            "event_limit": crate::storage::ledger::GAP_EVENT_LIMIT,
            "proposal_limit": crate::storage::ledger::GAP_PROPOSAL_LIMIT,
            "unrecorded_fields": unrecorded_fields,
            "missing_evidence_events": {
                "needs_skill": missing_need,
                "context_complete": missing_context,
                "phase": missing_phase,
            },
            "upgrade_required_for_new_evidence": evidence.schema_version
                < crate::storage::ledger::RANKING_EVIDENCE_SCHEMA_VERSION,
        });
        let events = evidence
            .events
            .into_iter()
            .map(|event| GapObservationInput {
                event_id: event.event_id,
                decision: event.decision,
                reason: event.reason,
                needs_skill: event.needs_skill,
                max_fit: event.max_fit,
                negative_feedback: event.negative_feedback,
                context_complete: event.context_complete,
                phase: event.phase,
            })
            .collect();
        let proposals = serde_json::to_value(evidence.prospective_proposals).map_err(|_| {
            (
                9u8,
                "storage-failure",
                "Cannot render prospective proposals".into(),
            )
        })?;
        (events, source, proposals)
    };
    timely(clock)?;
    validate_gap_observations(&events).map_err(|error| {
        if source["kind"] == "ledger" {
            (
                9u8,
                "storage-failure",
                "The ledger contains invalid gap evidence metadata".into(),
            )
        } else {
            (7u8, "malformed-input", error.to_string())
        }
    })?;
    let report = analyze_coverage_gaps(&events);
    let example_analysis = gaps_examples::analyze(clock, matches, &events, replay_cases.as_ref())?;
    let json_output =
        matches.get_flag("json") || (!matches.get_flag("table") && !io::stdout().is_terminal());
    if json_output {
        let mut value = serde_json::to_value(&report)
            .map_err(|_| (9u8, "storage-failure", "Cannot render coverage gaps".into()))?;
        value["source"] = source;
        value["prospective_proposals"] = proposals;
        if let Some(analysis) = &example_analysis {
            value["example_analysis"] = serde_json::to_value(analysis).map_err(|_| {
                (
                    7,
                    "output-limit",
                    "Cannot encode gap example analysis".into(),
                )
            })?;
        }
        let bytes = crate::output::encode(&value).map_err(|_| {
            (
                7u8,
                "output-limit",
                "The coverage-gap report exceeds the 2 MiB output limit".into(),
            )
        })?;
        timely(clock)?;
        let text = String::from_utf8(bytes).map_err(|_| {
            (
                7u8,
                "output-limit",
                "Cannot encode coverage-gap report".into(),
            )
        })?;
        return Ok(format!("{text}\n"));
    }
    let mut out = format!(
        "Suspected coverage gaps: inspected={} excluded_degraded={} context_unknown={} missing_estimates={} suspected_events={} clusters={}\n",
        report.total_events_inspected,
        report.degraded_context_excluded,
        report.unknown_context_events,
        report.missing_estimate_events,
        report.suspected_gap_events,
        report.clusters.len(),
    );
    if let Some(replay) = &replay_cases {
        gaps_examples::append_replay_table(&mut out, replay);
    }
    for cluster in &report.clusters {
        out.push_str(&format!(
            "  {}\tphase={}\tevents={}\tcontext_unknown={}\texamples={:?}\n",
            cluster.category,
            cluster.phase,
            cluster.event_count,
            cluster.unknown_context_events,
            cluster.example_event_ids
        ));
    }
    out.push_str(&format!(
        "Prospective proposals: {} (not historical ranking mistakes)\n",
        proposals.as_array().map_or(0, Vec::len),
    ));
    if source["events_truncated"] == true || source["proposals_truncated"] == true {
        out.push_str("Partial history: the bounded report omits older retained records.\n");
    }
    if source["kind"] == "ledger" {
        out.push_str(&format!(
            "Missing recorded evidence: need={} context={} phase={}; missing values remain unknown.\n",
            source["missing_evidence_events"]["needs_skill"],
            source["missing_evidence_events"]["context_complete"],
            source["missing_evidence_events"]["phase"],
        ));
        if source["upgrade_required_for_new_evidence"] == true {
            out.push_str("This ledger predates ranking-evidence capture. Run sr ledger migrate --apply with the same ledger directory to retain measurements for new rankings.\n");
        }
    }
    if let Some(analysis) = &example_analysis {
        gaps_examples::append_table(&mut out, analysis)?;
    }
    out.push_str(&format!("{}\n", report.notice));
    if out.len() > crate::output::MAX_OUTPUT_BYTES {
        return Err((
            7u8,
            "output-limit",
            "The coverage-gap report exceeds the 2 MiB output limit".into(),
        ));
    }
    timely(clock)?;
    Ok(crate::output::table::sanitize_terminal_text(&out))
}

fn load_tui_state_from_ledger(
    clock: &EntryClock,
    location: crate::storage::LedgerLocation,
    query: crate::storage::ledger::inspection::InspectionQuery,
) -> Result<
    (
        crate::experiments::TuiState,
        Option<crate::storage::ledger::inspection::InspectionScope>,
    ),
    Failure,
> {
    use crate::experiments::{TuiCandidateRow, TuiState};
    use crate::storage::ledger::inspection::{
        InspectionQuery, InspectionRead, inspect_recorded_ranking,
    };
    let explicit_event = matches!(&query, InspectionQuery::Event(_));
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let result = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Runtime context unavailable".into()))
        .and_then(|cx| {
            inspect_recorded_ranking(&invocation, &cx, location.clone(), query).map_err(
                |error| match error {
                    crate::storage::StoreError::Missing => (
                        9u8,
                        "storage-failure",
                        "No ledger exists at the requested location; initialize it before inspection"
                            .into(),
                    ),
                    crate::storage::StoreError::Cancelled
                    | crate::storage::StoreError::Runtime(_) => (
                        6u8,
                        "timeout",
                        "The historical inspection exceeded its deadline".into(),
                    ),
                    error => (
                        9u8,
                        "storage-failure",
                        storage_failure("Cannot inspect recorded ranking", &error, &location),
                    ),
                },
            )
        });
    match finish_invocation(invocation, result)? {
        InspectionRead::Empty if explicit_event => Err((
            3u8,
            "missing-session",
            "The selected event has no retained ranking record".into(),
        )),
        InspectionRead::Empty => Ok((TuiState::empty(), None)),
        InspectionRead::Ambiguous => Err((
            3u8,
            "ambiguous-session",
            "The ledger contains multiple workspaces, sessions, or branches; select --event EVENT_ID"
                .into(),
        )),
        InspectionRead::Found(record) => {
            let mut state = TuiState::empty();
            state.event_id = Some(record.event_id);
            state.recorded_at_unix_ms = Some(record.recorded_at_unix_ms);
            state.decision = record.decision;
            state.reason = record.reason;
            state.phase = record.evidence.phase;
            state.needs_skill = record.evidence.needs_skill;
            state.context_complete = record.evidence.context_complete;
            state.freshness = "historical-recorded".into();
            state.candidates = record
                .candidates
                .into_iter()
                .map(|candidate| TuiCandidateRow {
                    rank: candidate.rank,
                    skill_id: candidate.skill_id,
                    invocation_name: candidate.invocation_name,
                    content_hash: candidate.content_hash,
                    rank_score: candidate.rank_score,
                    fit: candidate.fit,
                    source: candidate.source,
                })
                .collect();
            Ok((state, Some(record.scope)))
        }
    }
}

#[cfg(all(feature = "tui", unix))]
fn live_tui_args(matches: &clap::ArgMatches) -> Result<crate::pipeline::RankArgs, Failure> {
    let gate = crate::effects::EffectGate::new(
        crate::privacy::EffectFlags {
            offline: matches.get_flag("offline"),
            allow_network: matches.get_flag("allow-network"),
            no_cache: matches.get_flag("no-cache"),
            no_ledger: matches.get_flag("no-ledger"),
            no_persist: matches.get_flag("no-persist"),
            ..Default::default()
        },
        crate::effects::Scope::Rank,
    )
    .map_err(|conflicts| (2, "invalid-usage", conflicts[0].to_string()))?;
    let context = matches
        .get_one::<String>("context")
        .map(|path| crate::roster::LocalPath::new(PathBuf::from(path)));
    let transcript = matches
        .get_one::<String>("transcript")
        .map(|path| crate::roster::LocalPath::new(PathBuf::from(path)));
    let harness = matches
        .get_one::<String>("harness")
        .map(|name| {
            crate::identity::HarnessId::new(name)
                .map_err(|_| (2, "invalid-usage", "Invalid live source harness".into()))
        })
        .transpose()?;
    let require_skills = matches
        .get_many::<String>("require-skill")
        .into_iter()
        .flatten()
        .map(|id| {
            crate::identity::SkillId::new(id).map_err(|_| {
                (
                    5,
                    "unresolved-explicit",
                    "Invalid required skill identity".into(),
                )
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    Ok(crate::pipeline::RankArgs {
        workspace: std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?,
        user_config_root: user_config_root()?,
        home: std::env::var_os("HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from),
        cache_dir: user_cache_root()?,
        ledger_dir: None,
        sources: rank_config_sources(Some(matches))?,
        gate,
        source_options: crate::context::source::SourceOptions {
            // File selection is explicit; neither stdin nor a terminal chooser
            // may retarget this long-lived viewer.
            context,
            transcript,
            history_bases: history_bases(matches)?,
            harness,
            ..Default::default()
        },
        require_skills,
        shortlist_ids: Vec::new(),
        roster_file: matches.get_one::<String>("roster").map(PathBuf::from),
        explain: false,
        why_not: None,
        cursor: None,
        output_json: true,
        output_table: false,
        dry_run: false,
        save_case: None,
    })
}

fn live_tui_command(matches: &clap::ArgMatches, max_rows: usize) -> Result<String, Failure> {
    let context = matches.get_one::<String>("context");
    let transcript = matches.get_one::<String>("transcript");
    if usize::from(context.is_some()) + usize::from(transcript.is_some()) != 1
        || context
            .into_iter()
            .chain(transcript)
            .any(|path| path.is_empty() || path == "-")
    {
        return Err((2, "invalid-usage",
            "--live requires --context FILE or --transcript FILE --harness NAME; stdin and implicit session selection are unavailable".into()));
    }
    #[cfg(all(feature = "tui", unix))]
    {
        let map_error = |error: crate::experiments::ExperimentError| {
            let kind = error.kind();
            (kind.exit_code() as u8, kind.as_str(), error.to_string())
        };
        let args = live_tui_args(matches)?;
        crate::tui::validate_terminal().map_err(map_error)?;
        let value = crate::tui::live::run(args, max_rows).map_err(map_error)?;
        let bytes = crate::output::encode(&value).map_err(|_| {
            (
                7,
                "output-limit",
                "Live TUI result exceeds the output limit".into(),
            )
        })?;
        String::from_utf8(bytes)
            .map_err(|_| (7, "output-limit", "Cannot encode live TUI result".into()))
    }
    #[cfg(not(all(feature = "tui", unix)))]
    {
        let _ = max_rows;
        Err((
            2,
            "invalid-usage",
            "Live ranking requires a build with --features tui and its own controlling terminal"
                .into(),
        ))
    }
}

fn tui_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::storage::ledger::inspection::InspectionQuery;
    timely(clock)?;
    let keys = matches.get_one::<String>("keys").map(String::as_str);
    let max_rows = matches
        .get_one::<String>("rows")
        .map_or(Ok(9), |text| text.parse::<usize>())
        .map_err(|_| {
            (
                2u8,
                "invalid-usage",
                "--rows must be an integer from 3 to 9".into(),
            )
        })?;
    if !(3..=9).contains(&max_rows) {
        return Err((
            2u8,
            "invalid-usage",
            "--rows must be an integer from 3 to 9".into(),
        ));
    }
    if matches.get_flag("live") {
        return live_tui_command(matches, max_rows);
    }
    let map_error = |error: crate::experiments::ExperimentError| {
        let kind = error.kind();
        (kind.exit_code() as u8, kind.as_str(), error.to_string())
    };
    if keys.is_some() {
        crate::experiments::validate_tui_headless_input(keys, max_rows).map_err(map_error)?;
    } else {
        #[cfg(all(feature = "tui", unix))]
        crate::tui::validate_terminal().map_err(map_error)?;
        #[cfg(not(all(feature = "tui", unix)))]
        return Err((
            2u8,
            "invalid-usage",
            "Interactive inspection requires a build with --features tui; use --keys for headless inspection"
                .into(),
        ));
    }
    let query = match matches.get_one::<String>("event") {
        Some(id) => {
            if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
                return Err((
                    2u8,
                    "invalid-usage",
                    "--event requires a nonempty event ID of at most 256 bytes".into(),
                ));
            }
            InspectionQuery::Event(id.clone())
        }
        None => InspectionQuery::Unambiguous,
    };
    let location = match matches.get_one::<String>("dir") {
        Some(dir) => crate::storage::LedgerLocation::Directory(PathBuf::from(dir)),
        None => crate::storage::LedgerLocation::Platform,
    };
    let (initial_state, scope) =
        load_tui_state_from_ledger(clock, location.clone(), query.clone())?;
    let value = if keys.is_some() {
        let value = crate::experiments::run_tui_session_with_state(
            false,
            keys,
            max_rows,
            Some(initial_state),
        )
        .map_err(map_error)?;
        timely(clock)?;
        value
    } else {
        #[cfg(all(feature = "tui", unix))]
        {
            // Once chosen, refreshes stay bound to this workspace, session and
            // agent branch. Every read gets its own bounded invocation clock.
            let mut refresh_query = scope.map_or(query, InspectionQuery::LatestInScope);
            crate::tui::run_interactive(initial_state, max_rows, move || {
                let refresh_clock = EntryClock::capture()
                    .map_err(|_| "Historical refresh clock unavailable".to_owned())?;
                let (next, scope) = load_tui_state_from_ledger(
                    &refresh_clock,
                    location.clone(),
                    refresh_query.clone(),
                )
                .map_err(|(_, _, message)| message)?;
                if let Some(scope) = scope {
                    refresh_query = InspectionQuery::LatestInScope(scope);
                }
                Ok(next)
            })
            .map_err(map_error)?
        }
        #[cfg(not(all(feature = "tui", unix)))]
        {
            let _ = (initial_state, scope);
            return Err((
                2u8,
                "invalid-usage",
                "Interactive inspection unavailable".into(),
            ));
        }
    };
    // Interactive viewing can outlive the ranking deadline. The terminal driver
    // has restored the terminal before this separate stdout publication.
    let bytes = crate::output::encode(&value).map_err(|_| {
        (
            7u8,
            "output-limit",
            "Historical inspection exceeds the output limit".into(),
        )
    })?;
    String::from_utf8(bytes).map_err(|_| {
        (
            7u8,
            "output-limit",
            "Cannot encode historical inspection".into(),
        )
    })
}

fn calibrate_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::learning::{
        LearningError, apply_calibrated_policy_with_context, preview_calibration_configuration,
        rollback_managed_policy_with_context, run_calibration_from_bytes, run_monitor_from_bytes,
    };
    timely(clock)?;
    let map_err = |err: LearningError| -> Failure {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    };
    let evaluation_file = matches.get_one::<String>("evaluation");
    let rollback_rev = matches.get_one::<String>("rollback");
    let monitor_file = matches.get_one::<String>("monitor");
    if usize::from(evaluation_file.is_some())
        + usize::from(rollback_rev.is_some())
        + usize::from(monitor_file.is_some())
        != 1
    {
        return Err((
            2,
            "invalid-usage",
            "Specify exactly one of --evaluation FILE, --rollback REVISION, or --monitor FILE"
                .into(),
        ));
    }
    let apply = matches.get_flag("apply");
    let user_root = user_config_root()?.ok_or_else(|| {
        (
            2u8,
            "invalid-configuration",
            "No trusted user configuration directory: set XDG_CONFIG_HOME or HOME".to_owned(),
        )
    })?;
    let config_path = user_root.join("sr/config.toml");
    let state_dir = match matches.get_one::<String>("dir") {
        Some(dir) => PathBuf::from(dir),
        None => crate::storage::default_ledger_directory()
            .unwrap_or_else(|_| user_root.join("sr/state")),
    };

    if let Some(eval_path_str) = evaluation_file {
        let context = calibration_apply_context(clock)?;
        let bytes = read_bounded_eval_bytes(
            eval_path_str,
            "evaluation artifact",
            crate::limits::EVALUATION_DATASET_BYTES.max(),
        )?;
        timely(clock)?;
        let mut report = run_calibration_from_bytes(&bytes).map_err(map_err)?;
        let configuration_compatibility = if apply {
            json!({"compatible":true, "managed_scope":"trusted_user"})
        } else {
            match preview_calibration_configuration(&report, &config_path, &state_dir, &context) {
                Ok(()) => json!({"compatible":true, "managed_scope":"trusted_user"}),
                Err(error) => json!({
                    "compatible":false, "managed_scope":"trusted_user", "reason":error.to_string()
                }),
            }
        };
        if apply {
            report =
                apply_calibrated_policy_with_context(report, &config_path, &state_dir, &context)
                    .map_err(map_err)?;
            let location = match matches.get_one::<String>("dir") {
                Some(dir) => crate::storage::LedgerLocation::Directory(PathBuf::from(dir)),
                None => crate::storage::LedgerLocation::Platform,
            };
            if let Ok(invocation) = crate::runtime::ProcessInvocation::from_clock(*clock) {
                if let Ok(cx) = invocation.request_cx()
                    && let Ok(crate::storage::LedgerOpen::Ready(mut store)) =
                        crate::storage::open_ledger(
                            &invocation,
                            &cx,
                            crate::storage::LedgerAccess::ExistingOnly,
                            location,
                        )
                {
                    let stamp = store.stamp();
                    let coeffs = serde_json::to_string(&report.selected_policy).unwrap_or_default();
                    let cal = crate::storage::ledger::NewCalibration {
                        calibration_id: report.revision_id.clone(),
                        dataset_fingerprint: report.evaluation_digest.clone(),
                        split: crate::storage::ledger::DatasetSplit::Holdout,
                        objective: "mean_tuning_loss".to_owned(),
                        coefficients_json: coeffs,
                        evaluation_report_id: report.revision_id.clone(),
                        created_at_unix_ms: clock.entry_wall_clock_unix_ms(),
                    };
                    let _ = store.record_calibration(*clock, &cx, &cal, stamp);
                }
                let _ = invocation.shutdown();
            }
        }
        let mut val =
            serde_json::to_value(&report).map_err(|e| (9u8, "storage-failure", e.to_string()))?;
        val["configuration_compatibility"] = configuration_compatibility.clone();
        if matches.get_flag("table") {
            let summary = format!(
                "Calibration ({}): revision={} promotable={} reason={}\n  validation mean_loss: {:.4} (baseline {:.4})\n  holdout mean_loss:    {:.4} (baseline {:.4})\n  trusted-user managed configuration compatible: {}{}\n",
                report.mode,
                report.revision_id,
                report.promotable,
                report.promotion_reason,
                report.selected_validation.mean_loss,
                report.baseline_validation.mean_loss,
                report.selected_holdout.mean_loss,
                report.baseline_holdout.mean_loss,
                configuration_compatibility["compatible"],
                configuration_compatibility["reason"]
                    .as_str()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default(),
            );
            return Ok(crate::output::table::sanitize_terminal_text(&summary));
        }
        return Ok(format!("{val:#}\n"));
    }

    if let Some(rev_id) = rollback_rev {
        let context = calibration_apply_context(clock)?;
        let report =
            rollback_managed_policy_with_context(rev_id, apply, &config_path, &state_dir, &context)
                .map_err(map_err)?;
        let val =
            serde_json::to_value(&report).map_err(|e| (9u8, "storage-failure", e.to_string()))?;
        if matches.get_flag("table") {
            let summary = format!(
                "Policy rollback ({}): revision={} applied={} managed_scope={}\n  restored user policy: {}\n  effective restored policy: {}{}\n",
                report.mode,
                report.revision_id,
                report.applied,
                report.managed_scope,
                calibration_policy_summary(&report.restored_policy),
                report
                    .restored_effective_policy
                    .as_ref()
                    .map(calibration_policy_summary)
                    .unwrap_or_else(|| "unresolved".to_owned()),
                report
                    .effective_configuration_error
                    .as_deref()
                    .map(|error| format!(" ({error})"))
                    .unwrap_or_default(),
            );
            return Ok(crate::output::table::sanitize_terminal_text(&summary));
        }
        return Ok(format!("{val:#}\n"));
    }

    if let Some(mon_path_str) = monitor_file {
        let bytes = read_bounded_eval_bytes(
            mon_path_str,
            "monitor batch",
            crate::limits::EVALUATION_DATASET_BYTES.max(),
        )?;
        timely(clock)?;
        let val = run_monitor_from_bytes(&bytes, apply, &state_dir).map_err(map_err)?;
        if matches.get_flag("table") {
            let summary = format!(
                "Sequential monitor: status={} epoch={} e_value={:.4} threshold={:.4} alpha_spent={:.4}/{:.4}\n",
                val["status"].as_str().unwrap_or("unknown"),
                val["current_epoch"].as_u64().unwrap_or(0),
                val["e_value"].as_f64().unwrap_or(1.0),
                val["threshold"].as_f64().unwrap_or(0.0),
                val["alpha_spent"].as_f64().unwrap_or(0.0),
                val["alpha_total"].as_f64().unwrap_or(0.0),
            );
            return Ok(crate::output::table::sanitize_terminal_text(&summary));
        }
        return Ok(format!("{val:#}\n"));
    }

    unreachable!()
}

fn calibration_apply_context(
    clock: &EntryClock,
) -> Result<crate::learning::CalibrationApplyContext, Failure> {
    let context = crate::learning::CalibrationApplyContext::from_process();
    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let (project, digest) =
        read_config_snapshot(clock, &workspace, Path::new(".sr/config.toml"), "project")?;
    Ok(context.with_project(workspace, project, digest))
}

fn calibration_policy_summary(policy: &crate::learning::ManagedRankingPolicy) -> String {
    format!(
        "gate={} fits={} top={} shortlist={} w_fit={} w_prior={} w_phase={}",
        policy.gate_threshold,
        policy.fit_threshold,
        policy.top_k,
        policy.shortlist_m,
        policy.w_fit,
        policy.w_prior,
        policy.w_phase,
    )
}

/// `sr budget`: inspect, preview or configure the trusted shared allowance.
/// Local only: no provider request, and nothing is written without `--apply`.
fn budget_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::allowance::{AllowanceError, AllowancePaths};
    timely(clock)?;
    let usage = |message: String| (2u8, "invalid-usage", message);
    let limit = match (
        matches.get_one::<String>("max-attempts"),
        matches.get_one::<String>("window"),
    ) {
        (Some(n), Some(window)) => {
            crate::allowance::parse_window(window).map_err(|e| usage(e.to_string()))?;
            Some(crate::allowance::parse_max_attempts(n).map_err(|e| usage(e.to_string()))?)
        }
        (None, None) => None,
        _ => {
            return Err(usage(
                "--max-attempts and --window are given together, e.g. --max-attempts 100 --window 1h"
                    .into(),
            ));
        }
    };
    let apply = matches.get_flag("apply");
    if apply && limit.is_none() {
        return Err(usage("--apply needs --max-attempts N --window 1h".into()));
    }
    let user_root = user_config_root()?.ok_or_else(|| {
        (
            2u8,
            "invalid-configuration",
            "No trusted user configuration directory: set XDG_CONFIG_HOME or HOME".to_owned(),
        )
    })?;
    // Charges are scoped to the selected provider's effective canonical origin.
    // Resolve the same trusted/project/environment layers used by ranking so a
    // provider selected in trusted user configuration cannot be mis-scoped.
    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let mut sources = ConfigSources::default();
    environment_sources(&mut sources)?;
    let config = ConfigFiles::new(workspace, Some(user_root.clone())).load(clock, sources)?;
    let origin = provider_origin(&config)?;
    let now = crate::allowance::wall_clock_ms().ok_or_else(|| {
        (
            4u8,
            "budget-state",
            "The wall clock reads before 1970; no window can be computed".to_owned(),
        )
    })?;
    let paths = AllowancePaths::for_user(&user_root);
    let storage = |error: AllowanceError| (9u8, "storage-failure", error.to_string());
    let plan = match limit {
        Some(max_attempts) if apply => {
            let budget = std::time::Duration::from_millis(
                clock.remaining_before_cleanup().as_millis().min(1_000),
            );
            Some(
                crate::allowance::apply_setup(&paths, max_attempts, budget, None)
                    .map_err(storage)?,
            )
        }
        Some(max_attempts) => {
            Some(crate::allowance::preview_setup(&paths, max_attempts).map_err(storage)?)
        }
        None => None,
    };
    let report = crate::allowance::inspect(&paths, &origin, now);
    timely(clock)?;
    let guard = report.guard.map(|guard| {
        json!({
            "state": guard.phase.as_str(),
            "generation": guard.generation,
            "max_attempts": guard.max_attempts,
        })
    });
    let value = json!({
        "schema_version": 1,
        "kind": "budget",
        "mode": match (&plan, apply) {
            (None, _) => "inspect",
            (Some(_), false) => "preview",
            (Some(_), true) => "applied",
        },
        "scope": {"user": "local sr processes of this user", "origin": origin.as_str()},
        "window": {
            "length": crate::allowance::WINDOW_TEXT,
            "kind": "fixed-utc",
            "start_unix_ms": report.window_start_unix_ms,
            "end_unix_ms": report.window_end_unix_ms,
        },
        "guard": guard,
        "health": report.health,
        "detail": report.detail,
        "accounting_generation": report.accounting_generation,
        "charged_attempts": report.charged_attempts,
        "remaining_attempts": report.remaining(),
        "plan": plan.as_ref().map(|plan| json!({
            "max_attempts": plan.target.max_attempts,
            "generation": plan.target.generation,
            "unchanged": plan.unchanged,
            "resumes_intent": plan.resumes_intent,
        })),
        "notes": [
            "Fixed UTC windows, not a rolling hour: adjacent windows can each be spent near their boundary.",
            "Each admission is charged durably before its request is sent and never refunded; this is not a monetary or billing cap.",
            "Changing the limit keeps charges already made; a request admitted before a change cannot be recalled.",
        ],
    });
    if matches.get_flag("json") {
        return Ok(format!("{value:#}\n"));
    }
    let mut out = format!(
        "Allowance: {}\n  origin: {}\n  window: {} to {} (fixed UTC hour)\n",
        report.health,
        origin.as_str(),
        crate::storage::format_unix_ms(report.window_start_unix_ms as i64),
        crate::storage::format_unix_ms(report.window_end_unix_ms as i64),
    );
    if let Some(guard) = report.guard {
        out.push_str(&format!(
            "  limit: {} attempts per window (generation {}, {})\n",
            guard.max_attempts,
            guard.generation,
            guard.phase.as_str()
        ));
    }
    if let (Some(charged), Some(remaining)) = (report.charged_attempts, report.remaining()) {
        out.push_str(&format!("  charged: {charged}, remaining: {remaining}\n"));
    }
    if let Some(plan) = &plan {
        let verb = match (apply, plan.unchanged) {
            (_, true) => "Unchanged",
            (true, false) => "Configured",
            (false, false) => "Would configure",
        };
        out.push_str(&format!(
            "{verb}: {} attempts per window at generation {}\n",
            plan.target.max_attempts, plan.target.generation
        ));
        if !apply && !plan.unchanged {
            out.push_str("Preview only: add --apply to configure it.\n");
        }
    }
    if let Some(detail) = &report.detail {
        out.push_str(&format!("  detail: {detail}\n"));
    }
    Ok(crate::output::table::sanitize_terminal_text(&out))
}

/// `sr snooze`: resolve the event's recorded scope, preview the change and,
/// with `--apply`, write it to trusted user configuration. No provider call,
/// ledger write or usefulness label is involved.
fn snooze_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::snooze::{SnoozeChange, SnoozeError, SnoozeScope};
    timely(clock)?;
    let usage = |message: &str| (2u8, "invalid-usage", message.to_owned());
    let event_id = matches
        .get_one::<String>("event_id")
        .ok_or_else(|| usage("Missing event ID for snooze"))?;
    let skill = matches.get_one::<String>("skill");
    let (all, clear) = (matches.get_flag("all"), matches.get_flag("clear"));
    if usize::from(skill.is_some()) + usize::from(all) + usize::from(clear) != 1 {
        return Err(usage("Choose exactly one of --skill, --all or --clear"));
    }
    let duration_ms = match (matches.get_one::<String>("for"), clear) {
        (Some(_), true) => return Err(usage("--clear does not accept --for")),
        (None, false) => {
            return Err(usage(
                "--skill and --all require --for DURATION, from 1m to 24h",
            ));
        }
        (Some(text), false) => {
            Some(crate::snooze::parse_duration(text).map_err(|error| usage(&error.to_string()))?)
        }
        (None, true) => None,
    };
    let user_root = user_config_root()?.ok_or_else(|| {
        (
            2u8,
            "invalid-configuration",
            "No trusted user configuration directory: set XDG_CONFIG_HOME or HOME".to_owned(),
        )
    })?;
    let now = crate::snooze::wall_clock_ms().ok_or_else(|| {
        (
            3u8,
            "missing-session",
            "The wall clock reads before 1970; a snooze expiry cannot be computed".to_owned(),
        )
    })?;

    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let cx = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Runtime context unavailable".into()))?;
    let location = match matches.get_one::<String>("dir") {
        Some(dir) => crate::storage::LedgerLocation::Directory(PathBuf::from(dir)),
        None => crate::storage::LedgerLocation::Platform,
    };
    let recorded = crate::storage::read_event_snooze_scope(
        &invocation,
        &cx,
        location,
        event_id,
        skill.map(String::as_str),
    )
    .map_err(|error| match error {
        crate::storage::FeedbackError::EventNotFound(id) => (
            2u8,
            "event-not-found",
            format!("Ranking event '{id}' not found in ledger"),
        ),
        crate::storage::FeedbackError::MissingSnapshot => (
            crate::output::ErrorKind::IncompleteRoster.exit_code() as u8,
            crate::output::ErrorKind::IncompleteRoster.as_str(),
            "The event's roster snapshot cannot resolve that name; supply the stable skill ID"
                .into(),
        ),
        crate::storage::FeedbackError::InvalidSkillId(message) => (
            2u8,
            "invalid-arguments",
            format!("Invalid skill: {message}"),
        ),
        crate::storage::FeedbackError::Store(crate::storage::StoreError::Missing) => (
            9u8,
            "storage-failure",
            "No ledger to resolve the event in; snoozes are scoped to recorded events".into(),
        ),
        other => (
            9u8,
            "storage-failure",
            format!("Ledger read failed: {other}"),
        ),
    })?;
    let scope = SnoozeScope::from_event(
        event_id,
        &recorded.workspace_root,
        &recorded.session_id,
        &recorded.agent_branch,
    )
    .map_err(|error| (3u8, "missing-session", error.to_string()))?;
    let (action, change) = match duration_ms {
        Some(duration_ms) => (
            if all { "all" } else { "skill" },
            SnoozeChange::Snooze {
                event_id: event_id.clone(),
                scope: scope.clone(),
                skill_id: recorded.skill_id.clone(),
                duration_ms,
            },
        ),
        None => (
            "clear",
            SnoozeChange::Clear {
                scope: scope.clone(),
            },
        ),
    };
    timely(clock)?;

    let snooze_failure = |error: SnoozeError| match error {
        SnoozeError::Malformed(_) => (2u8, "invalid-configuration", error.to_string()),
        SnoozeError::Unattributed => (3u8, "missing-session", error.to_string()),
        SnoozeError::InvalidDuration(_) | SnoozeError::TooMany => {
            (2u8, "invalid-usage", error.to_string())
        }
        SnoozeError::LockBusy | SnoozeError::ExternalModification => (
            crate::output::ErrorKind::RevisionConflict.exit_code() as u8,
            crate::output::ErrorKind::RevisionConflict.as_str(),
            error.to_string(),
        ),
        SnoozeError::Io(_) => (9u8, "storage-failure", error.to_string()),
    };
    let apply = matches.get_flag("apply");
    let (planned, backup_written) = if apply {
        let applied = crate::snooze::apply(&user_root, &change, now).map_err(snooze_failure)?;
        (applied.planned, applied.backup.is_some())
    } else {
        let current = crate::snooze::load(&user_root).map_err(snooze_failure)?;
        (
            crate::snooze::plan(&current, &change, now).map_err(snooze_failure)?,
            false,
        )
    };
    let limits = "A ranking already past provider admission may still incur cost, and advice \
                  already published cannot be recalled.";
    let mut effect = match (action, &recorded.skill_id) {
        ("skill", Some(skill)) => format!(
            "Withholds advisory suggestions of '{skill}' in this workspace, session and agent \
             branch until expiry. Explicit requests for it still resolve, and no usefulness \
             label or prior changes. {limits}"
        ),
        ("all", _) => format!(
            "Withholds every advisory suggestion in this workspace, session and agent branch \
             until expiry; rankings there abstain without a provider request. Explicit \
             requests still resolve, and no usefulness label or prior changes. {limits}"
        ),
        _ => "Removes this scope's snoozes; advisory suggestions resume from the next ranking."
            .to_owned(),
    };
    if !apply {
        effect.push_str(" Preview only: add --apply to write it.");
    }
    let report = json!({
        "schema_version": 1,
        "kind": "snooze",
        "applied": apply,
        "action": action,
        "event_id": event_id,
        "scope": {
            "workspace_root": scope.workspace_root,
            "session_id": scope.session_id,
            "agent_branch": scope.agent_branch,
        },
        "skill_id": recorded.skill_id,
        "duration_ms": duration_ms,
        "expires_at_unix_ms": planned.expires_at_unix_ms,
        "renews_existing": planned.renewed,
        "clears": planned.cleared,
        "expired_pruned": planned.expired_pruned,
        "entries_after": planned.next.entries().len(),
        "backup_written": backup_written,
        "effect": effect,
    });
    if matches.get_flag("json") {
        return Ok(format!("{report:#}\n"));
    }
    let target = recorded
        .skill_id
        .as_deref()
        .unwrap_or("every advisory candidate");
    let headline = match (action, apply) {
        ("clear", true) => format!("Cleared {} snooze(s)", planned.cleared),
        ("clear", false) => format!("Would clear {} snooze(s)", planned.cleared),
        (_, true) => format!("Snoozed {target}"),
        (_, false) => format!("Would snooze {target}"),
    };
    let expiry = planned
        .expires_at_unix_ms
        .map(|at| {
            let at = i64::try_from(at).unwrap_or(i64::MAX);
            format!("\n  expires: {}", crate::storage::format_unix_ms(at))
        })
        .unwrap_or_default();
    Ok(crate::output::table::sanitize_terminal_text(&format!(
        "{headline}\n  session: {}\n  agent branch: {}{expiry}\n{effect}\n",
        scope.session_id, scope.agent_branch
    )))
}

fn feedback_command(
    clock: &EntryClock,
    feedback_matches: &clap::ArgMatches,
) -> Result<String, Failure> {
    timely(clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let cx = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Runtime context unavailable".into()))?;

    let event_id = feedback_matches
        .get_one::<String>("event_id")
        .or_else(|| feedback_matches.get_one::<String>("event"))
        .ok_or_else(|| {
            (
                2u8,
                "invalid-arguments",
                "Missing event ID for feedback".into(),
            )
        })?;

    let skill_id = feedback_matches.get_one::<String>("skill").ok_or_else(|| {
        (
            2u8,
            "invalid-arguments",
            "Missing original skill ID (--skill)".into(),
        )
    })?;

    let instead = feedback_matches.get_one::<String>("instead");
    let verdict = feedback_matches.get_one::<String>("verdict");

    if instead.is_none() && verdict.is_none() {
        return Err((
            2u8,
            "invalid-arguments",
            "Must specify either --instead for paired correction or --verdict for single feedback"
                .into(),
        ));
    }
    if instead.is_some() && verdict.is_some() {
        return Err((
            2u8,
            "invalid-arguments",
            "Cannot specify both --instead and --verdict".into(),
        ));
    }

    let reason = feedback_matches
        .get_one::<String>("reason")
        .map(|s| s.to_string());
    let provenance = feedback_matches
        .get_one::<String>("provenance")
        .map(|s| s.to_string());
    let expected_version = feedback_matches
        .get_one::<String>("expected-version")
        .map(|s| {
            s.parse::<u32>().map_err(|_| {
                (
                    2u8,
                    "invalid-arguments",
                    "Invalid expected version number".into(),
                )
            })
        })
        .transpose()?;

    let location = if let Some(dir) = feedback_matches.get_one::<String>("dir") {
        crate::storage::LedgerLocation::Directory(PathBuf::from(dir))
    } else {
        crate::storage::LedgerLocation::Platform
    };

    let req = if let Some(alt_id) = instead {
        crate::storage::FeedbackRequest::Paired(crate::storage::PairedCorrectionRequest {
            event_id: event_id.to_string(),
            original_skill_id: skill_id.to_string(),
            alternative_skill_id: alt_id.to_string(),
            reason_code: reason,
            provenance,
            expected_version,
        })
    } else {
        let label_str = verdict.unwrap();
        let label = match label_str.to_ascii_lowercase().replace('_', "-").as_str() {
            "useful" => crate::storage::JudgmentLabel::Useful,
            "harmful" | "not-useful" => crate::storage::JudgmentLabel::Harmful,
            "neutral" | "unknown" => crate::storage::JudgmentLabel::Neutral,
            _ => {
                return Err((
                    2u8,
                    "invalid-arguments",
                    format!(
                        "Invalid verdict '{label_str}'; expected 'useful', 'not-useful' (or 'harmful'), or 'unknown' (or 'neutral')"
                    ),
                ));
            }
        };
        crate::storage::FeedbackRequest::Single(crate::storage::SingleFeedbackRequest {
            event_id: event_id.to_string(),
            skill_id: skill_id.to_string(),
            verdict: label,
            reason_code: reason,
            provenance,
            expected_version,
        })
    };

    let outcome = crate::storage::submit_feedback(&invocation, &cx, location, req).map_err(
        |err| match err {
            crate::storage::FeedbackError::MissingSnapshot => (
                crate::output::ErrorKind::IncompleteRoster.exit_code() as u8,
                crate::output::ErrorKind::IncompleteRoster.as_str(),
                "Roster snapshot missing or incomplete for event. For a single judgment, supply a retained stable skill ID. Otherwise create a new ranking with an explicit --roster; this cannot repair the old event's history".into(),
            ),
            crate::storage::FeedbackError::IneligibleAlternative { skill_id, reason } => {
                let r = reason.as_deref().unwrap_or("ineligible");
                (
                    2u8,
                    "ineligible-alternative",
                    format!("Alternative skill '{skill_id}' is ineligible: {r}"),
                )
            }
            crate::storage::FeedbackError::RevisionConflict { expected, actual } => (
                crate::output::ErrorKind::RevisionConflict.exit_code() as u8,
                crate::output::ErrorKind::RevisionConflict.as_str(),
                format!("Ledger revision conflict: expected {expected}, actual {actual}"),
            ),
            crate::storage::FeedbackError::IdenticalSkills => (
                2u8,
                "invalid-arguments",
                "Original and alternative skill IDs must be distinct".into(),
            ),
            crate::storage::FeedbackError::InvalidSkillId(msg) => {
                (2u8, "invalid-arguments", format!("Invalid skill ID: {msg}"))
            }
            crate::storage::FeedbackError::OriginalSkillNotFound(id) => (
                2u8,
                "skill-not-found",
                format!("Original skill '{id}' not found in event or roster snapshot"),
            ),
            crate::storage::FeedbackError::EventNotFound(id) => (
                2u8,
                "event-not-found",
                format!("Ranking event '{id}' not found in ledger"),
            ),
            crate::storage::FeedbackError::StaleStamp => {
                (
                    crate::output::ErrorKind::RevisionConflict.exit_code() as u8,
                    crate::output::ErrorKind::RevisionConflict.as_str(),
                    "Ledger stamp is stale".into(),
                )
            }
            crate::storage::FeedbackError::Store(err) => (
                9u8,
                "storage-failure",
                format!("Ledger storage error: {err}"),
            ),
        },
    )?;

    let wants_json = feedback_matches.get_flag("json");
    if wants_json {
        let json_val = serde_json::to_string_pretty(&outcome).map_err(|_| {
            (
                9u8,
                "serialization-failure",
                "Failed to serialize outcome".into(),
            )
        })?;
        Ok(format!("{json_val}\n"))
    } else {
        match outcome {
            crate::storage::FeedbackOutcome::PairedCorrection {
                group_id,
                data_generation,
                original_judgment_id,
                alternative_judgment_id,
                alternative_skill_id,
                ..
            } => Ok(format!(
                "Recorded paired correction (group: {group_id}, data generation: {data_generation})\n  Original '{skill_id}' judged harmful ({original_judgment_id})\n  Alternative '{alternative_skill_id}' judged useful ({alternative_judgment_id})\n"
            )),
            crate::storage::FeedbackOutcome::ProspectiveProposal {
                proposal_id,
                alternative_skill_id,
                reason,
                ..
            } => Ok(format!(
                "Alternative '{alternative_skill_id}' was historically absent from roster snapshot ({reason}).\nRecorded prospective library proposal: {proposal_id}\nNo historical usefulness judgments committed.\n"
            )),
            crate::storage::FeedbackOutcome::SingleJudgment {
                judgment_id,
                verdict,
                data_generation,
                ..
            } => Ok(format!(
                "Recorded feedback for '{skill_id}': {verdict:?} ({judgment_id}, data generation: {data_generation})\n"
            )),
        }
    }
}

fn observe_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;

    if matches.get_flag("no-ledger") || matches.get_flag("no-persist") {
        return Err((
            2u8,
            "invalid-usage",
            "sr observe requires ledger persistence; --no-ledger and --no-persist are rejected"
                .into(),
        ));
    }

    let context_file = matches.get_one::<String>("context");
    let transcript_file = matches.get_one::<String>("transcript");
    let harness_opt = matches.get_one::<String>("harness");
    let session_file = matches.get_one::<String>("session");

    if context_file.is_none()
        && (transcript_file.is_none() || harness_opt.is_none())
        && session_file.is_none()
    {
        return Err((
            2u8,
            "invalid-usage",
            "sr observe requires an explicit source: --context FILE, --transcript FILE --harness NAME, or --session PATH".into(),
        ));
    }

    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let mut sources = ConfigSources::default();
    environment_sources(&mut sources)?;
    let config = ConfigFiles::new(workspace.clone(), user_config_root()?).load(clock, sources)?;
    let clock = DurationMillis::new(
        "observation_timeout",
        config.effective().timeout_ms(),
        60_000,
    )
    .map_err(crate::runtime::RuntimeError::Deadline)
    .and_then(|total| clock.with_total(total))
    .map_err(|_| invalid("Invalid observation deadline"))?;
    timely(&clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let outcome = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
        .and_then(|cx| observe_owned(&clock, &invocation, &cx, matches, workspace, &config));
    finish_invocation(invocation, outcome)
}

fn observe_owned(
    clock: &EntryClock,
    invocation: &crate::runtime::ProcessInvocation,
    cx: &asupersync::Cx,
    matches: &clap::ArgMatches,
    workspace: PathBuf,
    config: &ResolvedConfig,
) -> Result<String, Failure> {
    let requested_branch = matches
        .get_one::<String>("branch")
        .map(crate::identity::BranchId::new)
        .transpose()
        .map_err(|_| invalid("Invalid observation branch identity"))?;
    let context_file = matches.get_one::<String>("context");
    let transcript_file = matches.get_one::<String>("transcript");
    let harness_opt = matches.get_one::<String>("harness");

    let pi_native = transcript_file.is_some()
        && harness_opt.is_some_and(|harness| harness == crate::context::pi::HARNESS_ID);
    let codex_native = transcript_file.is_some()
        && harness_opt.is_some_and(|harness| harness == crate::context::codex::HARNESS_ID);
    let history_bases = history_bases(matches)?;
    let mut observation_source = None;
    let roster_file = matches.get_one::<String>("roster");
    if (pi_native || codex_native)
        && (roster_file.is_none() || config.effective().roster_roots().is_empty())
    {
        return Err((
            5u8,
            "unusable-roster",
            format!(
                "{} transcript input requires --roster and explicitly configured roster.roots",
                if codex_native { "Codex" } else { "Pi" },
            ),
        ));
    }

    let location = if let Some(dir) = matches.get_one::<String>("dir") {
        crate::storage::LedgerLocation::Directory(PathBuf::from(dir))
    } else {
        crate::storage::LedgerLocation::Platform
    };

    let workspace_id = crate::identity::WorkspaceId::new(workspace.to_string_lossy().as_ref())
        .map_err(|_| invalid("Invalid workspace root path"))?;

    // Set by whichever ingestion path runs, so the command can say that it did not reach the end
    // of its input instead of implying it did.
    let mut unread_backlog = false;
    let mut claude_responses = std::collections::BTreeMap::new();
    let mut legacy_claude_window = None;
    let mut source_cursor_event_id = None;
    let mut normalized_selected_branch = None;
    let (normalized_context, bytes_scanned) = if let Some(context_path) = context_file {
        let path = PathBuf::from(context_path);
        let input_workspace = workspace.clone();
        let bytes = crate::blocking::run_blocking_leaf(
            invocation,
            cx,
            crate::blocking::BlockingLeafKind::Filesystem,
            false,
            move || {
                crate::pipeline::read_input_file(
                    &input_workspace,
                    &path,
                    crate::limits::NORMALIZED_CONTEXT_JSON_BYTES,
                )
            },
        )
        .map_err(|_| {
            (
                6u8,
                "timeout",
                "Normalized context read exceeded the observation work deadline".into(),
            )
        })?
        .value?;
        let bytes_len = bytes.len() as u64;
        let input = crate::context::parse_normalized_input(&bytes).map_err(|e| {
            (
                7u8,
                "malformed-input",
                format!("Invalid normalized context: {e}"),
            )
        })?;
        if let Some(branch) = input.selected_branch {
            if requested_branch
                .as_ref()
                .is_some_and(|requested| Some(requested) != branch.branch_id.as_ref())
            {
                return Err((
                    3u8,
                    "ambiguous-branch",
                    "Requested observation branch disagrees with the normalized active leaf".into(),
                ));
            }
            source_cursor_event_id = branch.leaf_event_id.clone();
            normalized_selected_branch = Some(branch);
        }
        (input.context, bytes_len)
    } else if let (Some(transcript_str), Some(harness_str)) = (transcript_file, harness_opt) {
        let harness_id = crate::identity::HarnessId::new(harness_str)
            .map_err(|_| (2u8, "invalid-arguments", "Invalid harness ID".into()))?;
        if harness_id.as_str() != "claude_code"
            && harness_id.as_str() != crate::context::pi::HARNESS_ID
            && harness_id.as_str() != crate::context::codex::HARNESS_ID
        {
            return Err((
                2u8,
                "invalid-usage",
                "Native transcripts support claude_code, pi_agent_rust, or codex".into(),
            ));
        }
        let path = PathBuf::from(transcript_str);
        let transcript_path = if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        };
        if pi_native {
            let snapshot = crate::context::pi::snapshot_pi(
                invocation,
                cx,
                &transcript_path,
                &workspace,
                crate::context::jsonl::CursorKind::Observation,
            )
            .map_err(|error| {
                let kind = error.kind();
                (kind.exit_code() as u8, kind.as_str(), error.to_string())
            })?;
            if !snapshot.attribution_complete {
                return Err((
                    3u8,
                    "insufficient-context",
                    "Pi observation requires a complete transcript with verified active-branch ancestry".into(),
                ));
            }
            if requested_branch
                .as_ref()
                .is_some_and(|requested| Some(requested) != snapshot.context.branch_id.as_ref())
            {
                return Err(invalid(
                    "--branch conflicts with the Pi transcript's derived active branch",
                ));
            }
            // A header-only leaf change must be noticed. Pi deliberately
            // replays the bounded snapshot; native event keys deduplicate it.
            // Keep its exact header/body generation until the ledger commits.
            let version = snapshot.source_version.clone().ok_or_else(|| {
                (
                    3u8,
                    "insufficient-context",
                    "Pi observation requires a verified source generation".into(),
                )
            })?;
            observation_source = Some(crate::context::freshness::SourceFence::new(
                transcript_path,
                version,
                None,
            ));
            let bytes_scanned = snapshot.cursor.byte_offset;
            (snapshot.context, bytes_scanned)
        } else if codex_native {
            let snapshot = crate::context::codex::snapshot_codex_with_bases(
                invocation,
                cx,
                &transcript_path,
                &workspace,
                crate::context::jsonl::CursorKind::Observation,
                &crate::context::source::history_base_paths(&history_bases, &workspace),
            )
            .map_err(|error| {
                let kind = error.kind();
                (kind.exit_code() as u8, kind.as_str(), error.to_string())
            })?;
            if !snapshot.attribution_complete {
                return Err((
                    3u8,
                    "insufficient-context",
                    "Codex observation requires a complete transcript with verified active history"
                        .into(),
                ));
            }
            if requested_branch
                .as_ref()
                .is_some_and(|requested| Some(requested) != snapshot.context.branch_id.as_ref())
            {
                return Err(invalid(
                    "--branch conflicts with the Codex transcript's derived active branch",
                ));
            }
            // Rollback and later durable completions can change effective
            // evidence. Replay the bounded snapshot under native event keys.
            let tip = snapshot.source_version.ok_or_else(|| {
                (
                    3u8,
                    "insufficient-context",
                    "Codex observation requires a verified source generation".into(),
                )
            })?;
            observation_source = Some(
                crate::context::freshness::SourceFence::new(transcript_path, tip, None)
                    .with_prefixes(snapshot.base_versions),
            );
            source_cursor_event_id = snapshot.cursor.last_event_id;
            let bytes_scanned = snapshot.cursor.byte_offset;
            (snapshot.context, bytes_scanned)
        } else {
            let head = {
                let absolute = transcript_path.clone();
                let ws = workspace.clone();
                crate::blocking::run_blocking_leaf(
                    invocation,
                    cx,
                    crate::blocking::BlockingLeafKind::Filesystem,
                    false,
                    move || {
                        crate::context::discovery::transcript_session_with_version(&absolute, &ws)
                    },
                )
                .ok()
                .and_then(|outcome| outcome.value)
            };
            let session = head.as_ref().and_then(|(session, _)| session.clone());
            // Resume where the previous observation pass stopped. Passing None here -- which is what
            // this call did -- meant the read always started at byte 0 and the window, bounded by
            // OBSERVATION_DELTA_BYTES or 2,000 records, never advanced: a session longer than that
            // window had everything past it silently unobserved forever, however many times `observe`
            // ran (sr-jgez).
            //
            // The ledger cannot persist the transcript's (dev, ino), so the identity below is the file
            // as it is right now and the reader proves the watermark by CONTENT instead: the record the
            // watermark names must still be inside the window, or the read falls back to the beginning.
            //
            // The branch is the explicit --branch, or "main". A native Claude transcript carries no
            // branch id of its own, and the cursor namespace needs a branch before the context has been
            // parsed, so this is the honest approximation available at this point. Guessing wrong costs
            // a resume, never correctness: an unmatched cursor row simply yields None and the read
            // starts at the beginning, exactly as it always did.
            let resume = session.as_ref().and_then(|session_id| {
                let branch = matches
                    .get_one::<String>("branch")
                    .cloned()
                    .unwrap_or_else(|| "main".to_string());
                let key = format!(
                    "native:{}:parser-{}:{}",
                    harness_opt.map_or("", |h| h.as_str()),
                    crate::context::jsonl::PARSER_VERSION,
                    session_id.as_str()
                );
                let stored = crate::storage::get_session_cursor(
                    invocation,
                    cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location.clone(),
                    workspace.to_string_lossy().as_ref(),
                    &key,
                    &branch,
                    crate::storage::CursorKind::Observation,
                )
                .ok()
                .flatten()?;
                let meta = std::fs::metadata(&transcript_path).ok()?;
                Some(crate::context::jsonl::JsonlCursor {
                    kind: crate::context::jsonl::CursorKind::Observation,
                    identity: crate::context::jsonl::FileIdentity::from_metadata(&meta),
                    generation: stored.transcript_generation,
                    byte_offset: stored.last_offset_bytes,
                    last_event_id: crate::identity::EventId::new(
                        stored.last_complete_event_id.clone(),
                    )
                    .ok(),
                    parser_version: crate::context::jsonl::PARSER_VERSION,
                })
            });
            let snapshot = crate::context::jsonl::snapshot_jsonl(
                invocation,
                cx,
                &transcript_path,
                resume.as_ref(),
                crate::context::jsonl::CursorKind::Observation,
            )
            .map_err(|e| {
                (
                    7u8,
                    "malformed-input",
                    format!("Transcript snapshot failed: {e}"),
                )
            })?;
            let missing_generation = || {
                (
                    3u8,
                    "insufficient-context",
                    "Claude observation requires verified head and delta source generations".into(),
                )
            };
            let (_, head_version) = head.ok_or_else(missing_generation)?;
            let version = snapshot
                .source_version
                .clone()
                .ok_or_else(missing_generation)?;
            // A resumed delta may not contain the earlier head that established
            // session attribution. Verify both against this same selected file.
            // Historical prefixes allow later, unconsumed records to append.
            observation_source = Some(
                crate::context::freshness::SourceFence::new(transcript_path.clone(), version, None)
                    .with_prefixes(vec![(transcript_path, head_version)]),
            );
            // Partial coverage has to be visible. The reader computes this and nothing used to read
            // it, so a pass that stopped before the end of the file reported "ok" with no hint that
            // there was more (AGENTS.md: expose truncation and partial coverage).
            unread_backlog = snapshot.unread_backlog;
            let bytes_scanned = snapshot.cursor.byte_offset;
            source_cursor_event_id = snapshot.cursor.last_event_id.clone();
            // Observation ingests this bounded historical delta; it does not
            // select the latest request from an unfinished prefix. Validate
            // attribution and retain response identities before resolving it.
            let validated = crate::context::claude::validate_claude_snapshot(
                &snapshot,
                &workspace,
                session.as_ref(),
            )
            .map_err(|error| {
                let kind = error.kind();
                (kind.exit_code() as u8, kind.as_str(), error.to_string())
            })?;
            // Only the native projection knows whether the original records
            // declared parents. A null root is still an explicit declaration;
            // a synthesized multi-block fragment edge is not one.
            if !validated.had_parent_links && !validated.events.is_empty() {
                legacy_claude_window = Some(snapshot.truncated_history);
            }
            claude_responses = validated.responses;
            let events = validated.events;
            let current = events.iter().rev().find(|e| {
                e.role == crate::context::Role::User && e.kind == crate::context::EventKind::Message
            });
            let current_req_text =
                current.map_or_else(|| crate::context::PrivateText::new(""), |e| e.text.clone());
            let current_event_id = current.and_then(|e| e.event_id.clone());
            let ctx = crate::context::NormalizedContext {
                schema_version: 1,
                harness: harness_id,
                producer_id: None,
                workspace_root: crate::context::PrivateText::new(workspace.to_string_lossy()),
                session_id: validated.session_id,
                agent_id: validated.agent_id,
                branch_id: None,
                context_epoch: None,
                current_request: crate::context::CurrentRequest {
                    event_id: current_event_id,
                    text: current_req_text,
                    attachments_omitted: false,
                    essential_attachment_missing: false,
                },
                events,
                explicit_skill_references: Vec::new(),
                supplied_loads: Vec::new(),
            };
            (ctx, bytes_scanned)
        }
    } else {
        return Err((
            3u8,
            "missing-session",
            "Cass sessions lack durable session identity; observation writes require durable identity".into(),
        ));
    };

    let session_id = match &normalized_context.session_id {
        Some(s) if pi_native => crate::context::pi::ledger_session_id(&workspace, s.as_str()),
        Some(s) if codex_native => crate::context::codex::ledger_session_id(&workspace, s.as_str()),
        Some(s) => s.as_str().to_string(),
        None => {
            return Err((
                3u8,
                "missing-session",
                "Durable session identity is absent; cannot record observations".into(),
            ));
        }
    };

    let is_native = transcript_file.is_some();
    let observation_branch = requested_branch.or_else(|| normalized_context.branch_id.clone());
    // Unlabelled native Claude records still need an unambiguous lineage.
    // In that format --branch names local persistence, not a source qualifier.
    let unlabelled_native = is_native
        && normalized_context
            .events
            .iter()
            .all(|event| event.branch_id.is_none());
    let branch_target = crate::context::branch::BranchResolutionTarget {
        target_event_id: None,
        target_branch_id: if unlabelled_native {
            None
        } else {
            observation_branch.clone()
        },
        target_agent_id: normalized_context.agent_id.clone(),
    };
    let resolved_branch = if let Some(branch) = normalized_selected_branch {
        crate::context::branch::BranchResolution::Resolved(branch)
    } else if let Some(truncated) = legacy_claude_window {
        let branch = crate::context::claude::legacy_linear_branch(
            &normalized_context.events,
            &branch_target,
            truncated,
        )
        .map_err(|_| {
            (
                3u8,
                "ambiguous-branch",
                "Cannot resolve the legacy Claude observation lineage".into(),
            )
        })?;
        crate::context::branch::BranchResolution::Resolved(branch)
    } else if is_native && !pi_native && !codex_native {
        crate::context::branch::resolve_active_branch_with_response_evidence(
            &normalized_context.events,
            &branch_target,
            &claude_responses,
        )
    } else {
        crate::context::branch::resolve_active_branch(&normalized_context.events, &branch_target)
    };
    let active_branch = resolved_branch.active_branch();
    // None means "inspect all events" to the load extractor. It is safe only
    // for an empty history, never an unresolved fork or invalid lineage.
    if active_branch.is_none() && !normalized_context.events.is_empty() {
        return Err((
            3u8,
            "ambiguous-branch",
            "Cannot resolve observation lineage; select an existing --branch or supply an unambiguous source".into(),
        ));
    }
    let agent_branch = observation_branch
        .as_ref()
        .or_else(|| active_branch.and_then(|b| b.branch_id.as_ref()))
        .map_or_else(|| "main".to_string(), |b| b.as_str().to_string());

    // Resolve roster
    let home = std::env::var_os("HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    // A supplied inventory cannot change the context's harness or authorize
    // another harness's implicit directories. Match ranking's source plan.
    let plan = if normalized_context.harness.as_str() != crate::adapter::CLAUDE_CODE_ID {
        if config.effective().roster_roots().is_empty() {
            return Err((
                5u8,
                "unusable-roster",
                "This harness requires explicitly configured roster.roots, including when using --roster"
                    .into(),
            ));
        }
        crate::roster::discovery::configured_roots_plan(
            &workspace,
            &normalized_context.harness,
            crate::roster::Visibility::Verified {
                contract_version: crate::pipeline::PROVISIONAL_CONFIGURED_CONTRACT.into(),
            },
            config.effective().roster_roots(),
        )
    } else {
        claude_profile_from_process(home.as_deref())?;
        plan_claude_roots_on_worker(
            invocation,
            cx,
            &workspace,
            home.as_deref(),
            crate::roster::Visibility::Verified {
                contract_version: crate::pipeline::PROVISIONAL_CLAUDE_CONTRACT.into(),
            },
            config.effective().roster_roots(),
        )
    }
    .map_err(|error| match error {
        crate::roster::discovery::DiscoveryError::Deadline
        | crate::roster::discovery::DiscoveryError::Cancelled => observe_roster_timeout(),
        _ => (
            5u8,
            "unusable-roster",
            "Failed to create roster source plan".into(),
        ),
    })?;
    let overrides = std::collections::BTreeMap::new();
    let roster = match roster_file {
        Some(roster_path) => {
            let path = PathBuf::from(roster_path);
            let path = if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            };
            let bytes = crate::roster::import::read_roster_file(&path).map_err(|e| {
                (
                    7u8,
                    "malformed-input",
                    format!("Failed to read roster file: {e:?}"),
                )
            })?;
            crate::roster::import::import_authorized(&bytes, &plan, &overrides, cx, clock).map_err(
                |e| match e {
                    crate::roster::import::ImportError::Deadline
                    | crate::roster::import::ImportError::Cancelled
                    | crate::roster::import::ImportError::Resolution(
                        crate::roster::resolution::ResolutionError::Deadline
                        | crate::roster::resolution::ResolutionError::Cancelled,
                    ) => observe_roster_timeout(),
                    e => (
                        7u8,
                        "malformed-input",
                        format!("Failed to import roster: {e:?}"),
                    ),
                },
            )?
        }
        None => crate::roster::resolution::resolve_claude_plan(&plan, &overrides, cx, clock)
            .map_err(|error| match error {
                crate::roster::resolution::ResolutionError::Deadline
                | crate::roster::resolution::ResolutionError::Cancelled => observe_roster_timeout(),
                error => (
                    5u8,
                    "unusable-roster",
                    format!("Failed to resolve roster: {error:?}"),
                ),
            })?,
    };

    let evidence_resolver =
        crate::pipeline::skill_evidence_resolver_from_roster(&roster, pi_native || codex_native);

    let cursor_session_id = if is_native && !pi_native && !codex_native {
        // A new physical-record projection must rebuild its own watermark;
        // older cursors cannot prove that every block was already processed.
        format!(
            "native:{}:parser-{}:{}",
            crate::adapter::CLAUDE_CODE_ID,
            crate::context::jsonl::PARSER_VERSION,
            session_id
        )
    } else if is_native {
        format!("native:{}:{}", harness_opt.unwrap(), session_id)
    } else {
        // Frame every import, including absent producer/agent identities. Epoch
        // changes cannot reuse an earlier observation watermark. Historical
        // cursors lack this scope and remain untouched, rather than reassigned.
        format!(
            "producer-v3:{}",
            serde_json::json!([
                normalized_context.harness.as_str(),
                normalized_context
                    .producer_id
                    .as_ref()
                    .map(|id| id.as_str()),
                normalized_context.agent_id.as_ref().map(|id| id.as_str()),
                session_id,
                normalized_context
                    .context_epoch
                    .as_ref()
                    .map(|id| id.as_str()),
            ])
        )
    };

    let existing_cursor = crate::storage::get_session_cursor(
        invocation,
        cx,
        crate::storage::LedgerAccess::ExistingOnly,
        location.clone(),
        workspace.to_string_lossy().as_ref(),
        &cursor_session_id,
        &agent_branch,
        crate::storage::CursorKind::Observation,
    )
    .map_err(|err| match err {
        crate::storage::StoreError::Missing => (
            9u8,
            "storage-failure",
            "Ledger store is missing; run sr ledger init first".into(),
        ),
        crate::storage::StoreError::Permissions => (
            9u8,
            "storage-failure",
            "Ledger store is disabled or read-only".into(),
        ),
        e => (
            9u8,
            "storage-failure",
            format!("Failed to read session cursor: {e}"),
        ),
    })?;

    let (expected_cursor_gen, next_generation) = match &existing_cursor {
        Some(cur) => (
            Some(cur.transcript_generation),
            cur.transcript_generation + 1,
        ),
        None => (Some(0), 1),
    };

    let session_identity = if is_native {
        let (adapter, version) = if pi_native {
            (
                crate::context::pi::HARNESS_ID,
                crate::context::pi::CONTRACT_VERSION.to_owned(),
            )
        } else if codex_native {
            (
                crate::context::codex::HARNESS_ID,
                crate::context::codex::CONTRACT_VERSION.to_owned(),
            )
        } else {
            (
                crate::adapter::CLAUDE_CODE_ID,
                crate::adapter::CONTRACT_VERSION.to_string(),
            )
        };
        let adapter = crate::identity::AdapterId::new(adapter).expect("fixed native adapter ID");
        let version =
            crate::identity::AdapterVersion::new(version).expect("fixed native adapter version");
        crate::identity::SessionIdentity {
            source: crate::identity::SourceProvenance::Native { adapter, version },
            workspace: Some(workspace_id.clone()),
            session: normalized_context.session_id.clone(),
            agent: normalized_context.agent_id.clone(),
            branch: normalized_context.branch_id.clone(),
            epoch: normalized_context.context_epoch.clone(),
        }
    } else {
        normalized_context
            .session_identity(Some(workspace_id))
            .map_err(|e| {
                (
                    7u8,
                    "malformed-input",
                    format!("Invalid session identity: {e:?}"),
                )
            })?
    };

    let raw_observations = crate::context::tool::extract_load_observations(
        &normalized_context.events,
        &session_identity,
        &evidence_resolver,
        active_branch,
    );

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut new_observations = Vec::with_capacity(raw_observations.len());
    let mut native_observation_windows = std::collections::BTreeMap::new();
    let native_event_windows = active_branch
        .map(|branch| {
            crate::context::tool::native_invocation_windows(
                &normalized_context.events,
                branch,
                now_ms,
            )
        })
        .unwrap_or_default();
    for obs in &raw_observations {
        let state = match obs.state {
            crate::context::LoadState::ObservedLoaded => crate::storage::EvidenceState::Loaded,
            crate::context::LoadState::Attempted => crate::storage::EvidenceState::Attempted,
            crate::context::LoadState::Censored
            | crate::context::LoadState::NotObserved
            | crate::context::LoadState::Unobservable => crate::storage::EvidenceState::Censored,
        };
        let event_id_str = obs.event_id.as_ref().map_or("event-0", |e| e.as_str());
        let source_event_key = if !is_native {
            // All imports need the complete declared scope: unqualified keys
            // omitted harness/agent/workspace, and v2 omitted epoch. Preserve
            // those rows without guessing provenance or merging new evidence.
            format!(
                "normalized-v3:{}",
                serde_json::json!([
                    workspace.to_string_lossy(),
                    normalized_context.harness.as_str(),
                    normalized_context
                        .producer_id
                        .as_ref()
                        .map(|id| id.as_str()),
                    normalized_context.agent_id.as_ref().map(|id| id.as_str()),
                    session_id,
                    agent_branch,
                    normalized_context
                        .context_epoch
                        .as_ref()
                        .map(|id| id.as_str()),
                    event_id_str,
                    obs.skill_id.as_str(),
                ])
            )
        } else if pi_native {
            format!(
                "native:pi-v1:{}",
                serde_json::json!([
                    workspace.to_string_lossy(),
                    crate::context::pi::HARNESS_ID,
                    crate::context::pi::CONTRACT_VERSION,
                    session_id,
                    agent_branch,
                    event_id_str,
                    obs.skill_id.as_str(),
                ])
            )
        } else if codex_native {
            format!(
                "native:codex-v1:{}",
                serde_json::json!([
                    workspace.to_string_lossy(),
                    crate::context::codex::HARNESS_ID,
                    crate::context::codex::CONTRACT_VERSION,
                    session_id,
                    agent_branch,
                    normalized_context.context_epoch,
                    event_id_str,
                    obs.skill_id.as_str(),
                ])
            )
        } else {
            // Pre-expansion UUID observations belong to their original parser.
            // Preserve those rows without reinterpreting their tool identity.
            format!(
                "native:claude-v{}:{}",
                crate::context::jsonl::PARSER_VERSION,
                serde_json::json!([
                    workspace.to_string_lossy(),
                    crate::adapter::CLAUDE_CODE_ID,
                    normalized_context.agent_id.as_ref().map(|id| id.as_str()),
                    session_id,
                    agent_branch,
                    normalized_context.context_epoch,
                    event_id_str,
                    obs.skill_id.as_str(),
                ])
            )
        };
        // Derived from the uniqueness key rather than from a subset of it. `observation_id`
        // is the table's PRIMARY KEY and `source_event_key` is UNIQUE, so the two must carry
        // the same identity or they disagree: the old form omitted the producer namespace and
        // the agent branch, so observing one session under a second branch produced a new
        // source_event_key with an identical observation_id and the insert died on the primary
        // key. AGENTS.md requires those namespaces to stay distinct, not to collide
        // (sr-mdng).
        let observation_id = format!("obs-{source_event_key}");
        let source_window = is_native
            .then(|| {
                obs.event_id
                    .as_ref()
                    .and_then(|id| native_event_windows.get(id).copied())
            })
            .flatten();
        if let Some(source_window) = source_window {
            native_observation_windows.insert(observation_id.clone(), source_window);
        }
        new_observations.push(crate::storage::NewObservation {
            observation_id,
            source_event_key,
            workspace_root: workspace.to_string_lossy().to_string(),
            session_id: session_id.clone(),
            agent_branch: agent_branch.clone(),
            attributed_event_id: None,
            skill_id: obs.skill_id.as_str().to_string(),
            evidence_state: state,
            observed_at_unix_ms: now_ms,
        });
    }

    // An explicit normalized cutoff is the observed cursor. Native cursors
    // continue to follow the last complete physical source record.
    let last_event_id = source_cursor_event_id
        .as_ref()
        .map(|id| id.as_str().to_owned())
        .or_else(|| {
            normalized_context
                .events
                .iter()
                .rev()
                .find_map(|e| e.event_id.as_ref().map(|id| id.as_str().to_string()))
        })
        .unwrap_or_else(|| "event-0".to_string());

    let new_cursor = crate::storage::SessionCursor {
        workspace_root: workspace.to_string_lossy().to_string(),
        session_id: cursor_session_id.clone(),
        agent_branch: agent_branch.clone(),
        cursor_kind: crate::storage::CursorKind::Observation,
        transcript_generation: next_generation,
        last_complete_event_id: last_event_id.clone(),
        last_offset_bytes: bytes_scanned,
        updated_at_unix_ms: now_ms,
    };

    let recorded = if is_native {
        crate::storage::ledger::record_native_observations_with_cursor(
            invocation,
            cx,
            crate::storage::LedgerAccess::ExistingOnly,
            location,
            &new_observations,
            &new_cursor,
            expected_cursor_gen,
            native_observation_windows,
            observation_source,
        )
    } else {
        crate::storage::ledger::record_imported_observations_with_cursor(
            invocation,
            cx,
            crate::storage::LedgerAccess::ExistingOnly,
            location,
            &new_observations,
            &new_cursor,
            expected_cursor_gen,
        )
    };
    recorded.map_err(|err| match err {
        crate::storage::StoreError::TranscriptChanged => (
            crate::output::ErrorKind::Superseded.exit_code() as u8,
            "superseded",
            "The native transcript changed before its observations could be recorded".into(),
        ),
        crate::storage::StoreError::Runtime(crate::runtime::RuntimeError::LateResultSuppressed) => {
            (
                6u8,
                "timeout",
                "Observation publication exceeded its deadline".into(),
            )
        }
        crate::storage::StoreError::RecordConflict => (
            crate::output::ErrorKind::RevisionConflict.exit_code() as u8,
            crate::output::ErrorKind::RevisionConflict.as_str(),
            "Concurrent transcript observation or cursor conflict".into(),
        ),
        crate::storage::StoreError::Missing => (
            9u8,
            "storage-failure",
            "Ledger store is missing; run sr ledger init first".into(),
        ),
        crate::storage::StoreError::Permissions => (
            9u8,
            "storage-failure",
            "Ledger store is disabled or read-only".into(),
        ),
        e => (
            9u8,
            "storage-failure",
            format!("Failed to record observations: {e}"),
        ),
    })?;

    let out = if matches.get_flag("json") || !io::stdout().is_terminal() {
        let val = serde_json::json!({
            "status": "ok",
            "workspace_root": workspace.to_string_lossy(),
            "session_id": session_id,
            "agent_branch": agent_branch,
            "observations_recorded": new_observations.len(),
            "cursor_generation": next_generation,
            "last_event_id": last_event_id,
            "unread_backlog": unread_backlog,
        });
        format!("{}\n", val)
    } else {
        format!(
            "Recorded {} observation(s) for session {} on branch {} (generation {}){}\n",
            new_observations.len(),
            session_id,
            agent_branch,
            next_generation,
            if unread_backlog {
                "; input continues past this pass, run observe again to reach it"
            } else {
                ""
            },
        )
    };

    Ok(out)
}

fn stats_command(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let cx = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;

    let location = if let Some(dir) = matches.get_one::<String>("dir") {
        crate::storage::LedgerLocation::Directory(PathBuf::from(dir))
    } else {
        crate::storage::LedgerLocation::Platform
    };

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .ok_or_else(|| {
            (
                9u8,
                "storage-failure",
                "System clock cannot represent a Unix timestamp".into(),
            )
        })?;
    let since_ms = if let Some(s) = matches.get_one::<String>("since") {
        crate::storage::parse_cutoff_to_unix_ms(s, now_ms)
            .map_err(|err| (2u8, "invalid-arguments", err))?
    } else {
        0i64
    };

    let by_skill = matches.get_flag("by-skill");
    let wants_json =
        matches.get_flag("json") || (!matches.get_flag("table") && !io::stdout().is_terminal());

    let report = crate::storage::ledger_stats(&invocation, &cx, location, since_ms, by_skill)
        .map_err(|err| match err {
            crate::storage::StoreError::Missing => (
                9u8,
                "storage-failure",
                "Ledger store is missing; run sr ledger init first".into(),
            ),
            crate::storage::StoreError::Permissions => (
                9u8,
                "storage-failure",
                "Ledger store is disabled or read-only".into(),
            ),
            e => (
                9u8,
                "storage-failure",
                format!("Failed to compute stats report: {e}"),
            ),
        })?;

    let out = if wants_json {
        serde_json::to_string_pretty(&report)
            .map(|s| format!("{s}\n"))
            .map_err(|e| (9u8, "storage-failure", e.to_string()))?
    } else {
        format_stats_report(&report)
    };

    finish_invocation(invocation, Ok(out))
}

fn format_stats_report(report: &crate::storage::StatsValueReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "SkillRanker Value & Operational Report");
    let _ = writeln!(
        out,
        "Window: {} .. {}",
        crate::storage::format_unix_ms(report.since_unix_ms),
        crate::storage::format_unix_ms(report.as_of_unix_ms)
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "--- Evaluated Turns & Interruption ---");
    let _ = writeln!(
        out,
        "Total turns evaluated:    {}",
        report.turns.total_evaluated
    );
    let _ = writeln!(
        out,
        "Emitted suggestions:      {}",
        report.turns.emitted_suggestions
    );
    let _ = writeln!(
        out,
        "Valid abstentions:        {}",
        report.turns.valid_abstentions
    );
    let _ = writeln!(
        out,
        "Muted or suppressed:      {}",
        report.turns.muted_or_suppressed
    );
    let _ = writeln!(
        out,
        "Operational failures:     {}",
        report.turns.operational_failures
    );
    let _ = writeln!(
        out,
        "Explicit requirements:    {}",
        report.turns.explicit_requirements
    );
    let _ = writeln!(
        out,
        "Unfinished (in flight or killed): {}",
        report.turns.in_flight_or_killed
    );

    if !report.turns.failure_causes.is_empty() {
        let _ = writeln!(out, "\nOperational failures by cause:");
        for cause in &report.turns.failure_causes {
            let _ = writeln!(out, "  {}: {}", cause.reason, cause.count);
        }
    }

    if let Some(entries) = &report.hook_entries {
        let _ = writeln!(
            out,
            "\nHook invocations counted at entry ({} to {}):",
            crate::storage::format_unix_ms(entries.counted_since_unix_ms),
            crate::storage::format_unix_ms(entries.counted_until_unix_ms)
        );
        let bound = if entries.counter_full {
            " (counter full: lower bounds)"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "  counted: {}, recorded: {}, task notifications (not user turns): {}, left no row: {} (upper bound on sr failures){bound}",
            entries.counted_at_entry,
            entries.recorded,
            entries.non_turn_deliveries,
            entries.unrecorded
        );
    }

    if !report.turns.by_channel.is_empty() {
        let _ = writeln!(out, "\nBy Channel:");
        for c in &report.turns.by_channel {
            let _ = writeln!(
                out,
                "  [{}] evaluated: {}, emitted: {}, abstain: {}, muted: {}, unavailable: {}, unfinished: {}",
                c.channel,
                c.evaluated_turns,
                c.emitted,
                c.abstain,
                c.muted,
                c.unavailable,
                c.in_flight_or_killed
            );
        }
    }

    let _ = writeln!(out, "\n--- Latency ---");
    let _ = writeln!(
        out,
        "Measured turns: {} | Mean: {} ms | Median: {} ms | P95: {} ms | P99: {} ms | Range: {} .. {} ms",
        report.latency.measured_turns,
        report.latency.mean_ms,
        report.latency.median_ms,
        report.latency.p95_ms,
        report.latency.p99_ms,
        report.latency.min_ms,
        report.latency.max_ms
    );
    if report.latency.excluded_unfinished > 0 {
        // Said out loud, because a duration summary that quietly covers only part of
        // the window reads exactly like one that covers all of it.
        let _ = writeln!(
            out,
            "Excluded {} unfinished turn(s) with no measured duration.",
            report.latency.excluded_unfinished
        );
    }
    for channel in &report.latency_by_channel {
        let latency = &channel.latency;
        let _ = writeln!(
            out,
            "  [{}] measured: {}, unfinished: {} | Median: {} ms | P95: {} ms | P99: {} ms",
            channel.channel,
            latency.measured_turns,
            latency.excluded_unfinished,
            latency.median_ms,
            latency.p95_ms,
            latency.p99_ms
        );
    }
    let _ = writeln!(
        out,
        "Recorded ranking durations; cold-start/TLS strata and memory are not recorded."
    );

    let _ = writeln!(out, "\n--- Observations & Adoption ---");
    let _ = writeln!(
        out,
        "Total observations:       {}",
        report.observations.total_observations
    );
    let _ = writeln!(
        out,
        "Observed loads:           {}",
        report.observations.observed_loads
    );
    let _ = writeln!(
        out,
        "Attempted loads:          {}",
        report.observations.attempted_loads
    );
    let _ = writeln!(
        out,
        "Censored observations:    {}",
        report.observations.censored_observations
    );
    let _ = writeln!(
        out,
        "Attributed loads:         {}",
        report.observations.attributed_loads
    );
    let _ = writeln!(
        out,
        "Unattributed loads:       {}",
        report.observations.unattributed_loads
    );
    if let Some(rate) = report.observations.observation_coverage {
        let _ = writeln!(out, "Observation coverage:     {:.1}%", rate * 100.0);
    }
    if let Some(rate) = report.observations.suggestion_adoption_rate {
        let _ = writeln!(out, "Suggestion adoption rate: {:.1}%", rate * 100.0);
    }
    let _ = writeln!(out, "Note: {}", report.observations.caveat);

    let _ = writeln!(
        out,
        "\n--- Judgments (Raw Labels And Presented Suggestions) ---"
    );
    let _ = writeln!(
        out,
        "Total judgments:          {}",
        report.judgments.total_judgments
    );
    let _ = writeln!(out, "Useful:                   {}", report.judgments.useful);
    let _ = writeln!(
        out,
        "Harmful:                  {}",
        report.judgments.harmful
    );
    let _ = writeln!(
        out,
        "Neutral:                  {}",
        report.judgments.neutral
    );
    let _ = writeln!(
        out,
        "Distinct judged events:   {}",
        report.judgments.distinct_judged_events
    );
    let _ = writeln!(
        out,
        "Presented turns judged:   {} (resolved: {}, unknown-only: {})",
        report.judgments.judged_emitted_events,
        report.judgments.known_judged_emitted_events,
        report.judgments.unknown_judged_emitted_events
    );
    let _ = writeln!(
        out,
        "Presented turns unjudged: {}",
        report.judgments.unjudged_emitted_events
    );
    let _ = writeln!(
        out,
        "Turns with useful advice: {} (at least one shown skill judged useful)",
        report.judgments.useful_emitted_events
    );
    let _ = writeln!(
        out,
        "Shown skills judged:      {} (unknown/conflicting: {})",
        report.judgments.judged_presented_skills,
        report.judgments.unknown_presented_skill_judgments
    );
    if let Some(cov) = report.judgments.label_coverage_rate {
        let _ = writeln!(out, "Label coverage rate:      {:.1}%", cov * 100.0);
    }
    if let Some(ratio) = report.judgments.useful_ratio_in_judged {
        let _ = writeln!(out, "Useful ratio in raw labels: {:.1}%", ratio * 100.0);
    }

    let _ = writeln!(out, "\n--- Provider Usage & Cost ---");
    let _ = writeln!(
        out,
        "Total attempts:           {} (completed: {}, failed: {}, unknown: {})",
        report.provider.total_attempts,
        report.provider.completed_attempts,
        report.provider.failed_attempts,
        report.provider.unknown_attempts
    );
    let _ = writeln!(
        out,
        "Known tokens:             {} (input: {}, output: {})",
        report.provider.known_total_tokens,
        report.provider.known_input_tokens,
        report.provider.known_output_tokens
    );
    let _ = writeln!(
        out,
        "Unknown usage attempts:   {}",
        report.provider.unknown_usage_attempts
    );
    let _ = writeln!(
        out,
        "Cache-served events:      {}",
        report.provider.cache_served_events
    );
    let _ = writeln!(
        out,
        "Cache evidence:           {} completed lookups, {} not checked, {} unknown",
        report.provider.cache_lookup_events,
        report.provider.cache_not_checked_events,
        report.provider.cache_unknown_events
    );
    if let Some(rate) = report.provider.cache_hit_rate {
        let _ = writeln!(
            out,
            "Cache hit rate:           {:.1}% of recorded lookups",
            rate * 100.0
        );
    } else {
        let _ = writeln!(
            out,
            "Cache hit rate:           not estimable (no recorded lookups)"
        );
    }
    let _ = writeln!(
        out,
        "Cost per useful suggestion: {}",
        report.provider.cost_per_useful_suggestion
    );
    let _ = writeln!(
        out,
        "Judged presented cohort: {} attempts / {} known tokens",
        report.provider.judged_cohort_attempts, report.provider.judged_cohort_known_tokens
    );
    if report.provider.judged_cohort_unknown_attempt_events > 0 {
        let _ = writeln!(
            out,
            "  {} judged ranked turn(s) have unresolved attempt history; an exact token ratio is unavailable",
            report.provider.judged_cohort_unknown_attempt_events
        );
    }
    if report.provider.judged_cohort_unknown_usage_attempts > 0 {
        // The token figure above is a floor, not a measurement, while this is above zero.
        let _ = writeln!(
            out,
            "  a lower bound: {} judged attempt(s) reported no usage",
            report.provider.judged_cohort_unknown_usage_attempts
        );
    }
    if report.provider.judged_turns_served_from_cache > 0 {
        let _ = writeln!(
            out,
            "  of the judged presented turns, {} have confirmed cache reuse",
            report.provider.judged_turns_served_from_cache
        );
    }
    if report.provider.judged_turns_without_recorded_attempts > 0 {
        let _ = writeln!(
            out,
            "  {} judged presented turn(s) have no recorded provider attempt; this alone does not establish cache reuse",
            report.provider.judged_turns_without_recorded_attempts
        );
    }

    if let Some(skills) = &report.by_skill {
        let _ = writeln!(out, "\n--- Skill Breakdown ---");
        if skills.is_empty() {
            let _ = writeln!(out, "No skill activity recorded in window.");
        } else {
            let _ = writeln!(
                out,
                "{:<24} {:>6} {:>10} {:>10} {:>10} {:>7} {:>8} {:>8}",
                "Skill ID",
                "Top-1",
                "Shortlist",
                "Obs Loads",
                "Attr Loads",
                "Useful",
                "Harmful",
                "Neutral"
            );
            for s in skills {
                let _ = writeln!(
                    out,
                    "{:<24} {:>6} {:>10} {:>10} {:>10} {:>7} {:>8} {:>8}",
                    s.skill_id,
                    s.top1_recommendations,
                    s.shortlist_appearances,
                    s.observed_loads,
                    s.attributed_loads,
                    s.judged_useful,
                    s.judged_harmful,
                    s.judged_neutral
                );
            }
        }
    }

    out
}

fn ledger_command(
    clock: &EntryClock,
    ledger_matches: &clap::ArgMatches,
) -> Result<String, Failure> {
    timely(clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let cx = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;

    let (sub_name, sub_matches) = match ledger_matches.subcommand() {
        Some((name, m)) => (name, m),
        None => {
            return Err((
                2,
                "invalid-usage",
                "Missing ledger subcommand (init, migrate, status); see sr --help".into(),
            ));
        }
    };

    if sub_matches.get_flag("help") {
        return Ok(HELP.into());
    }

    let wants_json = sub_matches.get_flag("json") || ledger_matches.get_flag("json");
    let location = if let Some(dir) = sub_matches.get_one::<String>("dir") {
        crate::storage::LedgerLocation::Directory(PathBuf::from(dir))
    } else {
        crate::storage::LedgerLocation::Platform
    };

    let outcome: Result<String, Failure> = match sub_name {
        "init" => {
            let diagnosed = location.clone();
            let report =
                crate::storage::init_ledger(&invocation, &cx, location).map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        storage_failure("Failed to initialize ledger", &err, &diagnosed),
                    )
                })?;
            if wants_json {
                serde_json::to_string_pretty(&report)
                    .map(|s| format!("{s}\n"))
                    .map_err(|e| (9u8, "storage-failure", e.to_string()))
            } else {
                match report.status {
                    crate::storage::InitStatus::Created => Ok(format!(
                        "Initialized new ledger at {} (schema version {}, incarnation {})\n",
                        report.database_path.display(),
                        report.schema_version,
                        report.incarnation
                    )),
                    crate::storage::InitStatus::AlreadyCurrent => Ok(format!(
                        "Ledger at {} is already current (schema version {}, incarnation {})\n",
                        report.database_path.display(),
                        report.schema_version,
                        report.incarnation
                    )),
                }
            }
        }
        "migrate" => {
            let apply = sub_matches.get_flag("apply");
            if apply {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::Migrate,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for migration: {err}"),
                    )
                })?;

                let mut store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::ReadOnly(_) => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger is opened read-only (newer schema version); migration cannot be applied".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let report = store
                    .migrate_apply(invocation.clock(), &cx)
                    .map_err(|err| (9u8, "storage-failure", format!("Migration failed: {err}")))?;

                if wants_json {
                    serde_json::to_string_pretty(&report)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    Ok(format!(
                        "Successfully migrated ledger from version {} to {}.\nBackup saved to {} ({} bytes).\nApplied migrations: {}\n",
                        report.from_version,
                        report.to_version,
                        report.backup_path.display(),
                        report.backup_bytes,
                        report.applied_migrations.join(", ")
                    ))
                }
            } else {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for preview: {err}"),
                    )
                })?;

                let store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::ReadOnly(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let preview = store.migrate_preview().map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Migration preview failed: {err}"),
                    )
                })?;

                if wants_json {
                    serde_json::to_string_pretty(&preview)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    let mut out = format!(
                        "Migration preview: current version {}, target version {}.\nRequired headroom: {} bytes.\n",
                        preview.current_version,
                        preview.target_version,
                        preview.required_headroom_bytes
                    );
                    if preview.pending_migrations.is_empty() {
                        out.push_str("Schema is already up to date. No pending migrations.\n");
                    } else {
                        out.push_str("Pending migrations:\n");
                        for m in &preview.pending_migrations {
                            out.push_str(&format!(
                                "  - v{}: {} (checksum: {})\n    {}\n",
                                m.version, m.name, m.checksum, m.description
                            ));
                        }
                    }
                    Ok(out)
                }
            }
        }
        "status" => {
            let status_report =
                crate::storage::ledger_status(&invocation, &cx, location).map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to inspect ledger status: {err}"),
                    )
                })?;
            if wants_json {
                serde_json::to_string_pretty(&status_report)
                    .map(|s| format!("{s}\n"))
                    .map_err(|e| (9u8, "storage-failure", e.to_string()))
            } else {
                let mut out = format!(
                    "Ledger Status: {}\nPath: {}\nSchema Version: {}\nTarget Version: {}\nRead Only: {}\n",
                    status_report.status,
                    status_report.database_path.display(),
                    status_report
                        .schema_version
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "none".into()),
                    status_report.target_version,
                    status_report.is_read_only
                );
                if let Some(up) = status_report.upgrade_available {
                    out.push_str(&format!("Upgrade Available: {}\n", up));
                }
                Ok(out)
            }
        }
        "prune" => {
            let before_str = sub_matches.get_one::<String>("before").map(|s| s.as_str());
            // Wall-clock, not the monotonic entry clock. A retention cutoff is a point in
            // history, and `clock.now()` is milliseconds since this process started: deriving
            // the cutoff from it put every cutoff in 1969, so nothing was ever old enough to
            // prune and retention was never enforced through this command. `ledger_stats` had
            // the same defect and it was repaired in d10ca98; this is the same repair here.
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
                .ok_or((
                    9u8,
                    "storage-failure",
                    "The system clock is outside the representable range".to_string(),
                ))?;
            let cutoff_ms = match before_str {
                Some(s) => crate::storage::parse_cutoff_to_unix_ms(s, now_ms)
                    .map_err(|err| (2u8, "invalid-arguments", err))?,
                None => now_ms.saturating_sub(crate::storage::DEFAULT_RETENTION_MS),
            };
            let apply = sub_matches.get_flag("apply");
            if apply {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for prune: {err}"),
                    )
                })?;

                let mut store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::ReadOnly(_) => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger is opened read-only; prune mutations are blocked".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let stamp = store.stamp();
                let report = store
                    .prune_apply(cutoff_ms, invocation.clock(), &cx, stamp)
                    .map_err(|err| {
                        (
                            9u8,
                            "storage-failure",
                            format!("Failed to apply prune: {err}"),
                        )
                    })?;

                if wants_json {
                    serde_json::to_string_pretty(&report)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    Ok(format!(
                        "Pruned historical records before {} (cutoff {}):\n  Events pruned: {}\n  Candidates pruned: {}\n  Observations pruned: {}\n  Judgments pruned: {}\n  Provider attempts pruned: {}\n  Snapshots pruned: {}\n  Shared snapshots preserved: {}\n  New data generation: {}\n",
                        report.cutoff_iso,
                        report.cutoff_unix_ms,
                        report.events_pruned,
                        report.candidates_pruned,
                        report.observations_pruned,
                        report.judgments_pruned,
                        report.provider_attempts_pruned,
                        report.snapshots_pruned,
                        report.shared_snapshots_preserved,
                        report.stamp_after.data_generation
                    ))
                }
            } else {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for prune preview: {err}"),
                    )
                })?;

                let store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::ReadOnly(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let preview = store.prune_preview(cutoff_ms).map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to preview prune: {err}"),
                    )
                })?;

                if wants_json {
                    serde_json::to_string_pretty(&preview)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    Ok(format!(
                        "Prune preview for cutoff {} ({}):\n  Events to prune: {}\n  Candidates to prune: {}\n  Observations to prune: {}\n  Judgments to prune: {}\n  Provider attempts to prune: {}\n  Snapshots to prune: {}\n  Shared snapshots preserved: {}\nPass --apply to execute this retention cleanup.\n",
                        preview.cutoff_iso,
                        preview.cutoff_unix_ms,
                        preview.events_to_prune,
                        preview.candidates_to_prune,
                        preview.observations_to_prune,
                        preview.judgments_to_prune,
                        preview.provider_attempts_to_prune,
                        preview.snapshots_to_prune,
                        preview.shared_snapshots_preserved,
                    ))
                }
            }
        }
        "clear" => {
            let apply = sub_matches.get_flag("apply");
            if apply {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for clear: {err}"),
                    )
                })?;

                let mut store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::ReadOnly(_) => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger is opened read-only; clear mutations are blocked".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let stamp = store.stamp();
                let report = store
                    .clear_apply(invocation.clock(), &cx, stamp)
                    .map_err(|err| {
                        (
                            9u8,
                            "storage-failure",
                            format!("Failed to clear ledger: {err}"),
                        )
                    })?;

                if wants_json {
                    serde_json::to_string_pretty(&report)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    Ok(format!(
                        "Cleared all historical records ({} total records removed).\nNew data generation: {}\n",
                        report.records_cleared, report.stamp_after.data_generation
                    ))
                }
            } else {
                let open_res = crate::storage::open_ledger(
                    &invocation,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    location,
                )
                .map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to open ledger for clear preview: {err}"),
                    )
                })?;

                let store = match open_res {
                    crate::storage::LedgerOpen::Ready(store) => store,
                    crate::storage::LedgerOpen::ReadOnly(store) => store,
                    crate::storage::LedgerOpen::Missing => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger database is missing; run `sr ledger init` first".into(),
                        ));
                    }
                    crate::storage::LedgerOpen::Disabled => {
                        return Err((
                            9u8,
                            "storage-failure",
                            "Ledger persistence is disabled".into(),
                        ));
                    }
                };

                let preview = store.clear_preview().map_err(|err| {
                    (
                        9u8,
                        "storage-failure",
                        format!("Failed to preview clear: {err}"),
                    )
                })?;

                if wants_json {
                    serde_json::to_string_pretty(&preview)
                        .map(|s| format!("{s}\n"))
                        .map_err(|e| (9u8, "storage-failure", e.to_string()))
                } else {
                    Ok(format!(
                        "Clear preview (entire history):\n  Total records to clear: {}\n  Events: {}\n  Candidates: {}\n  Observations: {}\n  Judgments: {}\n  Provider attempts: {}\n  Snapshots: {}\n  Session cursors: {}\n  Feedback proposals: {}\n  Calibrations: {}\nPass --apply to execute clearing all history.\n",
                        preview.total_records,
                        preview.events_count,
                        preview.candidates_count,
                        preview.observations_count,
                        preview.judgments_count,
                        preview.provider_attempts_count,
                        preview.snapshots_count,
                        preview.session_cursors_count,
                        preview.feedback_proposals_count,
                        preview.calibrations_count,
                    ))
                }
            }
        }
        _ => Err((
            2,
            "invalid-usage",
            format!("Unknown ledger subcommand: {sub_name}"),
        )),
    };

    finish_invocation(invocation, outcome)
}

fn replay_command(
    clock: &EntryClock,
    replay_matches: &clap::ArgMatches,
) -> Result<String, Failure> {
    timely(clock)?;
    let file_str = replay_matches
        .get_one::<String>("file")
        .ok_or_else(|| (2, "invalid-usage", "Missing required case file".into()))?;
    let case_path = Path::new(file_str);

    let case = crate::replay::ReplayCase::load_from_file(case_path).map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;

    let policy = if let Some(p) = replay_matches.get_one::<String>("policy") {
        let pol = crate::replay::ReplayPolicy::load_from_file(Path::new(p)).map_err(|err| {
            let kind = err.kind();
            (kind.exit_code() as u8, kind.as_str(), err.to_string())
        })?;
        Some(pol)
    } else {
        None
    };

    let compare_policy = if let Some(p) = replay_matches.get_one::<String>("compare-policy") {
        let pol = crate::replay::ReplayPolicy::load_from_file(Path::new(p)).map_err(|err| {
            let kind = err.kind();
            (kind.exit_code() as u8, kind.as_str(), err.to_string())
        })?;
        Some(pol)
    } else {
        None
    };

    let outcome =
        crate::replay::execute_replay_comparison(&case, policy.as_ref(), compare_policy.as_ref())
            .map_err(|err| {
            let kind = err.kind();
            (kind.exit_code() as u8, kind.as_str(), err.to_string())
        })?;

    let json_output = replay_matches.get_flag("json")
        || (!replay_matches.get_flag("table") && !io::stdout().is_terminal());

    if json_output {
        let wire = outcome
            .document
            .to_json()
            .map_err(|e| (2, "output-error", e.to_string()))?;
        Ok(format!("{}\n", String::from_utf8_lossy(&wire)))
    } else {
        Ok(outcome.document.render_table())
    }
}

fn eval_command(clock: &EntryClock, eval_matches: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let dataset_str = eval_matches.get_one::<String>("dataset").ok_or_else(|| {
        (
            2,
            "invalid-usage",
            "Missing required argument --dataset".into(),
        )
    })?;
    if let Some(labels_str) = eval_matches.get_one::<String>("labels") {
        return eval_frame_command(clock, eval_matches, dataset_str, labels_str);
    }
    // A live batch ranks labeled requests fresh; a replay dataset has none.
    if eval_matches.get_flag("online")
        || eval_matches.get_one::<String>("max-requests").is_some()
        || eval_matches.get_flag("robustness")
    {
        return Err((
            2,
            "invalid-usage",
            "--online and --max-requests evaluate labeled cases; pass --labels".into(),
        ));
    }
    let allow_network = eval_matches.get_flag("allow-network");

    let max_runtime_ms = if let Some(s) = eval_matches.get_one::<String>("max-runtime-ms") {
        s.parse::<u64>().map_err(|_| {
            (
                2,
                "invalid-usage",
                "Invalid --max-runtime-ms: must be a positive integer".into(),
            )
        })?
    } else {
        crate::limits::DEFAULT_EVAL_BATCH_RUNTIME_MS
    };

    let per_case_timeout_ms = if let Some(s) = eval_matches.get_one::<String>("timeout-ms") {
        Some(s.parse::<u64>().map_err(|_| {
            (
                2,
                "invalid-usage",
                "Invalid --timeout-ms: must be a positive integer".into(),
            )
        })?)
    } else {
        None
    };

    let mut config = crate::evaluation::batch::BatchConfig {
        max_requests: None,
        max_runtime_ms,
        per_case_timeout_ms,
        online: false,
        allow_network,
        evidence_origin: crate::evaluation::batch::EvidenceOrigin::Recorded,
        policy: None,
        compare_policy: None,
    };

    crate::evaluation::batch::validate_batch_config(&config)
        .map_err(|err| (2, "invalid-usage", err.to_string()))?;
    timely(clock)?;

    let policy = if let Some(p) = eval_matches.get_one::<String>("policy") {
        let pol = crate::replay::ReplayPolicy::load_from_file(Path::new(p)).map_err(|err| {
            let kind = err.kind();
            (kind.exit_code() as u8, kind.as_str(), err.to_string())
        })?;
        Some(pol)
    } else {
        None
    };

    let compare_policy = if let Some(p) = eval_matches.get_one::<String>("compare-policy") {
        let pol = crate::replay::ReplayPolicy::load_from_file(Path::new(p)).map_err(|err| {
            let kind = err.kind();
            (kind.exit_code() as u8, kind.as_str(), err.to_string())
        })?;
        Some(pol)
    } else {
        None
    };

    config.policy = policy;
    config.compare_policy = compare_policy;
    timely(clock)?;
    let reader = std::io::BufReader::new(open_eval_input(dataset_str, "dataset")?);
    timely(clock)?;

    let report = match crate::evaluation::batch::execute_evaluation_batch(reader, &config, clock) {
        Ok(rep) => rep,
        Err(err) => {
            let kind = err.kind();
            return Err((kind.exit_code() as u8, kind.as_str(), err.to_string()));
        }
    };
    render_eval_report(report, eval_matches)
}

/// Pin the selected directory and use the descriptor that was checked as a
/// regular file. A FIFO (including a raced-in replacement) cannot block open.
fn open_eval_input(path: &str, what: &str) -> Result<std::fs::File, Failure> {
    let input_error = || {
        (
            7,
            "malformed-input",
            format!("Evaluation {what} must be an accessible authorized regular file"),
        )
    };
    let absolute = std::path::absolute(path).map_err(|_| input_error())?;
    let parent = absolute.parent().ok_or_else(input_error)?;
    let parent = std::fs::canonicalize(parent).map_err(|_| input_error())?;
    let name = absolute.file_name().ok_or_else(input_error)?;
    let root = AuthorizedRoot::open_absolute(&parent).map_err(|_| input_error())?;
    AuthorizedRoots::single(root)
        .open_absolute_file(&parent.join(name))
        .map_err(|_| input_error())
}

fn read_bounded_eval_bytes(path: &str, what: &str, max_bytes: usize) -> Result<Vec<u8>, Failure> {
    use std::io::Read;
    let file = open_eval_input(path, what)?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            (
                7u8,
                "malformed-input",
                format!("Failed to read {what} {path}: {e}"),
            )
        })?;
    if bytes.len() > max_bytes {
        let kind = crate::output::ErrorKind::OversizedInput;
        return Err((
            kind.exit_code() as u8,
            kind.as_str(),
            format!("{what} {path} exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// A prior report contributes only its frozen sample. Recorded decisions,
/// judgments, paths and network settings from that report have no authority.
fn read_frozen_sample(path: &str) -> Result<crate::evaluation::FrozenSampleManifest, Failure> {
    let bytes = read_bounded_eval_bytes(path, "sample manifest", crate::output::MAX_OUTPUT_BYTES)?;
    let mut value = crate::evaluation::parse_bounded_json(
        &bytes,
        crate::limits::EVALUATION_DATASET_DEPTH.max(),
    )
    .map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    if value.get("kind").is_some() {
        if value["kind"] != "report"
            || value["schema_version"] != crate::output::SCHEMA_VERSION
            || value["actionable"] != false
            || !value["sample_manifest"].is_object()
        {
            return Err((
                7,
                "malformed-input",
                "Expected an evaluation report with a frozen sample manifest".into(),
            ));
        }
        value = value["sample_manifest"].take();
    }
    serde_json::from_value(value).map_err(|_| {
        (
            7,
            "malformed-input",
            "Invalid frozen evaluation sample manifest".into(),
        )
    })
}

/// Score a labeled case frame against independent judgments. No provider,
/// network, or persistence effect; sampling is frozen before labels join.
fn eval_frame_command(
    clock: &EntryClock,
    eval_matches: &clap::ArgMatches,
    dataset_str: &str,
    labels_str: &str,
) -> Result<String, Failure> {
    if let Some(destination) = eval_matches.get_one::<String>("calibration-output") {
        return eval_calibration_export_command(
            clock,
            eval_matches,
            dataset_str,
            labels_str,
            destination,
        );
    }
    match (
        eval_matches.get_one::<String>("replay-evidence"),
        eval_matches.get_one::<String>("compare-policy"),
    ) {
        (Some(evidence), Some(policy)) => {
            return eval_judged_replay_command(
                clock,
                eval_matches,
                dataset_str,
                labels_str,
                evidence,
                policy,
            );
        }
        (Some(_), None) => {
            return Err(invalid(
                "--replay-evidence requires --compare-policy or --calibration-output",
            ));
        }
        (None, Some(_)) => {
            return Err(invalid(
                "Comparing a labeled frame requires --replay-evidence",
            ));
        }
        (None, None) => {}
    }
    let parse_count = |name: &str| -> Result<Option<u64>, Failure> {
        eval_matches
            .get_one::<String>(name)
            .map(|value| {
                value.parse::<u64>().map_err(|_| {
                    (
                        2,
                        "invalid-usage",
                        format!("Invalid --{name}: must be a non-negative integer"),
                    )
                })
            })
            .transpose()
    };
    let sample_size = parse_count("sample-size")?;
    let seed = parse_count("seed")?;
    use crate::evaluation::batch::{FrameSampling, FrameSelection};
    let sampling = match sample_size {
        Some(0) => {
            return Err((
                2,
                "invalid-usage",
                "Invalid --sample-size: must be positive".into(),
            ));
        }
        Some(n) => FrameSelection::Draw(FrameSampling {
            sample_size: usize::try_from(n).unwrap_or(usize::MAX),
            seed,
        }),
        None => match eval_matches.get_one::<String>("sample-manifest") {
            Some(path) => FrameSelection::Reuse(Box::new(read_frozen_sample(path)?)),
            None => FrameSelection::All,
        },
    };
    if eval_matches.get_flag("online") {
        return eval_live_command(clock, eval_matches, dataset_str, labels_str, sampling);
    }
    if eval_matches.get_one::<String>("max-requests").is_some()
        || eval_matches.get_flag("robustness")
        || eval_matches
            .get_one::<String>("description-overlay")
            .is_some()
        || eval_matches
            .get_one::<String>("ranking-experiment")
            .is_some()
    {
        return Err((
            2,
            "invalid-usage",
            "--max-requests, --robustness, --description-overlay and --ranking-experiment apply to a live batch; add --online".into(),
        ));
    }
    if eval_matches.get_one::<String>("max-runtime-ms").is_some() {
        return Err((
            2,
            "invalid-usage",
            "--max-runtime-ms bounds a live or replay batch; scoring recorded decisions takes none"
                .into(),
        ));
    }
    let cases = std::io::BufReader::new(open_eval_input(dataset_str, "dataset")?);
    let labels = std::io::BufReader::new(open_eval_input(labels_str, "labels")?);
    timely(clock)?;
    let now_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let report = crate::evaluation::batch::execute_labeled_frame_evaluation(
        cases,
        labels,
        sampling,
        now_unix_ms,
    )
    .map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    timely(clock)?;
    render_eval_report(report, eval_matches)
}

fn eval_judged_replay_command(
    clock: &EntryClock,
    matches: &clap::ArgMatches,
    dataset: &str,
    labels: &str,
    evidence: &str,
    policy: &str,
) -> Result<String, Failure> {
    let policy =
        crate::replay::ReplayPolicy::load_from_file(Path::new(policy)).map_err(|error| {
            let kind = error.kind();
            (kind.exit_code() as u8, kind.as_str(), error.to_string())
        })?;
    let sample = matches
        .get_one::<String>("sample-manifest")
        .map(|path| read_frozen_sample(path))
        .transpose()?;
    let document = crate::evaluation::replay_comparison::compare_judged_replays_with_sample(
        std::io::BufReader::new(open_eval_input(dataset, "dataset")?),
        std::io::BufReader::new(open_eval_input(labels, "labels")?),
        std::io::BufReader::new(open_eval_input(evidence, "replay evidence")?),
        &policy,
        sample,
        clock,
    )
    .map_err(|error| {
        let kind = error.kind();
        (kind.exit_code() as u8, kind.as_str(), error.to_string())
    })?;
    let json =
        matches.get_flag("json") || (!matches.get_flag("table") && !io::stdout().is_terminal());
    let output = if json {
        let bytes = document
            .to_json()
            .map_err(|e| (2, "output-error", e.to_string()))?;
        format!("{}\n", String::from_utf8_lossy(&bytes))
    } else {
        let summary = &document.as_value()["loss_comparison"];
        let delta = summary["mean_loss_delta"]
            .as_f64()
            .map_or_else(|| "unknown".to_owned(), |value| format!("{value:+.4}"));
        let mut table = format!(
            "Offline judged policy comparison\nPaired advisory cases: {} / {} (unknown {})\nImproved: {}  Worsened: {}  Unchanged: {}\nCandidate minus historical mean loss: {delta}\nWhole-cohort bounds: {}\n",
            summary["paired"],
            summary["judged_advisory"],
            summary["unknown_pairs"],
            summary["improved"],
            summary["worsened"],
            summary["unchanged"],
            summary["mean_loss_delta_bounds"]
        );
        let scope = &document.as_value()["comparison_scope"];
        if scope["kind"] == "frozen-sample" {
            table.push_str(&format!(
                "Frozen sample: {} of {} primary frame cases\n",
                scope["selected_primary_cases"], scope["frame_primary_cases"]
            ));
        }
        if matches.get_flag("explain") {
            table.push_str("Lower loss favors the candidate. Missing outcomes span losses 0 to 2; recorded operational failures keep loss 2 on both arms. Explicit directives and unjudged rows have no advisory loss.\n");
        }
        table
    };
    timely(clock)?;
    Ok(output)
}

/// Prepare frozen evidence for a later calibration preview. Publication is the
/// only effect, after every input and the complete output receipt are valid.
fn eval_calibration_export_command(
    clock: &EntryClock,
    eval_matches: &clap::ArgMatches,
    dataset_str: &str,
    labels_str: &str,
    destination: &str,
) -> Result<String, Failure> {
    let replay_str = eval_matches
        .get_one::<String>("replay-evidence")
        .ok_or_else(|| {
            (
                2,
                "invalid-usage",
                "Calibration preparation requires --replay-evidence".into(),
            )
        })?;
    timely(clock)?;
    let cases = std::io::BufReader::new(open_eval_input(dataset_str, "dataset")?);
    timely(clock)?;
    let labels = std::io::BufReader::new(open_eval_input(labels_str, "labels")?);
    timely(clock)?;
    let replays = std::io::BufReader::new(open_eval_input(replay_str, "replay evidence")?);
    timely(clock)?;
    let minimum = eval_matches
        .get_one::<u32>("min-split-cases")
        .map_or_else(crate::learning::default_min_split_cases, |value| {
            *value as usize
        });
    use crate::evaluation::calibration::CalibrationExportMode;
    let mode = if eval_matches.get_flag("calibration-thresholds-only") {
        CalibrationExportMode::ThresholdsOnly
    } else {
        CalibrationExportMode::FitTrainingPriors
    };
    let prepared = crate::evaluation::calibration::prepare_calibration_export_with_options(
        cases, labels, replays, minimum, mode, clock,
    )
    .map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    timely(clock)?;
    let bytes = prepared.encoded_artifact().map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    timely(clock)?;
    let document = prepared.preparation_report(&bytes).map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    let json_output = eval_matches.get_flag("json")
        || (!eval_matches.get_flag("table") && !io::stdout().is_terminal());
    let rendered = if json_output {
        let wire = document
            .to_json()
            .map_err(|err| (2, "output-error", err.to_string()))?;
        format!("{}\n", String::from_utf8_lossy(&wire))
    } else {
        let receipt = prepared.receipt(&bytes);
        format!(
            "Calibration artifact prepared\nArtifact schema: {}\nArtifact digest: {}\nCases: {}\nMinimum cases per split: {}\nThresholds only: {}\nTraining judgments: {}\nTraining sources: {}\nOperational failures: {}\nPolicy applied: no\nHoldout evaluated: no\n",
            receipt.artifact_schema_version,
            receipt.artifact_digest,
            receipt.cases,
            receipt.min_split_cases,
            if receipt.thresholds_only { "yes" } else { "no" },
            receipt.training_judgments,
            receipt.training_sources,
            receipt.operational_failures,
        )
    };
    // Serialization and receipt rendering must also finish before publication.
    timely(clock)?;
    crate::storage::export::export_private_atomic(
        Path::new(destination),
        &bytes,
        crate::storage::export::ExportConfig {
            max_bytes: crate::limits::EVALUATION_DATASET_BYTES.max(),
        },
    )
    .map_err(|err| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    })?;
    Ok(rendered)
}

/// Rank labeled cases fresh with Jev, then score them. Consent, the credential,
/// caps and inputs are all checked before the first request; nothing is
/// written to the ledger or response cache.
fn eval_live_command(
    clock: &EntryClock,
    eval_matches: &clap::ArgMatches,
    dataset_str: &str,
    labels_str: &str,
    sampling: crate::evaluation::batch::FrameSelection,
) -> Result<String, Failure> {
    let max_requests = eval_matches
        .get_one::<String>("max-requests")
        .ok_or_else(|| invalid("A live batch requires an explicit --max-requests cap"))?
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("Invalid --max-requests: must be a positive integer"))?;
    let max_runtime_ms = match eval_matches.get_one::<String>("max-runtime-ms") {
        Some(text) => text
            .parse::<u64>()
            .ok()
            .filter(|ms| (1..=MAX_EVAL_RUNTIME_MS).contains(ms))
            .ok_or_else(|| invalid("Invalid --max-runtime-ms: must be 1 to 86400000"))?,
        None => crate::limits::DEFAULT_EVAL_BATCH_RUNTIME_MS,
    };
    // The batch owns its deadline; every ranking inside it gets a fresh,
    // shorter one that cannot outlast the batch.
    let batch_clock = DurationMillis::new(
        "max_runtime_ms",
        max_runtime_ms.saturating_add(DEFAULT_OUTPUT_CLEANUP_RESERVE_MS),
        MAX_EVAL_RUNTIME_MS + DEFAULT_OUTPUT_CLEANUP_RESERVE_MS,
    )
    .map_err(crate::runtime::RuntimeError::from)
    .and_then(|total| clock.with_total(total))
    .map_err(|_| invalid("Invalid live batch deadline"))?;
    let clock = &batch_clock;

    let mut sources = ConfigSources::default();
    environment_sources(&mut sources)?;
    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let user_root = user_config_root()?;
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    // A live batch records no cache or ledger history, but it is not
    // stateless: its sends stay subject to a configured shared attempt
    // allowance, which persistent runtime state enforces.
    let flags = crate::privacy::EffectFlags {
        allow_network: eval_matches.get_flag("allow-network"),
        no_cache: true,
        no_ledger: true,
        ..Default::default()
    };
    let gate = crate::effects::EffectGate::new(flags, crate::effects::Scope::Rank)
        .map_err(|_| invalid("Conflicting live batch effects"))?;
    let config = ConfigFiles::new(workspace.clone(), user_root.clone())
        .load(clock, sources.clone())
        .map_err(|_| {
            (
                2,
                "invalid-configuration",
                "The configuration is invalid; run `sr doctor --config`".into(),
            )
        })?;
    if !matches!(
        gate.network_consent(&config),
        crate::privacy::NetworkConsent::Authorized(_)
    ) {
        return Err((
            8,
            "network-denied",
            "A live batch needs --allow-network or trusted network authorization".into(),
        ));
    }
    if config.credential().is_none() {
        return Err((
            4,
            "credential-absent",
            "A live batch needs the selected provider credential".into(),
        ));
    }
    let eval_error = |err: crate::evaluation::EvaluationError| {
        let kind = err.kind();
        (kind.exit_code() as u8, kind.as_str(), err.to_string())
    };
    let cases = crate::evaluation::batch::parse_live_cases_streaming(std::io::BufReader::new(
        open_eval_input(dataset_str, "dataset")?,
    ))
    .map_err(eval_error)?;
    let mut replay_archive = eval_matches
        .get_one::<String>("save-replay-evidence")
        .map(|path| crate::evaluation::replay_archive::ReplayArchive::new(Path::new(path), &cases))
        .transpose()
        .map_err(eval_error)?;
    let mut archive_error = None;
    let labels = std::io::BufReader::new(open_eval_input(labels_str, "labels")?);
    timely(clock)?;
    let baseline_manifest = eval_matches.get_one::<String>("roster").map(PathBuf::from);
    let description_overlays = eval_matches
        .get_one::<String>("description-overlay")
        .map(|path| {
            let bytes = read_bounded_eval_bytes(
                path,
                "description overlay",
                crate::experiments::DESCRIPTION_OVERLAY_MAX_BYTES,
            )?;
            let overlays =
                crate::experiments::DescriptionOverlays::parse(&bytes).map_err(|error| {
                    let kind = error.kind();
                    (kind.exit_code() as u8, kind.as_str(), error.to_string())
                })?;
            Ok::<_, Failure>(overlays)
        })
        .transpose()?;
    let ranking_experiment = match eval_matches
        .get_one::<String>("ranking-experiment")
        .map(String::as_str)
    {
        Some("multiview") => Some(crate::evaluation::batch::RankingExperiment::MultiviewRetrieval),
        Some("passages") => Some(crate::evaluation::batch::RankingExperiment::PassageExcerpts),
        None => None,
        Some(_) => return Err(invalid("Unknown ranking experiment")),
    };
    let variant_manifests = [
        (
            "decoy-roster",
            crate::evaluation::batch::VariantKind::DecoyRoster,
        ),
        (
            "lookalike-roster",
            crate::evaluation::batch::VariantKind::LookalikeRoster,
        ),
        (
            "hostile-roster",
            crate::evaluation::batch::VariantKind::HostileDescriptionRoster,
        ),
    ]
    .into_iter()
    .filter_map(|(flag, kind)| {
        eval_matches
            .get_one::<String>(flag)
            .map(|path| (kind, PathBuf::from(path)))
    })
    .collect();
    let now_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let frame = crate::evaluation::batch::prepare_live_frame(&cases, labels, sampling, now_unix_ms)
        .map_err(eval_error)?;
    let rosters = eval_rosters::EvaluationRosters::resolve(
        clock,
        &workspace,
        home.as_deref(),
        config.effective().roster_roots(),
        frame.judged_cases(),
        baseline_manifest.as_deref(),
        &variant_manifests,
        description_overlays.as_ref(),
        ranking_experiment,
    )?;
    let per_case_ms = config.effective().timeout_ms();
    let complete_stages = eval_matches.get_flag("complete-stages");
    let limits = crate::evaluation::batch::LiveBatchLimits {
        max_requests: max_requests as usize,
        max_runtime_ms,
        attempts_per_case: crate::limits::DEFAULT_HTTP_ATTEMPTS as usize,
        fit_threshold: config.effective().fits(),
        gate_threshold: config.effective().gate(),
        robustness_variants: eval_matches.get_flag("robustness"),
        complete_stages,
    };
    // The preview runs the same pipeline as a stateless dry run: no network.
    let preview_gate = crate::effects::EffectGate::new(
        crate::privacy::EffectFlags {
            dry_run: true,
            ..Default::default()
        },
        crate::effects::Scope::Rank,
    )
    .map_err(|_| invalid("Conflicting live batch effects"))?;
    let case_args = |case: &crate::evaluation::batch::LiveEvaluationCase,
                     variant: Option<crate::evaluation::batch::VariantKind>,
                     gate: crate::effects::EffectGate| {
        crate::pipeline::RankArgs {
            workspace: workspace.clone(),
            user_config_root: user_root.clone(),
            home: home.clone(),
            cache_dir: None,
            ledger_dir: None,
            sources: sources.clone(),
            gate,
            source_options: crate::context::source::SourceOptions {
                // Names the case; its bytes are supplied in memory.
                context: Some(crate::roster::LocalPath::new(PathBuf::from(format!(
                    "eval-case:{}",
                    case.key.case_id
                )))),
                ..Default::default()
            },
            require_skills: Vec::new(),
            shortlist_ids: Vec::new(),
            roster_file: variant
                .and_then(|kind| variant_manifests.get(&kind).cloned())
                .or_else(|| baseline_manifest.clone()),
            explain: false,
            why_not: None,
            cursor: None,
            output_json: true,
            output_table: false,
            dry_run: gate.policy().flags().dry_run,
            save_case: None,
        }
    };
    let previews = std::cell::RefCell::new(PreviewedRequests::new());
    let overlay_for = |variant| {
        if variant == Some(crate::evaluation::batch::VariantKind::DescriptionOverlay) {
            description_overlays.as_ref()
        } else {
            None
        }
    };
    let experiment_for = |variant| {
        ranking_experiment.filter(|experiment| variant == Some(experiment.variant_kind()))
    };
    let mut report = crate::evaluation::batch::execute_prepared_live_frame(
        frame,
        crate::evaluation::batch::LiveRosters::ByHarness(&rosters.ids),
        crate::evaluation::batch::EvaluationVariants {
            rosters: &rosters.variant_ids,
            wire: true,
            description_overlays: description_overlays.as_ref(),
            ranking_experiment,
        },
        limits,
        clock,
        |case, variant| {
            preview_live_case(
                clock,
                per_case_ms,
                case_args(case, variant, preview_gate),
                case,
                &previews,
                variant,
                rosters.digest(case, variant),
                overlay_for(variant),
                experiment_for(variant),
                complete_stages,
            )
        },
        |case, variant| {
            // A changed context can alter retrieval and disclosure. A roster
            // snapshot alone never authorizes a request without its preview.
            let Some(expected) = crate::evaluation::replay_archive::live_frame_digest(case)
                .ok()
                .and_then(|digest| previews.borrow().get(&(digest, variant)).copied())
            else {
                return crate::evaluation::batch::LiveRankOutcome {
                    decision: "unavailable".into(),
                    error_kind: Some("superseded".into()),
                    preview_refused: true,
                    ..Default::default()
                };
            };
            let capture_primary = variant.is_none()
                && replay_archive
                    .as_ref()
                    .is_some_and(|archive| archive.wants_case(case));
            let mut capture = crate::pipeline::EvaluationReplayCapture::default();
            let outcome = rank_live_case(
                clock,
                per_case_ms,
                case_args(case, variant, gate),
                case,
                Some(expected),
                variant.map_or(crate::jev::codec::WireVariant::Canonical, |kind| {
                    kind.wire_variant()
                }),
                overlay_for(variant),
                experiment_for(variant),
                complete_stages,
                capture_primary.then_some(&mut capture),
            );
            if capture_primary
                && let Some(archive) = replay_archive.as_mut()
                && let Err(error) = archive.record(&case.key, capture)
            {
                archive_error.get_or_insert(error);
            }
            outcome
        },
    )
    .map_err(eval_error)?;
    if let Some(error) = archive_error {
        return Err(eval_error(error));
    }
    if let Some(preflight) = report.disclosure_preflight.as_mut() {
        preflight.roster_snapshots = rosters.report_snapshots();
    }
    if let Some(archive) = replay_archive {
        publish_live_replay_archive(report, archive, eval_matches, clock)
    } else {
        render_eval_report(report, eval_matches)
    }
}

/// An export failure after paid inference retains the evaluation and accounting
/// in the nonzero-exit report. A durability error can leave a published file.
fn publish_live_replay_archive(
    mut report: crate::evaluation::batch::EvaluationBatchReport,
    archive: crate::evaluation::replay_archive::ReplayArchive,
    eval_matches: &clap::ArgMatches,
    clock: &EntryClock,
) -> Result<String, Failure> {
    let mut receipt = archive.receipt();
    receipt.publication_status = "published".into();
    report.replay_archive = Some(receipt);
    // Validate and render the successful receipt before the publication effect.
    let rendered = render_eval_report(report.clone(), eval_matches)?;
    let mut publication_status = "not-published";
    let publication = timely(clock).and_then(|()| {
        publication_status = "unconfirmed";
        archive.publish().map_err(|error| {
            let kind = error.kind();
            (kind.exit_code() as u8, kind.as_str(), error.to_string())
        })?;
        publication_status = "published-late";
        timely(clock)?;
        Ok(())
    });
    match publication {
        Ok(()) => Ok(rendered),
        Err((code, kind, message)) => {
            if let Some(receipt) = report.replay_archive.as_mut() {
                receipt.publication_status = publication_status.into();
            }
            report.run_status = crate::output::RunStatus::Partial;
            report.error = Some(crate::evaluation::batch::ReportError {
                code,
                kind: kind.into(),
                message,
                hint: "Inspect the replay destination before retrying; it is never overwritten. Incurred evaluation usage is retained in this report.".into(),
                retryable: false,
            });
            let rendered = render_eval_report(report, eval_matches)?;
            Err((code, kind, rendered))
        }
    }
}

/// Run one case's pipeline under its own deadline, bounded by the batch's.
/// A bare failure yields its error kind.
fn run_case_pipeline(
    batch: &EntryClock,
    per_case_ms: u64,
    args: crate::pipeline::RankArgs,
    case: &crate::evaluation::batch::LiveEvaluationCase,
    evidence: &mut crate::pipeline::StageEvidence,
    expected_wide_digest: Option<crate::pipeline::WidePreview>,
    wire_variant: crate::jev::codec::WireVariant,
    description_overlays: Option<&crate::experiments::DescriptionOverlays>,
    ranking_experiment: Option<crate::evaluation::batch::RankingExperiment>,
    complete_stages: bool,
    capture: Option<&mut crate::pipeline::EvaluationReplayCapture>,
) -> Result<OutputDocument, &'static str> {
    let remaining = batch.remaining_until_expiry().as_millis();
    let total = per_case_ms.min(remaining);
    let clock = DurationMillis::new("case_timeout_ms", total, crate::config::MAX_TIMEOUT_MS)
        .and_then(|total_ms| {
            DurationMillis::new(
                "case_cleanup_reserve_ms",
                DEFAULT_OUTPUT_CLEANUP_RESERVE_MS.min(total / 2).max(1),
                DEFAULT_OUTPUT_CLEANUP_RESERVE_MS,
            )
            .map(|reserve| (total_ms, reserve))
        })
        .map_err(crate::runtime::RuntimeError::from)
        .and_then(|(total_ms, reserve)| EntryClock::capture_with(total_ms, reserve))
        .map_err(|_| "timeout")?;
    let context = serde_json::to_vec(&case.context).map_err(|_| "malformed-input")?;
    let mut input = crate::pipeline::EvaluationInput::with_wire_variant(context, wire_variant);
    if let Some(overlays) = description_overlays {
        input = input.with_description_overlays(overlays.clone());
    }
    if let Some(experiment) = ranking_experiment {
        input = input.with_ranking_experiment(experiment);
    }
    if complete_stages {
        input = input.with_complete_stages();
    }
    let invocation = crate::runtime::ProcessInvocation::from_clock(clock).map_err(|_| "timeout")?;
    let outcome = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
        .and_then(|cx| {
            invocation.block_on_cancellable(&cx, async {
                if let Some(capture) = capture {
                    crate::pipeline::execute_pipeline_with_context_and_capture(
                        &invocation,
                        &cx,
                        args,
                        None,
                        input,
                        evidence,
                        expected_wide_digest,
                        capture,
                    )
                    .await
                } else {
                    crate::pipeline::execute_pipeline_with_context(
                        &invocation,
                        &cx,
                        args,
                        None,
                        input,
                        evidence,
                        expected_wide_digest,
                    )
                    .await
                }
            })
        });
    finish_live_case_invocation(invocation, outcome)
}

/// A live evaluation cannot publish late advice, but its completed accounting
/// and bounded failure receipt survive a cleanup timeout, just as rank's do.
fn finish_live_case_invocation(
    invocation: crate::runtime::ProcessInvocation,
    outcome: Result<OutputDocument, Failure>,
) -> Result<OutputDocument, &'static str> {
    // Live evaluations disable the ledger; there is no prepared row to reconcile.
    finish_rank_invocation(invocation, outcome, false).map_err(|(_, kind, _)| kind)
}

/// A case's disclosure preview with no network: its receipt, `None` when the
/// preview ends locally without a request, or the refusal's kind.
fn preview_live_case(
    batch: &EntryClock,
    per_case_ms: u64,
    args: crate::pipeline::RankArgs,
    case: &crate::evaluation::batch::LiveEvaluationCase,
    previews: &std::cell::RefCell<PreviewedRequests>,
    variant: Option<crate::evaluation::batch::VariantKind>,
    roster_digest: Option<[u8; 32]>,
    description_overlays: Option<&crate::experiments::DescriptionOverlays>,
    ranking_experiment: Option<crate::evaluation::batch::RankingExperiment>,
    complete_stages: bool,
) -> Result<Option<Value>, String> {
    let mut unused = crate::pipeline::StageEvidence::default();
    let document = run_case_pipeline(
        batch,
        per_case_ms,
        args,
        case,
        &mut unused,
        roster_digest.map(crate::pipeline::WidePreview::Roster),
        variant.map_or(crate::jev::codec::WireVariant::Canonical, |kind| {
            kind.wire_variant()
        }),
        description_overlays,
        ranking_experiment,
        complete_stages,
        None,
    )?;
    let value = document.as_value();
    // The exact wide request this preview would send binds the live send.
    let wide = value["provider_request"]["stages"]
        .as_array()
        .and_then(|stages| stages.iter().find(|stage| stage["stage"] == "wide"))
        .and_then(|stage| stage["request"].as_str());
    // Record a binding only after the entire preview has been accepted.
    // Every preview carries a `disclosure` key; it is null when the run ends
    // locally, which must fall through to the local decision below rather
    // than count as a receipt (or admit a local `unavailable`).
    let receipt =
        if let Some(receipt) = value.get("disclosure").filter(|receipt| !receipt.is_null()) {
            let mut receipt = receipt.clone();
            if let (Some(object), Some(request)) = (receipt.as_object_mut(), wide) {
                object.insert("wide_request_bytes".into(), Value::from(request.len()));
            }
            Some(receipt)
        } else {
            let local = value.get("local_decision").unwrap_or(value);
            match local["decision"].as_str() {
                Some("unavailable") | None => {
                    return Err(local["error"]["kind"]
                        .as_str()
                        .unwrap_or("unavailable")
                        .to_owned());
                }
                Some(_) => None,
            }
        };
    // A preview that ends locally binds too. A later wide send must fail.
    let request = wide.map(|request| *blake3::hash(request.as_bytes()).as_bytes());
    let preview = match roster_digest {
        Some(roster) => crate::pipeline::WidePreview::Bound { request, roster },
        None => request
            .map(crate::pipeline::WidePreview::Digest)
            .unwrap_or(crate::pipeline::WidePreview::NoRequest),
    };
    let digest = crate::evaluation::replay_archive::live_frame_digest(case)
        .map_err(|_| "malformed-input".to_owned())?;
    // A whitespace perturbation can already equal its original. It cannot
    // overwrite a different binding for that same context and variant.
    if *previews
        .borrow_mut()
        .entry((digest, variant))
        .or_insert(preview)
        != preview
    {
        return Err("superseded".into());
    }
    Ok(receipt)
}

/// One case's fresh ranking under its own deadline, bounded by the batch's.
fn rank_live_case(
    batch: &EntryClock,
    per_case_ms: u64,
    args: crate::pipeline::RankArgs,
    case: &crate::evaluation::batch::LiveEvaluationCase,
    expected_wide_digest: Option<crate::pipeline::WidePreview>,
    wire_variant: crate::jev::codec::WireVariant,
    description_overlays: Option<&crate::experiments::DescriptionOverlays>,
    ranking_experiment: Option<crate::evaluation::batch::RankingExperiment>,
    complete_stages: bool,
    mut capture: Option<&mut crate::pipeline::EvaluationReplayCapture>,
) -> crate::evaluation::batch::LiveRankOutcome {
    let started = std::time::Instant::now();
    let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut evidence = crate::pipeline::StageEvidence::default();
    let document = run_case_pipeline(
        batch,
        per_case_ms,
        args,
        case,
        &mut evidence,
        expected_wide_digest,
        wire_variant,
        description_overlays,
        ranking_experiment,
        complete_stages,
        capture.as_deref_mut(),
    );
    if let Some(capture) = capture {
        settle_live_replay_capture(capture, &document);
    }
    live_rank_outcome(document, evidence, elapsed())
}

/// Cleanup can suppress a late ranked decision after the pipeline produced
/// its capture. Preserve the settled unavailable outcome and its paid usage;
/// never archive a successful historical decision the CLI did not publish.
fn settle_live_replay_capture(
    capture: &mut crate::pipeline::EvaluationReplayCapture,
    document: &Result<OutputDocument, &'static str>,
) {
    let Ok(document) = document else {
        capture.replay = None;
        return;
    };
    let Some(replay) = capture.replay.as_mut() else {
        return;
    };
    replay.historical_decision = document.as_value().clone();
    let checked = crate::replay::frozen::FrozenReplayInputs::redact_history(replay)
        .and_then(|()| crate::replay::frozen::FrozenReplayInputs::seal(replay))
        .and_then(|()| replay.validate());
    if let Err(error) = checked {
        let kind = error.kind();
        capture.replay = None;
        capture.error = Some((kind.exit_code() as u8, kind.as_str(), error.to_string()));
    }
}

/// Convert a settled live case without dropping observed stages on a bare
/// failure or inventing the missing document's provider usage.
fn live_rank_outcome(
    document: Result<OutputDocument, &'static str>,
    evidence: crate::pipeline::StageEvidence,
    elapsed_ms: u64,
) -> crate::evaluation::batch::LiveRankOutcome {
    use crate::evaluation::batch::LiveRankOutcome;
    let document = match document {
        Ok(document) => document,
        Err(kind) => {
            return LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some(kind.to_owned()),
                elapsed_ms,
                // Candidates are admitted just before the first request, so a
                // run that got that far may have sent some without reporting
                // them: its attempts are unknown, never zero. A preview
                // refusal stops before any attempt, so it cost nothing.
                attempts_unknown: !evidence.admitted.is_empty() && !evidence.preview_refused,
                preview_refused: evidence.preview_refused,
                evidence: (!evidence.admitted.is_empty()).then_some(evidence),
                ..LiveRankOutcome::default()
            };
        }
    };
    let value = document.as_value();
    let usage = |name: &str| value["usage"][name].as_u64().unwrap_or(0);
    LiveRankOutcome {
        decision: value["decision"]
            .as_str()
            .unwrap_or("unavailable")
            .to_owned(),
        suggested_skills: value["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|skill| skill["skill_id"].as_str().map(str::to_owned))
            .collect(),
        requests: usize::try_from(usage("requests")).unwrap_or(usize::MAX),
        http_attempts: usize::try_from(usage("http_attempts")).unwrap_or(usize::MAX),
        unknown_usage_attempts: usize::try_from(usage("unknown_usage_attempts"))
            .unwrap_or(usize::MAX),
        input_tokens: usage("input_tokens"),
        output_tokens: usage("output_tokens"),
        error_kind: value["error"]["kind"].as_str().map(str::to_owned),
        elapsed_ms,
        preview_refused: evidence.preview_refused,
        evidence: Some(evidence),
        // The decision document reports its own usage.
        attempts_unknown: false,
    }
}

/// A streaming digest of the full row binds each context without retaining
/// another copy of its private text. Wire and roster arms use distinct keys.
type PreviewedRequests = std::collections::BTreeMap<
    (String, Option<crate::evaluation::batch::VariantKind>),
    crate::pipeline::WidePreview,
>;

/// The longest live or replay batch deadline accepted: one day.
const MAX_EVAL_RUNTIME_MS: u64 = 86_400_000;

fn render_eval_report(
    mut report: crate::evaluation::batch::EvaluationBatchReport,
    eval_matches: &clap::ArgMatches,
) -> Result<String, Failure> {
    if eval_matches.get_flag("explain") {
        report.explain();
    }
    let doc = report
        .to_document()
        .map_err(|e| (2, "output-error", e.to_string()))?;

    let json_output = eval_matches.get_flag("json")
        || (!eval_matches.get_flag("table") && !io::stdout().is_terminal());

    if json_output {
        let wire = doc
            .to_json()
            .map_err(|e| (2, "output-error", e.to_string()))?;
        Ok(format!("{}\n", String::from_utf8_lossy(&wire)))
    } else {
        let mut table = doc.render_table();
        if let Some(comparison) = &report.replay_policy_comparison {
            table.push_str(&format!(
                "\nPolicy comparison: {} changed, {} unchanged, {} unknown across {} requested cases\n",
                comparison.changed_recommendations,
                comparison.unchanged_recommendations,
                comparison.unknown_cases,
                comparison.cases_requested,
            ));
            for change in &comparison.change_details {
                table.push_str(&format!(
                    "{:?}: {} {:?} -> {} {:?}\n",
                    change.case_id,
                    change.baseline.decision,
                    change.baseline.skill_ids,
                    change.comparison.decision,
                    change.comparison.skill_ids,
                ));
            }
            if comparison.change_details_omitted > 0 {
                table.push_str(&format!(
                    "Change details omitted: {}\n",
                    comparison.change_details_omitted
                ));
            }
        }
        if let Some(archive) = &report.replay_archive {
            table.push_str(&format!(
                "\nReplay archive: {} / {} declared primary cases; {} missing; {} bytes\nArchive status: {}; publication: {}\nArtifact digest: {}\n",
                archive.captured_cases, archive.declared_primary_cases, archive.missing_cases,
                archive.bytes, if archive.complete { "complete" } else { "partial" },
                archive.publication_status, archive.artifact_digest,
            ));
            if !archive.capture_failures.is_empty() {
                table.push_str(&format!(
                    "Capture failures: {:?}\n",
                    archive.capture_failures
                ));
            }
        }
        if let Some(overlay) = report
            .baselines
            .as_ref()
            .and_then(|baselines| baselines.description_overlay.as_ref())
        {
            table.push_str(&format!(
                "\nDESCRIPTION OVERLAY (evaluation only)\nPaired cases: {} / {}; unknown: {}\n",
                overlay.paired_cases, overlay.cohort_cases, overlay.unknown_cases,
            ));
            for (name, score, usage) in [
                ("Original", &overlay.baseline, &overlay.baseline_accounting),
                ("Overlay", &overlay.overlay, &overlay.overlay_accounting),
            ] {
                let loss = score
                    .mean_loss
                    .map_or_else(|| "unknown".to_owned(), |v| format!("{v:.4}"));
                table.push_str(&format!(
                    "{name}: mean loss {loss}; failed {} ; unevaluated {}; HTTP attempts {}\n",
                    score.operational_failures, score.not_evaluated_cases, usage.http_attempts,
                ));
            }
            let delta = overlay.mean_loss_delta.map_or_else(
                || "unknown (incomplete cohort)".to_owned(),
                |v| format!("{v:+.4}"),
            );
            table.push_str(&format!(
                "Overlay minus original loss: {delta}\nFresh paired evidence; no promotion gate established. Use --json for coverage, disclosure and provenance.\n",
            ));
        }
        if let Some(experiment) = report
            .baselines
            .as_ref()
            .and_then(|baselines| baselines.ranking_experiment.as_ref())
        {
            table.push_str(&format!(
                "\nRANKING EXPERIMENT: {} (evaluation only)\nAlgorithm: {}\nPaired cases: {} / {}; unknown: {}\n",
                experiment.experiment.as_str(),
                experiment.algorithm_version,
                experiment.paired_cases,
                experiment.cohort_cases,
                experiment.unknown_cases,
            ));
            for (name, score, usage) in [
                (
                    "Baseline",
                    &experiment.baseline,
                    &experiment.baseline_accounting,
                ),
                (
                    "Intervention",
                    &experiment.intervention,
                    &experiment.intervention_accounting,
                ),
            ] {
                let loss = score
                    .mean_loss
                    .map_or_else(|| "unknown".to_owned(), |value| format!("{value:.4}"));
                table.push_str(&format!(
                    "{name}: mean loss {loss}; failed {}; unevaluated {}; HTTP attempts {}\n",
                    score.operational_failures, score.not_evaluated_cases, usage.http_attempts,
                ));
            }
            if let Some(views) = &experiment.application.multiview {
                table.push_str(&format!(
                    "Multiview active cases: {}; full-roster cases: {}; unknown diagnostics: {}\n",
                    views.activated_cases, views.inactive_cases, views.diagnostics_unknown_cases,
                ));
            }
            if let Some(passages) = &experiment.application.passages {
                table.push_str(&format!(
                    "Passage skills: {} selected; {} opening fallbacks; {} removed by request trimming\n",
                    passages.selected_skills, passages.fallback_skills, passages.trimmed_skills,
                ));
                table.push_str(&format!(
                    "Prepared requests including a selected passage: {}; unknown stage evidence: {}\n",
                    passages.cases_with_included_passage, experiment.application.unknown_cases,
                ));
            }
            let delta = experiment.mean_loss_delta.map_or_else(
                || "unknown (incomplete cohort)".to_owned(),
                |value| format!("{value:+.4}"),
            );
            table.push_str(&format!(
                "Intervention minus baseline loss: {delta}\nFresh paired evidence; no promotion gate established. Use --json for coverage, disclosure and provenance.\n",
            ));
        }
        Ok(table)
    }
}

fn demo_command(clock: &EntryClock, demo_matches: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let case_str = demo_matches
        .get_one::<String>("case")
        .map(String::as_str)
        .ok_or_else(|| {
            (
                2,
                "invalid-usage",
                "Missing required argument --case".into(),
            )
        })?;
    let case = crate::demo::DemoCase::parse(case_str)
        .ok_or_else(|| (2, "invalid-usage", format!("Unknown demo case: {case_str}")))?;

    let doc =
        crate::demo::generate_demo_doc(case).map_err(|e| (2, "output-error", e.to_string()))?;

    let json_output = demo_matches.get_flag("json")
        || (!demo_matches.get_flag("table") && !io::stdout().is_terminal());

    if json_output {
        let wire = doc
            .to_json()
            .map_err(|e| (2, "output-error", e.to_string()))?;
        Ok(format!("{}\n", String::from_utf8_lossy(&wire)))
    } else {
        Ok(doc.render_table())
    }
}

fn doctor_command(clock: &EntryClock, doctor: &clap::ArgMatches) -> Result<String, Failure> {
    let flags = crate::privacy::EffectFlags {
        offline: doctor.get_flag("offline"),
        allow_network: doctor.get_flag("allow-network"),
        dry_run: false,
        no_cache: false,
        no_ledger: false,
        no_persist: false,
        save_case: false,
    };
    // Doctor never sends a request; the gate reports what ranking would permit.
    let gate = crate::effects::EffectGate::new(flags, crate::effects::Scope::Rank).map_err(
        |conflicts| {
            let first = conflicts
                .first()
                .expect("from_flags reports at least one conflict on error");
            (2u8, "invalid-usage", first.to_string())
        },
    )?;
    let sources = rank_config_sources(Some(doctor))?;
    timely(clock)?;
    // The current directory is the exact workspace. Never run Git or search ancestors.
    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let files = ConfigFiles::new(workspace.clone(), user_config_root()?);
    let resolved = files.load(clock, sources)?;
    timely(clock)?;
    let json_output =
        doctor.get_flag("json") || (!doctor.get_flag("table") && !io::stdout().is_terminal());
    if doctor.get_flag("descriptions") {
        let home = std::env::var_os("HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let manifest = doctor.get_one::<String>("roster").map(Path::new);
        let (_, roster) = roster_manifest::for_inspection(
            clock,
            &workspace,
            home.as_deref(),
            resolved.effective().roster_roots(),
            manifest,
            None,
        )?;
        let entries: Vec<crate::experiments::SkillDescriptionEntry> = roster
            .advisory()
            .map(|skill| crate::experiments::SkillDescriptionEntry {
                skill_id: skill.binding.id.as_str().to_owned(),
                invocation_name: skill.binding.invocation.as_str().to_owned(),
                content_hash: skill.record.source_content.as_str().to_owned(),
                description: skill.record.description_full.as_str().to_owned(),
                tags: skill
                    .record
                    .tags
                    .iter()
                    .map(|t| t.as_str().to_owned())
                    .collect(),
            })
            .collect();
        let mut diag = crate::experiments::inspect_roster_descriptions(&entries);
        let location = doctor
            .get_one::<String>("dir")
            .map_or(crate::storage::LedgerLocation::Platform, |directory| {
                crate::storage::LedgerLocation::Directory(PathBuf::from(directory))
            });
        let revisions = entries
            .iter()
            .map(|entry| crate::experiments::DescriptionRevision {
                skill_id: entry.skill_id.clone(),
                invocation_name: entry.invocation_name.clone(),
                content_hash: entry.content_hash.clone(),
            })
            .collect();
        let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
            .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
        let history = invocation
            .request_cx()
            .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
            .and_then(|cx| {
                crate::storage::ledger::description_diagnostics::inspect_description_history(
                    &invocation,
                    &cx,
                    location.clone(),
                    workspace.to_string_lossy().into_owned(),
                    revisions,
                )
                .map_err(|error| match error {
                    crate::storage::StoreError::Cancelled
                    | crate::storage::StoreError::Runtime(_) => (
                        6u8,
                        "timeout",
                        "Description history inspection exceeded its deadline".into(),
                    ),
                    error => (
                        9u8,
                        "storage-failure",
                        storage_failure("Cannot inspect description history", &error, &location),
                    ),
                })
            });
        let history = finish_invocation(invocation, history)?;
        if history.is_none() && doctor.get_one::<String>("dir").is_some() {
            return Err((
                9u8,
                "storage-failure",
                "No ledger exists at the requested location; use an initialized ledger for recorded description comparisons".into(),
            ));
        }
        diag.ranking_history =
            Some(history.unwrap_or_else(crate::experiments::DescriptionRankingHistory::missing));
        timely(clock)?;
        if json_output {
            let val =
                serde_json::to_value(&diag).map_err(|e| (9u8, "storage-failure", e.to_string()))?;
            let bytes = crate::output::encode(&val).map_err(|_| {
                (
                    7u8,
                    "output-limit",
                    "Description diagnostics exceed the output limit".into(),
                )
            })?;
            return Ok(format!("{}\n", String::from_utf8_lossy(&bytes)));
        }
        let mut output = format!(
            "Description diagnostics: inspected={} duplicate_wide_prefixes={} short_or_missing={} missing_tags={}\n",
            diag.inspected_skills,
            diag.duplicate_wide_prefixes,
            diag.missing_or_short_descriptions,
            diag.missing_tags,
        );
        for finding in &diag.findings {
            output.push_str(&format!(
                "  {}\t{}\t{}\t{}\n",
                finding.skill_id, finding.invocation_name, finding.kind, finding.detail
            ));
        }
        if let Some(history) = &diag.ranking_history {
            if history.status == "missing-ledger" {
                output.push_str("Recorded disagreements: unavailable (no ledger); local description checks are complete.\n");
            } else {
                output.push_str(&format!(
                    "Recorded comparisons: events={} paired={} corrections={} rank_reversals={} fit_rejections={} none_rejections={}\n",
                    history.events_inspected, history.paired_events, history.correction_events,
                    history.rank_reversal_events, history.fit_rejection_events, history.none_rejection_events,
                ));
                output.push_str(&format!(
                    "Evidence limits: missing_stages={} partial_stages={} stale_revision_candidates={} unmatched_candidates={} paired_unknown_context={} paired_incomplete_context={} missing_fits={} truncated={}\n",
                    history.missing_stage_events, history.partial_stage_events,
                    history.stale_revision_candidates, history.unmatched_candidates,
                    history.unknown_context_events, history.incomplete_context_events,
                    history.missing_fit_observations, history.events_truncated,
                ));
                for correction in &history.corrections {
                    output.push_str(&format!(
                        "  {}\t{}\trerank-correction-candidate\t{} / {} paired observations; order={} fit={} none={}\n",
                        correction.skill_id, correction.invocation_name,
                        correction.correction_events, correction.paired_observations,
                        correction.rank_reversal_events, correction.fit_rejection_events,
                        correction.none_rejection_events,
                    ));
                    for example in &correction.examples {
                        output.push_str(&format!(
                            "    event={} wide={:.3} rerank={:.3} fit={} exclusion={} overtaken_by={}\n",
                            example.event_id, example.wide_probability, example.rerank_probability,
                            example.fit.map_or_else(|| "unknown".into(), |fit| format!("{fit:.3}")),
                            example.exclusion_reason.as_deref().unwrap_or("none"),
                            example.overtaken_by.as_ref().map_or("none", |peer| peer.invocation_name.as_str()),
                        ));
                    }
                }
                output.push_str(&format!("{}\n", history.notice));
            }
        }
        if output.len() > crate::output::MAX_OUTPUT_BYTES {
            return Err((
                7u8,
                "output-limit",
                "Description diagnostics exceed the output limit".into(),
            ));
        }
        timely(clock)?;
        return Ok(crate::output::table::sanitize_terminal_text(&output));
    }
    if !doctor.get_flag("config") {
        return readiness(clock, &workspace, &resolved, gate, json_output);
    }
    let mut report = config_report(&resolved);
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let profile = claude_profile_from_process(home.as_deref())?;
    report["settings"]["claude.personal_directory"] = json!({
        "value": {"configured": profile.directory().is_some()},
        "sources": [profile.source()],
    });
    if json_output {
        Ok(format!("{report}\n"))
    } else {
        let mut output = String::from("SETTING\tVALUE\tSOURCE\n");
        for (key, entry) in report["settings"]
            .as_object()
            .expect("report settings object")
        {
            output.push_str(&format!(
                "{key}\t{}\t{}\n",
                entry["value"], entry["sources"]
            ));
        }
        Ok(output)
    }
}

fn is_configuration_environment(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"SR_")
        || matches!(
            name.to_str(),
            Some(
                "TYPESAFE_API_KEY"
                    | "TYPESAFE_ENDPOINT"
                    | "CLOUDFLARE_API_TOKEN"
                    | "CLOUDFLARE_ACCOUNT_ID"
                    | "CLAUDE_CONFIG_DIR"
            )
        )
}

/// Snapshot only recognized namespace candidates; the resolver rejects unknown SR_*.
fn environment_sources(sources: &mut ConfigSources) -> Result<(), Failure> {
    for (name, value) in std::env::vars_os() {
        if is_configuration_environment(&name) {
            if sources.environment.len() == MAX_LAYER_ENTRIES {
                return Err(invalid("Too many environment settings"));
            }
            sources.environment.push((name, value));
        }
    }
    Ok(())
}

fn claude_profile_from_process(
    home: Option<&Path>,
) -> Result<crate::claude_profile::ClaudeProfile, Failure> {
    crate::claude_profile::ClaudeProfile::from_process(home)
        .map_err(|error| (2, "invalid-configuration", error.to_string()))
}

fn rank_config_sources(rank_matches: Option<&clap::ArgMatches>) -> Result<ConfigSources, Failure> {
    let mut sources = ConfigSources::default();
    if let Some(m) = rank_matches {
        for key in SettingKey::ALL {
            let Some(flag) = key.spec().cli_flag else {
                continue;
            };
            let name = flag.trim_start_matches('-');
            let value = match name {
                "shadow" if m.get_flag(name) => Some(RawValue::String("shadow".into())),
                "no-tools" if m.get_flag(name) => Some(RawValue::Bool(true)),
                "shadow" | "no-tools" => None,
                "exclude-skill" => m
                    .get_many::<String>(name)
                    .map(|values| RawValue::StringList(values.cloned().collect())),
                _ => m
                    .get_one::<String>(name)
                    .map(|text| match key.spec().kind {
                        crate::config::ValueKind::Count { .. }
                        | crate::config::ValueKind::Millis { .. } => text
                            .parse()
                            .map(RawValue::Integer)
                            .map_err(|_| invalid("CLI count must be an integer")),
                        crate::config::ValueKind::Unit { .. } => text
                            .parse()
                            .map(RawValue::Float)
                            .map_err(|_| invalid("CLI threshold must be numeric")),
                        _ => Ok(RawValue::String(text.clone())),
                    })
                    .transpose()?,
            };
            if let Some(value) = value {
                sources.cli.push((key.path().into(), value));
            }
        }
    }

    environment_sources(&mut sources)?;

    Ok(sources)
}

fn rank_command(
    clock: &EntryClock,
    rank_matches: Option<&clap::ArgMatches>,
    publication: &mut CommandPublication,
) -> Result<String, Failure> {
    timely(clock)?;
    let json_output = rank_matches
        .map(|m| m.get_flag("json") || (!m.get_flag("table") && !io::stdout().is_terminal()))
        .unwrap_or_else(|| !io::stdout().is_terminal());

    let offline = rank_matches.is_some_and(|m| m.get_flag("offline"));
    let allow_network = rank_matches.is_some_and(|m| m.get_flag("allow-network"));
    let dry_run = rank_matches.is_some_and(|m| m.get_flag("dry-run"));
    let no_cache = rank_matches.is_some_and(|m| m.get_flag("no-cache"));
    let no_ledger = rank_matches.is_some_and(|m| m.get_flag("no-ledger"));
    let no_persist = rank_matches.is_some_and(|m| m.get_flag("no-persist"));
    let save_case_path = rank_matches
        .and_then(|m| m.get_one::<String>("save-case"))
        .map(PathBuf::from);
    let save_case = save_case_path.is_some();

    let flags = crate::privacy::EffectFlags {
        offline,
        allow_network,
        dry_run,
        no_cache,
        no_ledger,
        no_persist,
        save_case,
    };
    let gate = crate::effects::EffectGate::new(flags, crate::effects::Scope::Rank).map_err(
        |conflicts| {
            let first = conflicts
                .first()
                .expect("from_flags reports at least one conflict on error");
            (2u8, "invalid-usage", first.to_string())
        },
    )?;

    let sources = rank_config_sources(rank_matches)?;

    let workspace = std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?;
    let user_root = user_config_root()?;
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    // The persistent response cache lives in the platform cache directory
    // ($XDG_CACHE_HOME/sr or ~/.cache/sr); effect flags may still disable it.
    let cache_dir = user_cache_root()?;

    let stdin_supplied = is_stdin_supplied();
    let context = rank_matches
        .and_then(|m| m.get_one::<String>("context"))
        .map(|s| crate::roster::LocalPath::new(PathBuf::from(s)));
    let transcript = rank_matches
        .and_then(|m| m.get_one::<String>("transcript"))
        .map(|s| crate::roster::LocalPath::new(PathBuf::from(s)));
    let harness = rank_matches
        .and_then(|m| m.get_one::<String>("harness"))
        .map(|s| crate::identity::HarnessId::new(s).map_err(|_| invalid("Invalid harness ID")))
        .transpose()?;
    let cass_session = rank_matches
        .and_then(|m| m.get_one::<String>("session"))
        .map(|s| crate::roster::LocalPath::new(PathBuf::from(s)));

    let source_options = crate::context::source::SourceOptions {
        stdin_supplied,
        claude_hook: false,
        context,
        transcript,
        history_bases: rank_matches
            .map(history_bases)
            .transpose()?
            .unwrap_or_default(),
        harness,
        cass_session,
        latest: rank_matches.is_some_and(|m| m.get_flag("latest")),
    };

    let roster_file = rank_matches
        .and_then(|m| m.get_one::<String>("roster"))
        .map(PathBuf::from);

    let mut require_skills = Vec::new();
    if let Some(m) = rank_matches
        && let Some(reqs) = m.get_many::<String>("require-skill")
    {
        for req in reqs {
            let id = crate::identity::SkillId::new(req).map_err(|_| {
                (
                    5u8,
                    "unresolved-explicit",
                    format!("Invalid skill ID: {req}"),
                )
            })?;
            require_skills.push(id);
        }
    }

    // Stage-2 evidence for a dry run; validated against the wide candidates.
    let mut shortlist_ids = Vec::new();
    for id in rank_matches
        .and_then(|m| m.get_many::<String>("shortlist-ids"))
        .into_iter()
        .flatten()
    {
        shortlist_ids.push(
            crate::identity::SkillId::new(id)
                .map_err(|_| invalid("Invalid skill ID for --shortlist-ids"))?,
        );
    }

    let explain = rank_matches.is_some_and(|m| m.get_flag("explain"));
    let why_not = rank_matches
        .and_then(|m| m.get_one::<String>("why-not"))
        .map(|s| {
            crate::identity::SkillId::new(s).map_err(|_| {
                (
                    2u8,
                    "invalid-usage",
                    format!("Invalid skill ID for --why-not: {s}"),
                )
            })
        })
        .transpose()?;

    let cursor = rank_matches
        .and_then(|m| m.get_one::<String>("cursor"))
        .map(|s| {
            crate::output::TraceCursor::from_token(s).map_err(|_| {
                (
                    2u8,
                    "invalid-usage",
                    format!("Invalid trace cursor token: {s}"),
                )
            })
        })
        .transpose()?;

    let args = crate::pipeline::RankArgs {
        workspace,
        user_config_root: user_root,
        home,
        cache_dir,
        ledger_dir: None,
        sources,
        gate,
        source_options,
        require_skills,
        shortlist_ids,
        roster_file,
        explain,
        why_not,
        cursor,
        output_json: json_output,
        output_table: !json_output,
        dry_run,
        save_case: save_case_path,
    };

    // The whole-invocation deadline is configurable (--timeout-ms,
    // SR_TIMEOUT_MS, trusted ranking.timeout_ms) but still ends relative to
    // process entry. Invalid configuration keeps the default here; the
    // pipeline's authoritative load reports it.
    let timeout_ms = ConfigFiles::new(args.workspace.clone(), args.user_config_root.clone())
        .load(clock, args.sources.clone())
        .map_or(clock.deadline().total().as_millis(), |resolved| {
            resolved.effective().timeout_ms()
        });
    let clock = &DurationMillis::new("timeout_ms", timeout_ms, crate::config::MAX_TIMEOUT_MS)
        .map_err(crate::runtime::RuntimeError::from)
        .and_then(|total| clock.with_total(total))
        .map_err(|_| invalid("Invalid ranking deadline"))?;
    publication.rank_clock = Some(*clock);
    timely(clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let outcome = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
        .and_then(|cx| {
            invocation.block_on_cancellable(
                &cx,
                crate::pipeline::execute_pipeline_with_terminal_selection(
                    &invocation,
                    &cx,
                    args,
                    None,
                ),
            )
        });
    let ledger_recorded = outcome
        .as_ref()
        .is_ok_and(|outcome| outcome.ledger_recorded);
    let prepared_emission = outcome
        .as_ref()
        .ok()
        .and_then(|outcome| outcome.prepared_emission.clone());
    // Completion must precede the work cutoff. This continuation and runtime
    // teardown may enter the cleanup reserve after the pipeline has finished.
    let completed_in_time = outcome.as_ref().map_or_else(
        |_| timely(clock),
        |outcome| rank_work_completed(clock, outcome.completed_at),
    );
    let outcome = outcome.map(|outcome| outcome.document);
    let output_doc = finish_rank_invocation(invocation, outcome, ledger_recorded)?;
    let output_doc = match validate_rank_completion(completed_in_time, &output_doc) {
        Ok(()) => output_doc,
        Err(failure) => rank_failure_receipt(
            output_doc,
            failure,
            clock.now().as_millis(),
            ledger_recorded,
        )?,
    };

    // An unavailable decision, or a dry-run preview of one, exits with its
    // error category; the full document is still the JSON output.
    if output_doc.exit_code() != crate::output::CliExit::Success {
        let code = output_doc.exit_code() as u8;
        let whole = output_doc.as_value();
        let val = whole.get("local_decision").unwrap_or(whole);
        let kind = val["error"]["kind"]
            .as_str()
            .and_then(|s| {
                crate::output::ErrorKind::ALL
                    .iter()
                    .find(|k| k.as_str() == s)
            })
            .map(|k| k.as_str())
            .unwrap_or("unavailable");
        if json_output {
            let json_str = serde_json::to_string(output_doc.as_value()).unwrap();
            return Err((code, kind, json_str));
        } else {
            let msg = val["error"]["message"].as_str().unwrap_or("Unavailable");
            return Err((code, kind, msg.to_string()));
        }
    }

    publication.emission = EmissionRecording::prepared(
        *clock,
        gate,
        crate::storage::LedgerLocation::Platform,
        &output_doc,
        prepared_emission,
    );
    if json_output {
        Ok(format!(
            "{}\n",
            serde_json::to_string(output_doc.as_value()).unwrap()
        ))
    } else {
        Ok(output_doc.render_table())
    }
}

fn is_stdin_supplied() -> bool {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return false;
    }
    #[cfg(unix)]
    {
        use nix::sys::stat::{SFlag, fstat};
        use std::os::fd::AsFd;
        if let Ok(stat) = fstat(std::io::stdin().as_fd()) {
            let flag = SFlag::from_bits_truncate(stat.st_mode);
            if flag.contains(SFlag::S_IFIFO)
                || flag.contains(SFlag::S_IFSOCK)
                || flag.contains(SFlag::S_IFREG)
            {
                return true;
            }
            return false;
        }
    }
    false
}

fn user_config_root() -> Result<Option<PathBuf>, Failure> {
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(invalid("User configuration directory must be absolute"));
        }
        return Ok(Some(path));
    }
    match std::env::var_os("HOME").filter(|p| !p.is_empty()) {
        Some(home) => {
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                return Err(invalid("Home directory must be absolute"));
            }
            #[cfg(target_os = "macos")]
            let directory = home.join("Library/Application Support");
            #[cfg(not(target_os = "macos"))]
            let directory = home.join(".config");
            Ok(Some(directory))
        }
        None => Ok(None),
    }
}

fn user_cache_root() -> Result<Option<PathBuf>, Failure> {
    if let Some(path) = std::env::var_os("XDG_CACHE_HOME").filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(invalid("User cache directory must be absolute"));
        }
        return Ok(Some(path.join("sr")));
    }
    match directories::BaseDirs::new() {
        Some(dirs) => Ok(Some(dirs.cache_dir().join("sr"))),
        None => Ok(None),
    }
}

fn hook_claude_command(clock: &EntryClock, m: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let offline = m.get_flag("offline");
    let allow_network = m.get_flag("allow-network");
    let no_cache = m.get_flag("no-cache");
    let no_ledger = m.get_flag("no-ledger");
    let no_persist = m.get_flag("no-persist");

    let flags = crate::privacy::EffectFlags {
        offline,
        allow_network,
        dry_run: false,
        no_cache,
        no_ledger,
        no_persist,
        save_case: false,
    };
    let gate = crate::effects::EffectGate::new(flags, crate::effects::Scope::Rank).map_err(
        |conflicts| {
            let first = conflicts
                .first()
                .expect("from_flags reports at least one conflict on error");
            (2u8, "invalid-usage", first.to_string())
        },
    )?;

    let mut sources = ConfigSources::default();
    for (name, value) in std::env::vars_os() {
        if is_configuration_environment(&name) {
            if sources.environment.len() == MAX_LAYER_ENTRIES {
                return Err(invalid("Too many environment settings"));
            }
            sources.environment.push((name, value));
        }
    }
    if m.get_flag("shadow") {
        sources
            .cli
            .push(("hook.mode".into(), RawValue::String("shadow".into())));
    }
    if let Some(timeout) = m.get_one::<String>("timeout-ms") {
        let value = timeout
            .parse()
            .map(RawValue::Integer)
            .map_err(|_| invalid("CLI timeout must be an integer"))?;
        sources.cli.push((
            crate::config::SettingKey::RankingTimeoutMs.path().into(),
            value,
        ));
    }

    let workspace = if let Some(w) = m.get_one::<String>("workspace") {
        PathBuf::from(w)
    } else {
        std::env::current_dir().map_err(|_| invalid("Workspace is unavailable"))?
    };
    let user_root = user_config_root()?;
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let cache_dir = user_cache_root()?;

    let source_options = crate::context::source::SourceOptions {
        stdin_supplied: true,
        claude_hook: true,
        context: None,
        transcript: None,
        history_bases: Vec::new(),
        harness: None,
        cass_session: None,
        latest: false,
    };

    let args = crate::pipeline::RankArgs {
        workspace: workspace.clone(),
        user_config_root: user_root.clone(),
        home,
        cache_dir,
        ledger_dir: m.get_one::<String>("dir").map(PathBuf::from),
        sources: sources.clone(),
        gate,
        source_options,
        require_skills: Vec::new(),
        shortlist_ids: Vec::new(),
        roster_file: None,
        explain: false,
        why_not: None,
        cursor: None,
        output_json: true,
        output_table: false,
        dry_run: false,
        save_case: None,
    };

    // Validate every configuration layer, including the CLI deadline, before
    // recording operational metadata. Keep the CLI override in the sources
    // used by the pipeline and publication revalidation as well.
    let initial_config = ConfigFiles::new(args.workspace.clone(), args.user_config_root.clone())
        .load(clock, args.sources.clone())?;
    let initial_mode = initial_config.effective().hook_mode();
    let initial_policy_fingerprint = initial_config.effective().policy_fingerprint().clone();
    let timeout_ms = initial_config.effective().timeout_ms();
    // Clamp the internal deadline below the installed outer timeout: the
    // harness kills the process at the entry's timeout, and the internal
    // deadline must never exceed that installed budget. Derived from the
    // actual managed entry when readable; otherwise the conservative
    // default-entry budget applies.
    let installed_budget_ms =
        crate::installer::installed_hook_budget_ms(crate::installer::HookHarness::Claude, None)
            .unwrap_or(
                u64::from(
                    crate::installer::DEFAULT_HOOK_TIMEOUT_SECS
                        - crate::installer::HOOK_STARTUP_RESERVE_SECS,
                ) * 1_000,
            );
    let clamped_timeout_ms = timeout_ms.min(installed_budget_ms);
    let clock = &DurationMillis::new(
        "timeout_ms",
        clamped_timeout_ms,
        crate::config::MAX_TIMEOUT_MS,
    )
    .map_err(crate::runtime::RuntimeError::from)
    .and_then(|total| clock.with_total(total))
    .map_err(|_| invalid("Invalid ranking deadline"))?;
    if timeout_ms > installed_budget_ms {
        // Diagnostics share the installed budget too. Writing this under the
        // original default clock could overrun a shorter managed hook before
        // stdin or ranking was even admitted.
        write_diagnostic(
            clock,
            &format!(
                "configured timeout ({timeout_ms}ms) exceeds installed hook budget ({installed_budget_ms}ms); clamped to installed budget"
            ),
        );
    }
    count_hook_entry(m);
    timely(clock)?;
    let invocation = crate::runtime::ProcessInvocation::from_clock(*clock)
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))?;
    let (reval_workspace, reval_user_root, reval_sources) = (
        args.workspace.clone(),
        args.user_config_root.clone(),
        args.sources.clone(),
    );
    let outcome = invocation
        .request_cx()
        .map_err(|_| (6u8, "timeout", "Local runtime unavailable".into()))
        .and_then(|cx| {
            invocation.block_on_cancellable(
                &cx,
                crate::pipeline::execute_pipeline_with_recording(&invocation, &cx, args, None),
            )
        });
    let prepared_emission = outcome
        .as_ref()
        .ok()
        .and_then(|outcome| outcome.prepared_emission.clone());
    let outcome = outcome.map(|outcome| outcome.document);
    let completed_in_time = timely(clock);
    let output_doc = finish_invocation(invocation, outcome)?;
    completed_in_time?;

    // Policy revalidation seam before writing the first byte:
    // Check effective hook mode, policy receipt stability, and configuration validity.
    let config_files = ConfigFiles::new(reval_workspace, reval_user_root);
    let refreshed_config = match config_files.load(clock, reval_sources) {
        Ok(c) => c,
        Err(_) => {
            write_diagnostic(
                clock,
                "configuration became invalid before hook publication",
            );
            return Ok(String::new());
        }
    };
    let effective = refreshed_config.effective();
    let effective_mode = effective.hook_mode();

    // In shadow mode (the default in P6, forced via --shadow, or returned to shadow
    // while in flight), or if the effective policy receipt changed during the run,
    // the hook fences pending advice and emits zero stdout.
    if m.get_flag("shadow")
        || initial_mode == crate::config::HookMode::Shadow
        || effective_mode == crate::config::HookMode::Shadow
        || effective.policy_fingerprint() != initial_policy_fingerprint
    {
        return Ok(String::new());
    }

    // In advisory mode, render one safe suggestion or explicit list
    let abstention_enabled = false;
    match output_doc.render_claude_hook(abstention_enabled) {
        Ok(Some(envelope)) => match envelope.to_json() {
            Ok(mut wire) => {
                // Render the newline with the envelope before the first byte.
                // A partial write is never followed by replacement JSON.
                wire.push('\n');
                match crate::runtime::output::write_stdout_before_expiry(clock, wire.as_bytes()) {
                    Ok(total_written) => {
                        let location = if let Some(dir) = m.get_one::<String>("dir") {
                            crate::storage::LedgerLocation::Directory(PathBuf::from(dir))
                        } else {
                            crate::storage::LedgerLocation::Platform
                        };
                        if let Some(emission) = EmissionRecording::prepared(
                            *clock,
                            gate,
                            location,
                            &output_doc,
                            prepared_emission,
                        ) {
                            let _ = try_record_cli_emission(&emission, total_written);
                        }
                    }
                    Err(e) => {
                        // Short write, deadline or broken pipe: no emission.
                        // Diagnostics consume only this same output window.
                        write_diagnostic(clock, &format!("stdout write failed: {e}"));
                    }
                }
            }
            Err(e) => {
                write_diagnostic(clock, &format!("hook envelope serialization failed: {e}"));
            }
        },
        Ok(None) => {
            // Ordinary abstention or unavailable: zero stdout, exit 0
        }
        Err(e) => {
            // Output limit or unsafe text: quiet fallback with diagnostic to stderr
            write_diagnostic(clock, &e.to_string());
        }
    }

    Ok(String::new())
}

/// What a recorded shadow trial still needs, reported and never changed: an
/// initialized ledger, trusted network consent (a one-shot `--allow-network`
/// never reaches a hook) and a key in the hook's environment. Nothing private
/// is printed: no key, and no configuration contents.
fn hook_prerequisites(
    clock: &EntryClock,
    trusted_network: bool,
    user_root: Option<&Path>,
    resolved: Option<&ResolvedConfig>,
) -> String {
    let ledger = crate::runtime::ProcessInvocation::from_clock(*clock)
        .ok()
        .and_then(|invocation| {
            let cx = invocation.request_cx().ok()?;
            crate::storage::open_ledger(
                &invocation,
                &cx,
                crate::storage::LedgerAccess::ExistingOnly,
                crate::storage::LedgerLocation::Platform,
            )
            .ok()
        });
    let ledger = match ledger {
        Some(crate::storage::LedgerOpen::Ready(_)) => "initialized".to_owned(),
        Some(crate::storage::LedgerOpen::ReadOnly(_)) => {
            "read-only: a hook cannot record to it".to_owned()
        }
        _ => "missing: run `sr ledger init` before claiming a recorded trial".to_owned(),
    };
    let config = user_root.map_or_else(
        || "your trusted sr/config.toml".to_owned(),
        |root| root.join("sr/config.toml").display().to_string(),
    );
    let network = if trusted_network {
        "enabled".to_owned()
    } else {
        format!(
            "missing: hooks send nothing until `[network] enabled = true` is set in {config}; \
             a one-shot --allow-network does not reach hooks"
        )
    };
    let key = match resolved {
        Some(config) if config.effective().provider() == crate::config::Provider::Cloudflare => {
            match (
                config.credential().is_some(),
                config.effective().cloudflare_account_id().is_some(),
            ) {
                (true, true) => {
                    "Cloudflare token and account present in this shell; the hook uses Claude Code's own environment"
                }
                (false, true) => {
                    "Cloudflare token absent; Claude Code's environment must provide CLOUDFLARE_API_TOKEN"
                }
                (true, false) => {
                    "Cloudflare account absent; Claude Code's environment must provide CLOUDFLARE_ACCOUNT_ID"
                }
                (false, false) => {
                    "Cloudflare token and account absent; Claude Code's environment must provide CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID"
                }
            }
        }
        Some(config) if config.credential().is_some() => {
            "present in this shell; the hook uses Claude Code's own environment"
        }
        Some(_) => "absent in this shell; Claude Code's environment must provide TYPESAFE_API_KEY",
        None => {
            "unavailable: correct the selected provider's configuration before a recorded trial"
        }
    };
    format!(
        "Prerequisites for a recorded shadow trial (this command changes none of them):\n  \
         ledger: {ledger}\n  trusted network consent: {network}\n  API key: {key}\n"
    )
}

fn install_hook_command(clock: &EntryClock, m: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let Some(("claude", claude_matches)) = m.subcommand() else {
        return Err((
            2,
            "invalid-usage",
            "Supported harness is 'claude'; e.g. sr install-hook claude [--apply]".into(),
        ));
    };

    if claude_matches.get_flag("help") {
        return Ok(HELP.into());
    }

    let apply = claude_matches.get_flag("apply");
    let settings_file = claude_matches
        .get_one::<String>("settings-file")
        .map(PathBuf::from);
    let binary_path = claude_matches
        .get_one::<String>("binary-path")
        .map(PathBuf::from);
    let timeout_secs = claude_matches
        .get_one::<String>("timeout-secs")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(crate::installer::DEFAULT_HOOK_TIMEOUT_SECS);

    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let user_root = user_config_root().unwrap_or(None);
    let mut sources = ConfigSources::default();
    for (name, value) in std::env::vars_os() {
        if is_configuration_environment(&name) && sources.environment.len() < MAX_LAYER_ENTRIES {
            sources.environment.push((name, value));
        }
    }
    let config_files = ConfigFiles::new(workspace, user_root.clone());
    let resolved = config_files.load(clock, sources);
    let prerequisites = hook_prerequisites(
        clock,
        resolved
            .as_ref()
            .is_ok_and(|c| c.effective().trusted_user_network_enabled()),
        user_root.as_deref(),
        resolved.as_ref().ok(),
    );
    let effective_mode = resolved
        .as_ref()
        .map(|c| c.effective().hook_mode())
        .unwrap_or(crate::config::HookMode::Shadow);
    let deadline_ms = resolved.map_or(crate::limits::DEFAULT_INVOCATION_DEADLINE_MS, |c| {
        c.effective().timeout_ms()
    });

    // The installed outer timeout must strictly cover the effective internal
    // deadline plus the startup reserve: the harness clock starts at spawn,
    // the internal clock at process entry, and an equal outer timeout can
    // kill sr during its output reserve. The effective deadline, not only the
    // product default, decides the minimum.
    if let Err(refusal) = crate::installer::check_hook_timeout(timeout_secs, deadline_ms) {
        return Err((2, "invalid-usage", refusal.to_string()));
    }

    let options = crate::installer::InstallOptions {
        apply,
        harness: crate::installer::HookHarness::Claude,
        settings_file,
        timeout_secs,
        binary_path,
        effective_mode,
    };

    match crate::installer::install_hook(&options) {
        Ok(crate::installer::InstallOutcome::Preview { diff, message }) => {
            Ok(format!("{diff}\n{message}\n{prerequisites}"))
        }
        Ok(crate::installer::InstallOutcome::Applied {
            backup_path,
            message,
        }) => Ok(format!(
            "{message}\n(Backup created at {})\n{prerequisites}",
            backup_path.display()
        )),
        Ok(crate::installer::InstallOutcome::AlreadyInstalled { message }) => {
            Ok(format!("{message}\n{prerequisites}"))
        }
        Ok(crate::installer::InstallOutcome::Conflict { message }) => {
            Err((2, "invalid-usage", message))
        }
        Err(crate::installer::InstallerError::MalformedSettings(msg)) => {
            Err((7, "malformed-input", msg))
        }
        Err(crate::installer::InstallerError::EnterpriseRestricted(msg)) => {
            Err((2, "invalid-usage", msg))
        }
        Err(crate::installer::InstallerError::ExternalModificationDetected(msg)) => {
            Err((2, "invalid-usage", msg))
        }
        Err(crate::installer::InstallerError::LockBusy(msg)) => Err((2, "invalid-usage", msg)),
        Err(crate::installer::InstallerError::InvalidUsage(msg)) => Err((2, "invalid-usage", msg)),
        Err(crate::installer::InstallerError::Io(err)) => {
            Err((9, "storage-failure", err.to_string()))
        }
    }
}

fn uninstall_hook_command(clock: &EntryClock, m: &clap::ArgMatches) -> Result<String, Failure> {
    timely(clock)?;
    let Some(("claude", claude_matches)) = m.subcommand() else {
        return Err((
            2,
            "invalid-usage",
            "Supported harness is 'claude'; e.g. sr uninstall-hook claude [--apply]".into(),
        ));
    };

    if claude_matches.get_flag("help") {
        return Ok(HELP.into());
    }

    let apply = claude_matches.get_flag("apply");
    let settings_file = claude_matches
        .get_one::<String>("settings-file")
        .map(PathBuf::from);
    let binary_path = claude_matches
        .get_one::<String>("binary-path")
        .map(PathBuf::from);
    let timeout_secs = claude_matches
        .get_one::<String>("timeout-secs")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(crate::installer::DEFAULT_HOOK_TIMEOUT_SECS);

    match crate::installer::uninstall_hook(
        crate::installer::HookHarness::Claude,
        settings_file,
        binary_path,
        timeout_secs,
        apply,
    ) {
        Ok(crate::installer::UninstallOutcome::Preview { diff, message }) => {
            Ok(format!("{diff}\n{message}\n"))
        }
        Ok(crate::installer::UninstallOutcome::Applied {
            backup_path,
            message,
        }) => Ok(format!(
            "{message}\n(Backup created at {})\n",
            backup_path.display()
        )),
        Ok(crate::installer::UninstallOutcome::NotInstalled { message }) => {
            Ok(format!("{message}\n"))
        }
        Ok(crate::installer::UninstallOutcome::Conflict { message }) => {
            Err((2, "invalid-usage", message))
        }
        Err(crate::installer::InstallerError::MalformedSettings(msg)) => {
            Err((7, "malformed-input", msg))
        }
        Err(crate::installer::InstallerError::EnterpriseRestricted(msg)) => {
            Err((2, "invalid-usage", msg))
        }
        Err(crate::installer::InstallerError::ExternalModificationDetected(msg)) => {
            Err((2, "invalid-usage", msg))
        }
        Err(crate::installer::InstallerError::LockBusy(msg)) => Err((2, "invalid-usage", msg)),
        Err(crate::installer::InstallerError::InvalidUsage(msg)) => Err((2, "invalid-usage", msg)),
        Err(crate::installer::InstallerError::Io(err)) => {
            Err((9, "storage-failure", err.to_string()))
        }
    }
}

/// Fixed invocation paths for bounded initial reads and consequential rereads.
/// The caller supplies the independently selected workspace, never a path from
/// normalized session input. This resolver performs no discovery or state writes.
pub struct ConfigFiles {
    workspace: PathBuf,
    user_root: Option<PathBuf>,
}

impl ConfigFiles {
    pub fn new(workspace: PathBuf, user_root: Option<PathBuf>) -> Self {
        Self {
            workspace,
            user_root,
        }
    }

    pub fn load(
        &self,
        clock: &EntryClock,
        mut sources: ConfigSources,
    ) -> Result<ResolvedConfig, Failure> {
        sources.trusted_user = self.read_user(clock)?;
        sources.project = read_config(
            clock,
            &self.workspace,
            Path::new(".sr/config.toml"),
            "project",
        )?;
        let resolved =
            ResolvedConfig::resolve(sources, 0).map_err(|error| invalid(error.to_string()))?;
        timely(clock)?;
        Ok(resolved)
    }

    /// Refresh mutable file layers while retaining validated invocation CLI and
    /// environment. Read/parse/deadline errors cannot yield an authorizing receipt.
    pub fn refresh(
        &self,
        clock: &EntryClock,
        previous: &ResolvedConfig,
        receipt: &crate::config::PolicyReceipt,
        boundary: crate::config::PolicyBoundary,
    ) -> Result<(ResolvedConfig, crate::config::Revalidation), Failure> {
        let user = self.read_user(clock)?;
        let project = read_config(
            clock,
            &self.workspace,
            Path::new(".sr/config.toml"),
            "project",
        )?;
        let generation = receipt
            .generation()
            .checked_add(1)
            .ok_or_else(|| invalid("Configuration generation exhausted"))?;
        let current = previous
            .reresolve_files(user, project, generation)
            .map_err(|error| invalid(error.to_string()))?;
        timely(clock)?;
        let comparison = receipt.compare(&current.receipt(receipt.effects()), boundary);
        Ok((current, comparison))
    }

    /// Trusted advisory snoozes, read under the same bounded, authorized and
    /// strict rules as the configuration beside them, and read even when the
    /// ledger or persistence is disabled. Reading never cleans them up.
    pub fn snoozes(&self, clock: &EntryClock) -> Result<crate::snooze::SnoozeSet, Failure> {
        let Some(root) = &self.user_root else {
            return Ok(crate::snooze::SnoozeSet::default());
        };
        timely(clock)?;
        let authorized = match AuthorizedRoot::open_absolute(root) {
            Ok(root) => root,
            Err(ReadError::NotFound) => return Ok(crate::snooze::SnoozeSet::default()),
            Err(_) => return Err(invalid("trusted-user: configuration root unavailable")),
        };
        let bytes = match AuthorizedRoots::single(authorized).read_bounded(
            0,
            Path::new(crate::snooze::SNOOZE_FILE),
            CONFIG_FILE_BYTES,
        ) {
            Ok(bytes) => bytes,
            Err(ReadError::NotFound) => return Ok(crate::snooze::SnoozeSet::default()),
            Err(_) => {
                return Err(invalid(
                    "trusted-user: snoozes must be a bounded authorized regular file",
                ));
            }
        };
        timely(clock)?;
        crate::snooze::decode_bytes(bytes.bytes())
            .map_err(|error| invalid(format!("trusted-user: {error}")))
    }

    fn read_user(&self, clock: &EntryClock) -> Result<Vec<(String, RawValue)>, Failure> {
        match &self.user_root {
            Some(root) => read_config(clock, root, Path::new("sr/config.toml"), "trusted-user"),
            None => Ok(Vec::new()),
        }
    }
}

fn read_config(
    clock: &EntryClock,
    root: &Path,
    path: &Path,
    layer: &str,
) -> Result<Vec<(String, RawValue)>, Failure> {
    read_config_snapshot(clock, root, path, layer).map(|(entries, _)| entries)
}

fn read_config_snapshot(
    clock: &EntryClock,
    root: &Path,
    path: &Path,
    layer: &str,
) -> Result<
    (
        Vec<(String, RawValue)>,
        Option<crate::identity::ContentHash>,
    ),
    Failure,
> {
    timely(clock)?;
    let authorized = match AuthorizedRoot::open_absolute(root) {
        Ok(root) => root,
        Err(ReadError::NotFound) => return Ok((Vec::new(), None)),
        Err(_) => return Err(invalid(format!("{layer}: configuration root unavailable"))),
    };
    let bytes = match AuthorizedRoots::single(authorized).read_bounded(0, path, CONFIG_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(ReadError::NotFound) => return Ok((Vec::new(), None)),
        Err(_) => {
            return Err(invalid(format!(
                "{layer}: configuration must be a bounded authorized regular file"
            )));
        }
    };
    timely(clock)?;
    let text = std::str::from_utf8(bytes.bytes())
        .map_err(|_| invalid(format!("{layer}: invalid UTF-8 configuration")))?;
    let entries = decode_config(text)
        .map_err(|_| invalid(format!("{layer}: malformed or excessive configuration")))?;
    timely(clock)?;
    Ok((
        entries,
        Some(crate::identity::ContentHash::from_bytes(bytes.bytes())),
    ))
}

fn decode_config(text: &str) -> Result<Vec<(String, RawValue)>, ()> {
    if text.len() > CONFIG_FILE_BYTES.max() {
        return Err(());
    }
    // TOML's bounded parser rejects duplicate keys/table definitions before a map exists.
    let table: toml::Table = text.parse().map_err(|_| ())?;
    let mut entries = Vec::new();
    flatten_table(table, "", 0, &mut entries)?;
    Ok(entries)
}

fn flatten_table(
    table: toml::Table,
    prefix: &str,
    depth: usize,
    entries: &mut Vec<(String, RawValue)>,
) -> Result<(), ()> {
    if depth > 32 {
        return Err(());
    }
    for (name, value) in table {
        if name.contains('.') || name.len() + prefix.len() > crate::config::MAX_KEY_BYTES {
            return Err(());
        }
        let key = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}.{name}")
        };
        let raw = match value {
            toml::Value::Table(table) if !table.is_empty() => {
                flatten_table(table, &key, depth + 1, entries)?;
                continue;
            }
            toml::Value::Boolean(value) => RawValue::Bool(value),
            toml::Value::Integer(value) => RawValue::Integer(value),
            toml::Value::Float(value) => RawValue::Float(value),
            toml::Value::String(value) => RawValue::String(value),
            toml::Value::Array(values) => {
                if values.len() > crate::config::MAX_LIST_ITEMS {
                    return Err(());
                }
                RawValue::StringList(
                    values
                        .into_iter()
                        .map(|value| match value {
                            toml::Value::String(text) => Ok(text),
                            _ => Err(()),
                        })
                        .collect::<Result<_, _>>()?,
                )
            }
            _ => return Err(()),
        };
        if entries.len() == MAX_LAYER_ENTRIES {
            return Err(());
        }
        entries.push((key, raw));
    }
    Ok(())
}

/// `sr doctor`: independent local readiness checks. Configuration is already
/// valid here; an invalid policy fails before any discovery.
fn readiness(
    clock: &EntryClock,
    workspace: &Path,
    config: &ResolvedConfig,
    gate: crate::effects::EffectGate,
    json_output: bool,
) -> Result<String, Failure> {
    use crate::readiness::{Inputs, RosterCheck, TransportIdentity, assess_transport, report};
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let profile = claude_profile_from_process(home.as_deref())?;
    // Readiness answers whether `sr rank` can work, so it resolves the roster
    // under the same provisional Claude contract rank uses. The report still
    // labels that visibility unverified.
    let resolved = resolve_workspace_roster(
        clock,
        workspace,
        home.as_deref(),
        config.effective().roster_roots(),
        crate::roster::Visibility::Verified {
            contract_version: crate::pipeline::PROVISIONAL_CLAUDE_CONTRACT.into(),
        },
    );
    let listing = resolved.as_ref().ok().map(crate::roster::inspect::listing);
    let roster = match (&resolved, &listing) {
        (Ok(_), Some(listing)) => RosterCheck::Resolved(listing.evidence()),
        (Err((6, _, _)), _) => RosterCheck::Timeout,
        _ => RosterCheck::Unusable,
    };
    timely(clock)?;
    let origin = provider_origin(config)?;
    // No live check writes transport evidence in this build, so none is read.
    let transport = assess_transport(
        None,
        &TransportIdentity::current(config, origin.as_str()),
        0,
    );
    let ledger = {
        let invocation = crate::runtime::ProcessInvocation::from_clock(*clock);
        if let Ok(inv) = invocation {
            let check = if let Ok(cx) = inv.request_cx() {
                match crate::storage::open_ledger(
                    &inv,
                    &cx,
                    crate::storage::LedgerAccess::ExistingOnly,
                    crate::storage::LedgerLocation::Platform,
                ) {
                    Ok(crate::storage::LedgerOpen::Ready(store)) => {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let debt = store.cleanup_debt(now_ms).ok();
                        crate::readiness::LedgerCheck::Ready { cleanup_debt: debt }
                    }
                    Ok(crate::storage::LedgerOpen::ReadOnly(store)) => {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let debt = store.cleanup_debt(now_ms).ok();
                        crate::readiness::LedgerCheck::ReadOnly { cleanup_debt: debt }
                    }
                    Ok(crate::storage::LedgerOpen::Missing) => {
                        crate::readiness::LedgerCheck::NotAvailable
                    }
                    Ok(crate::storage::LedgerOpen::Disabled) => {
                        crate::readiness::LedgerCheck::NotAvailable
                    }
                    Err(_) => crate::readiness::LedgerCheck::NotAvailable,
                }
            } else {
                crate::readiness::LedgerCheck::NotAvailable
            };
            let _ = inv.shutdown();
            check
        } else {
            crate::readiness::LedgerCheck::NotAvailable
        }
    };
    let mut value = report(&Inputs {
        config,
        gate,
        roster,
        transport,
        ambient_proxy_vars: crate::jev::ProxyPolicy::inspect_ambient_process_env()
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
        ledger,
        snoozes: match user_config_root() {
            Ok(Some(root)) => match crate::snooze::load(&root) {
                Ok(set) => crate::readiness::SnoozeCheck::Loaded {
                    set,
                    now_unix_ms: crate::snooze::wall_clock_ms(),
                },
                Err(error) => crate::readiness::SnoozeCheck::Invalid(error.to_string()),
            },
            _ => crate::readiness::SnoozeCheck::NoUserRoot,
        },
    });
    value["checks"]["claude_profile"] = json!({
        "state": if profile.directory().is_some() { "selected" } else { "unavailable" },
        "source": profile.source(),
        "next_step": if profile.directory().is_some() { None } else {
            Some("Set HOME or an absolute CLAUDE_CONFIG_DIR before using personal skills or session discovery.")
        },
    });
    timely(clock)?;
    if json_output {
        return Ok(format!("{value}\n"));
    }
    let mut output = String::from("CHECK\tSTATE\tNEXT STEP\n");
    for (check, entry) in value["checks"].as_object().expect("report checks object") {
        let state = (check == "claude_profile")
            .then(|| entry["source"].as_str())
            .flatten()
            .or_else(|| entry["state"].as_str())
            .or_else(|| entry["mode"].as_str())
            .unwrap_or("-");
        let next = entry["next_step"].as_str().unwrap_or("-");
        output.push_str(&format!("{check}\t{state}\t{next}\n"));
    }
    Ok(output)
}

/// Resolve the canonical allowance/readiness origin from the same effective
/// provider configuration used by ranking.
fn provider_origin(config: &ResolvedConfig) -> Result<crate::jev::CanonicalOrigin, Failure> {
    match config.effective().provider() {
        crate::config::Provider::TypeSafe => match config.effective().endpoint() {
            Some(endpoint) => crate::jev::CanonicalOrigin::from_override(endpoint)
                .map_err(|_| invalid("The endpoint override is not a valid origin")),
            None => Ok(crate::jev::CanonicalOrigin::production()),
        },
        crate::config::Provider::Cloudflare => {
            let account_id = config.effective().cloudflare_account_id().ok_or_else(|| {
                invalid("CLOUDFLARE_ACCOUNT_ID is required for the Cloudflare provider")
            })?;
            Ok(crate::jev::cloudflare::endpoint(account_id)
                .map_err(|_| invalid("CLOUDFLARE_ACCOUNT_ID is not valid"))?
                .origin()
                .clone())
        }
    }
}

fn config_report(config: &ResolvedConfig) -> Value {
    let effective = config.effective();
    let mut settings = serde_json::Map::new();
    for key in SettingKey::ALL {
        use SettingKey::*;
        let value = match key {
            RankingTop => json!(effective.top()),
            RankingShortlist => json!(effective.shortlist()),
            RankingGate => json!(effective.gate()),
            RankingFits => json!(effective.fits()),
            RankingWFit => json!(effective.w_fit()),
            RankingWPrior => json!(effective.w_prior()),
            RankingWPhase => json!(effective.w_phase()),
            RankingTimeoutMs => json!(effective.timeout_ms()),
            ContextMessages => json!(effective.messages()),
            ContextBudgetChars => json!(effective.budget_chars()),
            ContextProfile => json!(effective.context_profile().as_str()),
            ContextNoTools => json!(effective.no_tools()),
            HookMode => json!(effective.hook_mode().as_str()),
            HookNotificationTurns => json!(effective.notification_turns().as_str()),
            TypesafeApiKey => {
                json!({"present": config.effective().provider() == crate::config::Provider::TypeSafe && config.credential().is_some()})
            }
            TypesafeEndpoint => json!({"override_present":effective.endpoint().is_some()}),
            ProviderModel => json!(
                crate::privacy::redaction::Redactor::default()
                    .redact_field(effective.active_model())
                    .map(|v| v.as_str().to_owned())
                    .unwrap_or_else(|_| "[private]".into())
            ),
            ContextTranscriptRoots => json!({"count":effective.transcript_roots().len()}),
            RosterRoots => json!({"count":effective.roster_roots().len()}),
            RankingExcludeSkills => json!({"count":effective.exclude_skills().len()}),
            NetworkEnabled => json!(effective.trusted_user_network_enabled()),
            Provider => json!(effective.provider().as_str()),
            CloudflareApiToken => {
                json!({"present": config.credential().is_some() && effective.provider() == crate::config::Provider::Cloudflare})
            }
            CloudflareAccountId => json!({"present": effective.cloudflare_account_id().is_some()}),
            NetworkProxy | PrivacyRedaction | PrivacyRawRetention => continue,
        };
        let sources: Vec<_> = match config.source(*key) {
            ValueSource::Single(layer) => vec![layer.as_str()],
            ValueSource::Union(layers) => layers.iter().map(|layer| layer.as_str()).collect(),
        };
        settings.insert(key.path().into(), json!({"value":value,"sources":sources}));
    }
    json!({"schema_version":1,"command":"doctor-config","scope":"local-configuration-only",
        "policy_fingerprint":config.effective().policy_fingerprint().as_str(),"settings":settings})
}

/// `sr roster`: inspect, snapshot or compare the selected inventory in the current
/// workspace. Output is JSON; tables belong to the renderer.
fn roster_listing(clock: &EntryClock, matches: &clap::ArgMatches) -> Result<String, Failure> {
    use crate::roster::inspect::{MAX_PAGE, PageError, listing, page};
    let usage = |message: &str| (2u8, "invalid-usage", message.to_owned());
    let limit = match matches.get_one::<String>("limit") {
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| usage("--limit must be a whole number from 1 to 128"))?,
        None => MAX_PAGE,
    };
    let cursor = matches.get_one::<String>("cursor").map(String::as_str);
    timely(clock)?;
    let workspace = std::env::current_dir().map_err(|_| {
        (
            5u8,
            "unusable-roster",
            "The workspace directory is unavailable".to_owned(),
        )
    })?;
    let home = std::env::var_os("HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let mut sources = ConfigSources::default();
    environment_sources(&mut sources)?;
    let config = ConfigFiles::new(workspace.clone(), user_config_root()?).load(clock, sources)?;
    if let Some(file) = matches.get_one::<String>("export-manifest") {
        let harness = matches
            .get_one::<String>("harness")
            .expect("required by clap");
        let include = matches
            .get_many::<String>("include-skill")
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let target = workspace.join(file);
        return roster_manifest::export(
            clock,
            workspace,
            config.effective().roster_roots().to_vec(),
            harness,
            include,
            &target,
        );
    }
    let requested = matches.get_one::<String>("harness").map(String::as_str);
    let manifest = matches.get_one::<String>("roster").map(Path::new);
    let (harness, roster) = if manifest.is_none()
        && requested.is_none_or(|harness| harness == crate::adapter::CLAUDE_CODE_ID)
    {
        // Default inspection reports ambiguous Claude bindings without
        // assuming precedence. Preserve that view for explicitly named Claude.
        (
            crate::identity::HarnessId::new(crate::adapter::CLAUDE_CODE_ID).expect("fixed harness"),
            resolve_workspace_roster(
                clock,
                &workspace,
                home.as_deref(),
                config.effective().roster_roots(),
                crate::roster::Visibility::Unverified,
            )?,
        )
    } else {
        roster_manifest::for_inspection(
            clock,
            &workspace,
            home.as_deref(),
            config.effective().roster_roots(),
            manifest,
            requested,
        )?
    };
    if let Some(target) = matches.get_one::<String>("snapshot") {
        let fresh = workspace_snapshot(&roster, harness.as_str(), &workspace, home.as_deref())?;
        timely(clock)?;
        return export_snapshot(&fresh, &workspace.join(target));
    }
    if let Some(saved) = matches.get_one::<String>("diff") {
        let saved = crate::roster::snapshot::read_snapshot_file(&workspace.join(saved))
            .map_err(snapshot_failure)?;
        let fresh = workspace_snapshot(&roster, harness.as_str(), &workspace, home.as_deref())?;
        let diff = crate::roster::snapshot::diff(&saved, &fresh).map_err(snapshot_failure)?;
        timely(clock)?;
        let value = serde_json::to_value(&diff).map_err(|_| {
            (
                5u8,
                "unusable-roster",
                "The comparison could not be rendered".to_owned(),
            )
        })?;
        return Ok(format!("{value}\n"));
    }
    let mut listing = listing(&roster);
    if manifest.is_some() || harness.as_str() != crate::adapter::CLAUDE_CODE_ID {
        listing.bind_cursor_to_harness(&harness);
    }
    let page = page(&listing, cursor, limit).map_err(|error| match error {
        PageError::InvalidLimit => usage("--limit must be a whole number from 1 to 128"),
        PageError::InvalidCursor => usage("Unrecognized --cursor; restart without it"),
        PageError::RosterChanged => (
            5u8,
            "roster-changed",
            "The roster changed since this cursor was issued; restart without --cursor".to_owned(),
        ),
    })?;
    timely(clock)?;
    let mut value = page.to_json();
    value["harness"] = json!(harness.as_str());
    if harness.as_str() == crate::adapter::CLAUDE_CODE_ID {
        value["personal_profile_source"] =
            json!(claude_profile_from_process(home.as_deref())?.source());
    }
    value["inventory_source"] = json!(if manifest.is_some() {
        "authorized-files"
    } else if harness.as_str() == crate::adapter::CLAUDE_CODE_ID {
        "claude-discovery"
    } else {
        "configured-roots"
    });
    Ok(format!("{value}\n"))
}

/// Keep ancestor metadata probes and root opens on the invocation's owned
/// filesystem worker, with cancellation/deadline checks between operations.
fn plan_claude_roots_on_worker(
    invocation: &crate::runtime::ProcessInvocation,
    cx: &asupersync::Cx,
    workspace: &Path,
    home: Option<&Path>,
    visibility: crate::roster::Visibility,
    configured: &[crate::privacy::SkillRoot],
) -> Result<crate::roster::discovery::DiscoveryPlan, crate::roster::discovery::DiscoveryError> {
    use crate::roster::discovery::{DiscoveryError, claude_code_plan_for_profile_checkpoint};
    let profile = crate::claude_profile::ClaudeProfile::from_process(home)
        .map_err(|_| DiscoveryError::InvalidRootPath)?;
    let workspace = workspace.to_owned();
    let home = home.map(Path::to_owned);
    let configured = configured.to_vec();
    let work_cx = cx.clone();
    let clock = invocation.clock();
    crate::blocking::run_blocking_leaf(
        invocation,
        cx,
        crate::blocking::BlockingLeafKind::Filesystem,
        false,
        move || {
            claude_code_plan_for_profile_checkpoint(
                &workspace,
                home.as_deref(),
                profile.override_directory(),
                visibility,
                &configured,
                || {
                    if work_cx.is_cancel_requested() {
                        return Err(DiscoveryError::Cancelled);
                    }
                    clock.admit_new_work().map_err(|_| DiscoveryError::Deadline)
                },
            )
        },
    )
    .map_err(|error| match error {
        crate::runtime::RuntimeError::Cancelled => DiscoveryError::Cancelled,
        crate::runtime::RuntimeError::Deadline(_)
        | crate::runtime::RuntimeError::LateResultSuppressed => DiscoveryError::Deadline,
        _ => DiscoveryError::InvalidRootPath,
    })?
    .value
}

/// Discover and resolve the documented Claude roots of `workspace` under the
/// given visibility. `sr roster` claims no precedence (`Unverified`); doctor
/// uses rank's provisional contract so its readiness matches ranking.
fn resolve_workspace_roster(
    clock: &EntryClock,
    workspace: &Path,
    home: Option<&Path>,
    configured: &[crate::privacy::SkillRoot],
    visibility: crate::roster::Visibility,
) -> Result<crate::roster::resolution::ResolvedRoster, Failure> {
    claude_profile_from_process(home)?;
    let unusable = |message: &str| (5u8, "unusable-roster", message.to_owned());
    let runtime_failure = |error| {
        if matches!(error, crate::runtime::RuntimeError::Deadline(_)) {
            (6u8, "timeout", "Local inspection deadline exceeded".into())
        } else {
            unusable("The local runtime is unavailable")
        }
    };
    let invocation =
        crate::runtime::ProcessInvocation::from_clock(*clock).map_err(runtime_failure)?;
    let outcome = invocation
        .request_cx()
        .map_err(runtime_failure)
        .and_then(|cx| {
            let plan = plan_claude_roots_on_worker(
                &invocation,
                &cx,
                workspace,
                home,
                visibility,
                configured,
            )
            .map_err(|error| match error {
                crate::roster::discovery::DiscoveryError::Deadline
                | crate::roster::discovery::DiscoveryError::Cancelled => {
                    (6u8, "timeout", "Local inspection deadline exceeded".into())
                }
                _ => unusable("The documented skill roots could not be planned"),
            })?;
            crate::roster::resolution::resolve_claude_plan(
                &plan,
                &std::collections::BTreeMap::new(),
                &cx,
                clock,
            )
            .map_err(|error| match error {
                crate::roster::resolution::ResolutionError::Deadline
                | crate::roster::resolution::ResolutionError::Cancelled => (
                    6u8,
                    "timeout",
                    "Local inspection deadline exceeded".to_owned(),
                ),
                _ => unusable("The roster could not be resolved"),
            })
        });
    finish_invocation(invocation, outcome)
}

/// Keep baseline identity, bytes and invocation authority unchanged. Added
/// options are actual distinct invocable skills, never synthetic load targets.
fn validate_eval_roster_variant(
    base: &crate::roster::resolution::ResolvedRoster,
    varied: &crate::roster::resolution::ResolvedRoster,
    kind: crate::evaluation::batch::VariantKind,
) -> Result<(), Failure> {
    let originals: std::collections::BTreeMap<_, _> = base
        .advisory()
        .map(|skill| (skill.binding.id.clone(), skill))
        .collect();
    let additions: std::collections::BTreeMap<_, _> = varied
        .advisory()
        .map(|skill| (skill.binding.id.clone(), skill))
        .collect();
    fn bindings(
        roster: &crate::roster::resolution::ResolvedRoster,
    ) -> std::collections::BTreeMap<
        &crate::identity::SkillId,
        (
            &crate::roster::SkillRecord,
            &crate::roster::resolution::Binding,
        ),
    > {
        roster
            .skills()
            .iter()
            .flat_map(|skill| {
                skill
                    .bindings()
                    .iter()
                    .map(move |binding| (&binding.id, (skill.record(), binding)))
            })
            .collect()
    }
    let base_bindings = bindings(base);
    let varied_bindings = bindings(varied);
    let entire_base_unchanged = base_bindings.iter().all(|(id, (old_record, old))| {
        varied_bindings.get(id).is_some_and(|(new_record, new)| {
            old_record == new_record
                && old.invocation == new.invocation
                && old.visibility == new.visibility
                && old.restrictions == new.restrictions
                && old.priority == new.priority
        })
    });
    if !entire_base_unchanged
        || additions.len() <= originals.len()
        || base.is_partial()
        || varied.is_partial()
    {
        return Err(invalid(
            "A robustness roster must retain every baseline candidate unchanged and add invocable candidates",
        ));
    }
    if kind == crate::evaluation::batch::VariantKind::LookalikeRoster {
        let descriptions: std::collections::BTreeSet<String> = originals
            .values()
            .map(|skill| {
                skill
                    .record
                    .description_full
                    .as_str()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|text| !text.is_empty())
            .collect();
        if additions
            .iter()
            .filter(|(id, _)| !originals.contains_key(*id))
            .any(|(_, skill)| {
                let text = skill
                    .record
                    .description_full
                    .as_str()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                !descriptions.contains(&text)
            })
        {
            return Err(invalid(
                "Every added lookalike must duplicate a nonempty baseline description, ignoring whitespace",
            ));
        }
    }
    Ok(())
}

/// A snapshot in this workspace's namespace; paths enter only as digests.
fn workspace_snapshot(
    roster: &crate::roster::resolution::ResolvedRoster,
    harness: &str,
    workspace: &Path,
    home: Option<&Path>,
) -> Result<crate::roster::snapshot::Snapshot, Failure> {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let profile = (harness == crate::adapter::CLAUDE_CODE_ID)
        .then(|| claude_profile_from_process(home))
        .transpose()?;
    let home = profile
        .as_ref()
        .and_then(|profile| profile.snapshot_namespace(home))
        .map(canonical);
    let namespace =
        crate::roster::snapshot::Namespace::new(harness, &canonical(workspace), home.as_deref());
    Ok(crate::roster::snapshot::capture(roster, namespace))
}

fn snapshot_failure(error: crate::roster::snapshot::SnapshotError) -> Failure {
    use crate::roster::snapshot::SnapshotError;
    let kind = error.kind();
    let message = match error {
        SnapshotError::Malformed => "The saved snapshot is malformed or has unknown fields",
        SnapshotError::TooLarge => "The saved snapshot exceeds 32 MiB",
        SnapshotError::TooManyRecords => "The snapshot exceeds 10,000 records",
        SnapshotError::Unreadable => "The saved snapshot is not a readable regular file",
        SnapshotError::Incompatible => {
            "The saved snapshot belongs to a different schema, harness or workspace"
        }
    };
    (kind.exit_code() as u8, kind.as_str(), message.to_owned())
}

/// Export an owner-only snapshot without replacing any existing file.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn export_snapshot(
    snapshot: &crate::roster::snapshot::Snapshot,
    target: &Path,
) -> Result<String, Failure> {
    use crate::storage::export::{ExportConfig, ExportError, export_private_atomic};
    let bytes = snapshot.to_bytes().map_err(snapshot_failure)?;
    export_private_atomic(target, &bytes, ExportConfig::for_snapshot()).map_err(|error| {
        let message = match &error {
            ExportError::TargetAlreadyExists(_) => {
                "The snapshot target already exists; refusing to overwrite it"
            }
            ExportError::Oversized { .. } => "The snapshot exceeds 32 MiB",
            ExportError::InvalidDirectory(_) | ExportError::Permissions(_) => {
                "The snapshot directory is missing or not private enough"
            }
            ExportError::Io(_) => "The snapshot could not be written",
            ExportError::Durability(_) => {
                "The snapshot was published, but durability could not be confirmed; inspect the target before retrying"
            }
        };
        let kind = error.kind();
        (kind.exit_code() as u8, kind.as_str(), message.to_owned())
    })?;
    let receipt = json!({
        "schema": crate::roster::snapshot::SNAPSHOT_SCHEMA,
        "exported": true,
        "records": snapshot.records.len(),
        "snapshot": snapshot.snapshot,
        "partial": snapshot.partial,
    });
    Ok(format!("{receipt}\n"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn export_snapshot(
    _snapshot: &crate::roster::snapshot::Snapshot,
    _target: &Path,
) -> Result<String, Failure> {
    Err((
        9,
        "storage-failure",
        "Snapshot export is not qualified on this platform".to_owned(),
    ))
}

#[cfg(test)]
mod invocation_cleanup_tests {
    use super::*;
    use crate::runtime::ProcessInvocation;
    use std::time::Duration;

    #[test]
    fn live_evaluation_cleanup_keeps_usage_but_removes_late_advice() {
        let ranked: Value =
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap();
        let usage = ranked["usage"].clone();
        assert!(usage["http_attempts"].as_u64().unwrap() > 0);
        for expired in [false, true] {
            let clock = EntryClock::capture_with(
                DurationMillis::new("test_total", 1_000, 3_000).unwrap(),
                DurationMillis::new("test_cleanup", 200, 3_000).unwrap(),
            )
            .unwrap();
            let invocation = ProcessInvocation::from_clock(clock).unwrap();
            if expired {
                std::thread::sleep(Duration::from_millis(
                    clock.remaining_until_expiry().as_millis(),
                ));
            }
            let document = finish_live_case_invocation(
                invocation,
                Ok(OutputDocument::from_value(ranked.clone()).unwrap()),
            )
            .unwrap();
            assert_eq!(document.as_value()["usage"], usage);
            let replay = crate::replay::ReplayCase::from_value(json!({
                "schema_version": 1, "case_id": "cleanup-capture", "created_at_unix_ms": 1,
                "manifest": {"evidence_origin":"recorded", "adapter":"claude_code", "stages_recorded":[]},
                "captured_request": {"candidate_options":[]},
                "recorded_responses": {},
                "local_evidence": {"as_of_unix_ms":1, "active_snoozes":[], "loaded_references":[],
                    "scoring_profile":{"gate_threshold":0.3,"fit_threshold":0.3,"w_fit":1.0,"w_prior":0.0,"w_phase":0.0,"top_k":5}},
                "historical_decision": ranked.clone(),
            })).unwrap();
            let mut capture = crate::pipeline::EvaluationReplayCapture {
                replay: Some(replay),
                error: None,
            };
            let settled = Ok(document);
            settle_live_replay_capture(&mut capture, &settled);
            assert!(capture.error.is_none());
            let captured = capture.replay.unwrap();
            assert_eq!(captured.historical_decision["usage"], usage);
            assert_eq!(
                captured.historical_decision["decision"],
                if expired { "unavailable" } else { "ranked" }
            );
            captured.validate().unwrap();
            let outcome =
                live_rank_outcome(settled, crate::pipeline::StageEvidence::default(), 1_001);
            assert_eq!(
                outcome.decision,
                if expired { "unavailable" } else { "ranked" }
            );
            assert_eq!(outcome.error_kind.as_deref(), expired.then_some("timeout"));
            assert_eq!(outcome.suggested_skills.is_empty(), expired);
            assert_eq!(outcome.requests as u64, usage["requests"].as_u64().unwrap());
            assert_eq!(
                outcome.http_attempts as u64,
                usage["http_attempts"].as_u64().unwrap()
            );
            assert_eq!(
                outcome.unknown_usage_attempts as u64,
                usage["unknown_usage_attempts"].as_u64().unwrap()
            );
            assert_eq!(
                outcome.input_tokens,
                usage["input_tokens"].as_u64().unwrap()
            );
            assert_eq!(
                outcome.output_tokens,
                usage["output_tokens"].as_u64().unwrap()
            );
            assert!(!outcome.attempts_unknown);
        }
    }

    #[test]
    #[cfg(unix)]
    fn live_archive_publication_failure_and_timeout_retain_paid_evaluation_accounting() {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::fs::canonicalize("/tmp").unwrap().join(format!(
            "sr-archive-publication-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let clock = EntryClock::capture_with(
            DurationMillis::new("archive_test_total", 30_000, 30_000).unwrap(),
            DurationMillis::new("archive_test_cleanup", 200, 30_000).unwrap(),
        )
        .unwrap();
        let mut report = crate::evaluation::batch::execute_evaluation_batch(
            std::io::Cursor::new(b""),
            &crate::evaluation::batch::BatchConfig::default(),
            &clock,
        )
        .unwrap();
        report.accounting.http_attempts = 3;
        report.accounting.requests = 2;
        report.accounting.input_tokens = 101;
        report.accounting.unknown_usage_attempts = 1;
        let matches = command()
            .try_get_matches_from(["sr", "eval", "--dataset", "unused", "--json"])
            .unwrap();
        let eval = matches.subcommand_matches("eval").unwrap();

        let raced = root.join("raced.jsonl");
        let archive = crate::evaluation::replay_archive::ReplayArchive::new(&raced, &[]).unwrap();
        std::fs::write(&raced, "other publisher").unwrap();
        let (code, kind, message) =
            publish_live_replay_archive(report.clone(), archive, eval, &clock).unwrap_err();
        assert_eq!((code, kind), (9, "storage-failure"));
        let failed: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(failed["run_status"], "partial");
        assert_eq!(failed["accounting"]["http_attempts"], 3);
        assert_eq!(failed["accounting"]["input_tokens"], 101);
        assert_eq!(
            failed["replay_archive"]["publication_status"],
            "unconfirmed"
        );
        assert_eq!(std::fs::read_to_string(&raced).unwrap(), "other publisher");

        let expired = EntryClock::capture_with(
            DurationMillis::new("archive_test_total", 20, 30_000).unwrap(),
            DurationMillis::new("archive_test_cleanup", 2, 30_000).unwrap(),
        )
        .unwrap();
        let destination = root.join("too-late.jsonl");
        let archive =
            crate::evaluation::replay_archive::ReplayArchive::new(&destination, &[]).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        let (code, kind, message) =
            publish_live_replay_archive(report, archive, eval, &expired).unwrap_err();
        assert_eq!((code, kind), (6, "timeout"));
        let failed: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(failed["accounting"]["http_attempts"], 3);
        assert_eq!(failed["accounting"]["unknown_usage_attempts"], 1);
        assert_eq!(
            failed["replay_archive"]["publication_status"],
            "not-published"
        );
        assert!(!destination.exists());
    }

    #[test]
    fn live_evaluation_cleanup_keeps_original_failure_and_rejects_late_preview() {
        // A minimal error envelope cannot carry usage without the complete
        // ranking metadata. Start from the same validated full receipt that
        // rank uses when a completed ranking is made unavailable.
        let ranked = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap(),
        )
        .unwrap();
        let mut failure = rank_failure_receipt(
            ranked,
            (6, "timeout", "Original ranking failure".into()),
            0,
            false,
        )
        .unwrap()
        .as_value()
        .clone();
        failure["reason"] = serde_json::json!("authentication");
        failure["error"] = OutputDocument::failure(crate::output::ErrorKind::Authentication, false)
            .as_value()["error"]
            .clone();
        failure["usage"] = serde_json::json!({
            "requests": 1, "http_attempts": 1, "unknown_usage_attempts": 1,
            "input_tokens": 0, "output_tokens": 0
        });
        for value in [
            failure.clone(),
            serde_json::from_str::<Value>(include_str!("../tests/fixtures/output-preview.v1.json"))
                .unwrap(),
        ] {
            let preview = value["kind"] == "preview";
            let clock = EntryClock::capture_with(
                DurationMillis::new("test_total", 1_000, 3_000).unwrap(),
                DurationMillis::new("test_cleanup", 200, 3_000).unwrap(),
            )
            .unwrap();
            let invocation = ProcessInvocation::from_clock(clock).unwrap();
            std::thread::sleep(Duration::from_millis(
                clock.remaining_until_expiry().as_millis(),
            ));
            let result = finish_live_case_invocation(
                invocation,
                Ok(OutputDocument::from_value(value).unwrap()),
            );
            if preview {
                assert_eq!(result.unwrap_err(), "timeout");
            } else {
                let value = result.unwrap().as_value().clone();
                assert_eq!(value["decision"], "unavailable");
                assert_eq!(value["error"], failure["error"]);
                assert_eq!(value["usage"], failure["usage"]);
                assert_eq!(value["skills"], serde_json::json!([]));
            }
        }
    }

    #[test]
    fn live_evaluation_bare_failure_retains_only_observed_stages_and_unknown_cost() {
        use crate::pipeline::{StageEvidence, WideEvidence};
        for (wide, preview_refused) in [(false, false), (true, false), (false, true)] {
            let stages = StageEvidence {
                admitted: vec!["s_observed".into()],
                wide: wide.then(|| WideEvidence {
                    needs_skill: 0.8,
                    none_probability: 0.1,
                    shortlist: vec![("s_observed".into(), 0.9)],
                    intrinsic_shortlist: vec!["s_observed".into()],
                    ..Default::default()
                }),
                preview_refused,
                ..Default::default()
            };
            let outcome = live_rank_outcome(Err("timeout"), stages.clone(), 1_001);
            assert_eq!(outcome.decision, "unavailable");
            assert_eq!(outcome.error_kind.as_deref(), Some("timeout"));
            assert_eq!(outcome.evidence, Some(stages));
            assert!(outcome.suggested_skills.is_empty());
            assert_eq!(outcome.attempts_unknown, !preview_refused);
            assert_eq!(outcome.preview_refused, preview_refused);
            assert_eq!(
                (
                    outcome.requests,
                    outcome.http_attempts,
                    outcome.unknown_usage_attempts
                ),
                (0, 0, 0)
            );
            assert_eq!((outcome.input_tokens, outcome.output_tokens), (0, 0));
        }
        let early = live_rank_outcome(Err("malformed-input"), StageEvidence::default(), 1);
        assert_eq!(early.error_kind.as_deref(), Some("malformed-input"));
        assert!(early.evidence.is_none());
        assert!(!early.attempts_unknown);
    }

    #[test]
    fn serialized_persistence_is_not_delivery_recording_authority() {
        let document = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap(),
        )
        .unwrap();
        let gate = crate::effects::EffectGate::new(
            crate::privacy::EffectFlags::default(),
            crate::effects::Scope::Rank,
        )
        .unwrap();
        let clock = EntryClock::capture()
            .unwrap()
            .with_total(DurationMillis::new("test_total", 10_000, 60_000).unwrap())
            .unwrap();
        let recorded_event = crate::storage::NewRankingEvent {
            event_id: document.as_value()["event_id"].as_str().unwrap().to_owned(),
            verified_delivery_key: None,
            workspace_root: "/test".into(),
            session_id: "session".into(),
            agent_branch: "main".into(),
            mode_channel: "cli".into(),
            policy_version: "ranking-v1".into(),
            schema_version: 1,
            decision: crate::storage::DecisionKind::Ranked,
            reason: "eligible-candidates".into(),
            exposure_state: crate::storage::ExposureState::Prepared,
            elapsed_ms: 0,
            created_at_unix_ms: 0,
            input_tokens: None,
            output_tokens: None,
            snapshot_id: None,
        };
        let prepared = crate::storage::PreparedEmission::new(&recorded_event, &[]);
        let prepare = |gate, document: &OutputDocument, recorded: bool| {
            EmissionRecording::prepared(
                clock,
                gate,
                crate::storage::LedgerLocation::Platform,
                document,
                recorded.then(|| prepared.clone()),
            )
        };
        // A cache-backed document has no authority to mutate a historical row.
        assert!(prepare(gate, &document, false).is_none());
        let emission = prepare(gate, &document, true).unwrap();
        assert_eq!(emission.clock.deadline().total().as_millis(), 10_000);
        for flags in [
            crate::privacy::EffectFlags {
                no_ledger: true,
                ..Default::default()
            },
            crate::privacy::EffectFlags {
                no_persist: true,
                ..Default::default()
            },
            crate::privacy::EffectFlags {
                dry_run: true,
                ..Default::default()
            },
        ] {
            let restricted =
                crate::effects::EffectGate::new(flags, crate::effects::Scope::Rank).unwrap();
            assert!(prepare(restricted, &document, true).is_none());
        }
        let preview = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-preview.v1.json")).unwrap(),
        )
        .unwrap();
        assert!(prepare(gate, &preview, true).is_none());
        let superseded = OutputDocument::failure(crate::output::ErrorKind::Superseded, false);
        assert!(prepare(gate, &superseded, true).is_none());
        let mut other_event = recorded_event.clone();
        other_event.event_id = "another-event".into();
        assert!(
            EmissionRecording::prepared(
                clock,
                gate,
                crate::storage::LedgerLocation::Platform,
                &document,
                Some(crate::storage::PreparedEmission::new(&other_event, &[])),
            )
            .is_none()
        );
    }

    #[test]
    fn an_observe_roster_deadline_is_a_timeout_not_an_unusable_roster() {
        let (code, kind, message) = observe_roster_timeout();
        assert_eq!((code, kind), (6, "timeout"));
        assert!(!message.contains("Deadline"), "no Debug text: {message}");
    }

    #[test]
    fn work_cutoff_preserves_unavailable_but_never_late_advice_or_artifacts() {
        let timeout = (
            6,
            "timeout",
            "Local inspection deadline exceeded".to_owned(),
        );
        let unavailable = OutputDocument::failure(crate::output::ErrorKind::Timeout, false);
        assert!(validate_rank_completion(Err(timeout.clone()), &unavailable).is_ok());
        for fixture in [
            include_str!("../tests/fixtures/output-ranked.v1.json"),
            include_str!("../tests/fixtures/output-explicit.v1.json"),
            include_str!("../tests/fixtures/output-abstain.v1.json"),
            include_str!("../tests/fixtures/output-preview.v1.json"),
            include_str!("../tests/fixtures/output-report.v1.json"),
        ] {
            let document =
                OutputDocument::from_value(serde_json::from_str(fixture).unwrap()).unwrap();
            assert_eq!(
                validate_rank_completion(Err(timeout.clone()), &document),
                Err(timeout.clone())
            );
            assert!(validate_rank_completion(Ok(()), &document).is_ok());
        }
    }

    #[test]
    fn expired_roster_runtime_is_a_timeout_not_an_invalid_roster() {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test_total", 2, 3_000).unwrap(),
            DurationMillis::new("test_cleanup", 1, 3_000).unwrap(),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let workspace = std::env::current_dir().unwrap();
        let result = resolve_workspace_roster(
            &clock,
            &workspace,
            None,
            &[],
            crate::roster::Visibility::Unverified,
        );
        assert!(matches!(result, Err((6, "timeout", _))), "{result:?}");
    }

    #[test]
    fn unfinished_runtime_cannot_publish_success() {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test_total", 1_000, 3_000).unwrap(),
            DurationMillis::new("test_cleanup", 200, 3_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let retained = invocation.runtime().handle();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(
                clock.remaining_until_expiry().as_millis() + 200,
            ));
            drop(retained);
        });
        let outcome = finish_invocation(invocation, Ok("must not be emitted"));
        holder.join().unwrap();
        assert!(matches!(outcome, Err((6, "timeout", _))), "{outcome:?}");
    }

    #[test]
    fn completed_runtime_preserves_success_and_failure() {
        for outcome in [
            Ok("result"),
            Err((7, "malformed-input", "Invalid input".into())),
        ] {
            let invocation = ProcessInvocation::enter().unwrap();
            let expected = outcome.clone();
            assert_eq!(finish_invocation(invocation, outcome), expected);
        }
    }

    fn expired_invocation() -> ProcessInvocation {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test_total", 100, 3_000).unwrap(),
            DurationMillis::new("test_cleanup", 20, 3_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        invocation
    }

    #[test]
    fn late_rank_cleanup_withholds_advice_and_preserves_measured_and_unknown_usage() {
        for fixture in [
            include_str!("../tests/fixtures/output-ranked.v1.json"),
            include_str!("../tests/fixtures/output-explicit.v1.json"),
            include_str!("../tests/fixtures/output-abstain.v1.json"),
        ] {
            let mut value: serde_json::Value = serde_json::from_str(fixture).unwrap();
            if value["decision"] == "ranked" {
                value["usage"]["http_attempts"] = serde_json::json!(3);
                value["usage"]["unknown_usage_attempts"] = serde_json::json!(1);
            }
            let original = value.clone();
            let document = OutputDocument::from_value(value).unwrap();
            let result = finish_rank_invocation(expired_invocation(), Ok(document), false).unwrap();
            let result = result.as_value();
            assert_eq!(result["decision"], "unavailable");
            assert_eq!(result["error"]["kind"], "timeout");
            assert_eq!(result["error"]["code"], 6);
            assert_eq!(result["skills"], serde_json::json!([]));
            for field in ["usage", "model", "roster", "cache", "persistence"] {
                assert_eq!(result[field], original[field], "{field}");
            }
            for field in [
                "needs_skill",
                "choice_confidence",
                "none_probability",
                "phase",
                "omitted_rank_mass",
            ] {
                assert!(result[field].is_null(), "{field}");
            }
        }
    }

    #[test]
    fn late_rank_cleanup_preserves_the_original_failure_receipt() {
        let ranked = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap(),
        )
        .unwrap();
        let mut unavailable =
            finish_rank_invocation(expired_invocation(), Ok(ranked), false).unwrap();
        unavailable.record_elapsed(0);
        let original = unavailable.as_value().clone();
        let result = finish_rank_invocation(expired_invocation(), Ok(unavailable), true).unwrap();
        for (field, value) in original.as_object().unwrap() {
            if field != "elapsed_ms" {
                assert_eq!(&result.as_value()[field], value, "{field}");
            }
        }
        assert!(result.as_value()["elapsed_ms"].as_u64().unwrap() >= 100);
    }

    #[test]
    fn final_timeout_warns_only_when_a_ledger_outcome_was_recorded() {
        for (ledger_recorded, persistence) in
            [(true, "recorded"), (false, "recorded"), (false, "disabled")]
        {
            let mut value: serde_json::Value =
                serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json"))
                    .unwrap();
            value["persistence"] = serde_json::json!(persistence);
            let usage = value["usage"].clone();
            let document = OutputDocument::from_value(value).unwrap();
            let result = rank_failure_receipt(
                document,
                (
                    6,
                    "timeout",
                    "Local completion exceeded its deadline".into(),
                ),
                3_001,
                ledger_recorded,
            )
            .unwrap();
            let value = result.as_value();
            assert_eq!(value["decision"], "unavailable");
            assert_eq!(value["skills"], serde_json::json!([]));
            assert_eq!(value["usage"], usage);
            assert_eq!(value["persistence"], persistence);
            assert_eq!(
                value["warnings"].as_array().unwrap().len(),
                usize::from(ledger_recorded)
            );
            assert_eq!(
                value["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("prepared ledger outcome"),
                ledger_recorded,
                "human errors must disclose only a confirmed ledger mismatch"
            );
        }
    }

    #[test]
    fn final_timeout_deduplicates_and_bounds_the_ledger_warning() {
        for already_warned in [false, true] {
            let mut value: serde_json::Value =
                serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json"))
                    .unwrap();
            value["warnings"] = serde_json::json!(
                (0..crate::output::MAX_WARNING_DETAILS)
                    .map(|index| serde_json::json!({
                        "kind": if already_warned && index == 0 {
                            "ledger-finalization-unconfirmed".to_owned()
                        } else { format!("existing-{index}") },
                        "count": 7, "message": "Existing diagnostic"
                    }))
                    .collect::<Vec<_>>()
            );
            value["warnings_omitted"] = serde_json::json!(5);
            let result = rank_failure_receipt(
                OutputDocument::from_value(value).unwrap(),
                (6, "timeout", "Cleanup exceeded its deadline".into()),
                3_001,
                true,
            )
            .unwrap();
            assert_eq!(
                result.as_value()["warnings"].as_array().unwrap().len(),
                crate::output::MAX_WARNING_DETAILS
            );
            assert_eq!(
                result.as_value()["warnings_omitted"],
                if already_warned { 5 } else { 6 }
            );
            assert_eq!(result.as_value()["warnings"][0]["count"], 7);
            // A second failure boundary preserves the first unavailable receipt.
            let before = result.as_value().clone();
            let repeated = rank_failure_receipt(
                result,
                (6, "timeout", "Another cleanup failure".into()),
                3_001,
                true,
            )
            .unwrap();
            assert_eq!(repeated.as_value(), &before);
        }
    }

    #[test]
    fn late_rank_cleanup_cannot_publish_a_successful_artifact() {
        let document = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-preview.v1.json")).unwrap(),
        )
        .unwrap();
        let result = finish_rank_invocation(expired_invocation(), Ok(document), false);
        assert!(matches!(result, Err((6, "timeout", _))), "{result:?}");
    }

    #[test]
    fn timely_rank_cleanup_preserves_the_entire_document() {
        let document = OutputDocument::from_value(
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap(),
        )
        .unwrap();
        let original = document.as_value().clone();
        let result =
            finish_rank_invocation(ProcessInvocation::enter().unwrap(), Ok(document), false)
                .unwrap();
        assert_eq!(result.as_value(), &original);
    }

    fn prepared_explicit_pipeline() -> (
        ProcessInvocation,
        crate::pipeline::PipelineOutcome,
        rusqlite::Connection,
    ) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // RCH's TMPDIR can have writable ancestors. Use the same trusted
        // sticky /tmp boundary as the private-store integration tests.
        let root = std::path::Path::new("/tmp").join(format!(
            "sr-completion-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(&root).unwrap();
        let workspace = root.join("workspace");
        let skill = workspace.join(".claude/skills/rust_testing");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: rust_testing\ndescription: Run Rust tests\n---\nUse cargo test.\n",
        )
        .unwrap();
        let context = workspace.join("context.json");
        std::fs::write(
            &context,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "harness": "claude_code",
                "producer_id": "synthetic-test", "workspace_root": workspace,
                "session_id": "completion-test", "agent_id": null,
                "branch_id": null, "context_epoch": null,
                "current_request": {
                    "event_id": "request-1", "text": "Run the tests",
                    "attachments_omitted": false, "essential_attachment_missing": false
                },
                "events": [], "explicit_skill_references": [], "supplied_loads": []
            }))
            .unwrap(),
        )
        .unwrap();
        let ledger = root.join("ledger");
        let setup = ProcessInvocation::enter().unwrap();
        crate::storage::init_ledger(
            &setup,
            &setup.request_cx().unwrap(),
            crate::storage::LedgerLocation::Directory(ledger.clone()),
        )
        .unwrap();
        assert!(setup.shutdown());
        let clock = EntryClock::capture_with(
            DurationMillis::new("test_total", 10_000, 30_000).unwrap(),
            DurationMillis::new("test_cleanup", 8_000, 30_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let args = crate::pipeline::RankArgs {
            workspace,
            user_config_root: None,
            home: None,
            cache_dir: None,
            ledger_dir: Some(ledger.clone()),
            sources: ConfigSources::default(),
            gate: crate::effects::EffectGate::new(
                crate::privacy::EffectFlags {
                    offline: true,
                    no_cache: true,
                    ..Default::default()
                },
                crate::effects::Scope::Rank,
            )
            .unwrap(),
            source_options: crate::context::source::SourceOptions {
                context: Some(crate::roster::LocalPath::new(context)),
                ..Default::default()
            },
            require_skills: vec![crate::identity::SkillId::new("rust_testing").unwrap()],
            shortlist_ids: Vec::new(),
            roster_file: None,
            explain: false,
            why_not: None,
            cursor: None,
            output_json: true,
            output_table: false,
            dry_run: false,
            save_case: None,
        };
        let outcome = invocation
            .block_on_cancellable(
                &cx,
                crate::pipeline::execute_pipeline_with_recording(&invocation, &cx, args, None),
            )
            .unwrap();
        assert!(outcome.ledger_recorded);
        assert!(outcome.completed_at < clock.deadline().latest_work_time());
        let connection =
            rusqlite::Connection::open(ledger.join(crate::storage::LEDGER_FILE)).unwrap();
        let prepared: (String, String) = connection
            .query_row(
                "SELECT decision, exposure_state FROM ranking_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(prepared, ("explicit".into(), "prepared".into()));
        (invocation, outcome, connection)
    }

    #[test]
    fn timely_pipeline_advice_survives_a_delayed_cli_continuation() {
        let (invocation, outcome, _) = prepared_explicit_pipeline();
        let clock = invocation.clock();
        // Delay only the caller: all pipeline work and persistence are complete.
        std::thread::sleep(Duration::from_millis(
            clock
                .deadline()
                .latest_work_time()
                .as_millis()
                .saturating_sub(clock.now().as_millis())
                + 1,
        ));
        assert!(
            timely(&clock).is_err(),
            "the continuation is in cleanup reserve"
        );
        let completion = rank_work_completed(&clock, outcome.completed_at);
        let document =
            finish_rank_invocation(invocation, Ok(outcome.document), outcome.ledger_recorded)
                .unwrap();
        validate_rank_completion(completion, &document).unwrap();
        assert_eq!(document.as_value()["decision"], "explicit");
        assert_eq!(
            document.as_value()["skills"][0]["invocation_name"],
            "rust_testing"
        );
        assert_eq!(document.as_value()["usage"]["http_attempts"], 0);
        assert!(
            !document.as_value()["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["kind"] == "ledger-finalization-unconfirmed")
        );
    }

    #[test]
    fn expired_cli_completion_exposes_the_unreconciled_prepared_ledger_outcome() {
        let (invocation, outcome, connection) = prepared_explicit_pipeline();
        let clock = invocation.clock();
        let usage = outcome.document.as_value()["usage"].clone();
        std::thread::sleep(Duration::from_millis(
            clock
                .deadline()
                .expires_at()
                .as_millis()
                .saturating_sub(clock.now().as_millis())
                + 1,
        ));
        let document =
            finish_rank_invocation(invocation, Ok(outcome.document), outcome.ledger_recorded)
                .unwrap();
        let value = document.as_value();
        assert_eq!(value["decision"], "unavailable");
        assert_eq!(value["error"]["kind"], "timeout");
        assert_eq!(value["skills"], serde_json::json!([]));
        assert_eq!(value["usage"], usage);
        assert_eq!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|warning| warning["kind"] == "ledger-finalization-unconfirmed")
                .count(),
            1,
            "a final timeout is not the already prepared durable outcome: {value}"
        );
        let prepared: (String, String) = connection
            .query_row(
                "SELECT decision, exposure_state FROM ranking_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(prepared, ("explicit".into(), "prepared".into()));
    }

    #[test]
    fn a_late_work_cutoff_keeps_usage_when_cleanup_is_timely() {
        assert_late_work_cutoff(false);
    }

    #[test]
    fn a_late_work_cutoff_discloses_an_unreconciled_ledger_outcome() {
        assert_late_work_cutoff(true);
    }

    fn assert_late_work_cutoff(ledger_recorded: bool) {
        let clock = EntryClock::capture_with(
            DurationMillis::new("test_total", 1_000, 3_000).unwrap(),
            DurationMillis::new("test_cleanup", 900, 3_000).unwrap(),
        )
        .unwrap();
        let invocation = ProcessInvocation::from_clock(clock).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/output-ranked.v1.json")).unwrap();
        value["usage"]["http_attempts"] = serde_json::json!(3);
        value["usage"]["unknown_usage_attempts"] = serde_json::json!(1);
        let usage = value["usage"].clone();
        let document = OutputDocument::from_value(value).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let completed_in_time = rank_work_completed(&clock, clock.now());
        let document = finish_rank_invocation(invocation, Ok(document), ledger_recorded).unwrap();
        // The result was still actionable after timely cleanup; only the work
        // cutoff withholds it here, matching rank_command's publication path.
        assert_eq!(document.as_value()["decision"], "ranked");
        let failure = validate_rank_completion(completed_in_time, &document).unwrap_err();
        let result =
            rank_failure_receipt(document, failure, clock.now().as_millis(), ledger_recorded)
                .unwrap();
        assert_eq!(result.as_value()["decision"], "unavailable");
        assert_eq!(result.as_value()["error"]["kind"], "timeout");
        assert_eq!(result.as_value()["skills"], serde_json::json!([]));
        assert_eq!(result.as_value()["usage"], usage);
        assert_eq!(
            result.as_value()["warnings"].as_array().unwrap().len(),
            usize::from(ledger_recorded)
        );
    }
}

#[cfg(test)]
mod documented_flag_tests {
    #[test]
    fn readme_flag_tables_and_prose_have_known_flag_inventory() {
        let app = super::command();
        let readme = include_str!("../README.md");
        let flag_pattern = regex::Regex::new(r"--[a-z][a-z0-9-]*").unwrap();
        let mut known = std::collections::BTreeSet::new();
        fn collect(command: &clap::Command, known: &mut std::collections::BTreeSet<String>) {
            known.extend(
                command
                    .get_arguments()
                    .filter_map(|arg| arg.get_long().map(str::to_owned)),
            );
            for child in command.get_subcommands() {
                collect(child, known);
            }
        }
        collect(&app, &mut known);
        // These belong to a whole command whose absence is already published.
        if crate::capabilities::planned_command_phase("calibrate").is_some() {
            known.extend(["evaluation", "rollback"].map(str::to_owned));
        }
        // Cargo and install.sh options in installation prose are not sr flags.
        let external = [
            "bin",
            "path",
            "release",
            "locked",
            "features",
            "source",
            "verify",
            "easy-mode",
            "no-configure",
        ];
        let mut checked = 0;
        for flag in flag_pattern.find_iter(readme) {
            let name = &flag.as_str()[2..];
            assert!(
                known.contains(name) || external.contains(&name),
                "README documents unclassified flag --{name}"
            );
            checked += 1;
        }
        assert!(
            checked > 50,
            "README flag inventory must not pass vacuously"
        );
        // Tables have an explicit command scope, unlike incidental prose mentions.
        let mut scope = "rank";
        let mut rows = 0;
        for line in readme.lines() {
            if line.starts_with('#') {
                scope = if line == "### Evaluation controls" {
                    "eval"
                } else {
                    "rank"
                };
            }
            if line.starts_with("| `--") {
                let flag = flag_pattern
                    .find(line)
                    .unwrap()
                    .as_str()
                    .trim_start_matches("--");
                assert!(
                    app.find_subcommand(scope)
                        .unwrap()
                        .get_arguments()
                        .any(|arg| arg.get_long() == Some(flag)),
                    "{scope} table contains unknown --{flag}"
                );
                rows += 1;
            }
        }
        assert!(rows > 20);
    }

    #[test]
    fn readme_command_examples_use_implemented_or_registered_planned_flags() {
        let app = super::command();
        let mut invocation = String::new();
        let mut checked = 0;
        for line in include_str!("../README.md").lines() {
            let line = line.trim();
            if invocation.is_empty() && !line.starts_with("sr ") {
                continue;
            }
            let line = line.split('#').next().unwrap().trim();
            invocation.push(' ');
            invocation.push_str(line.trim_end_matches('\\'));
            if line.ends_with('\\') {
                continue;
            }
            let words: Vec<_> = invocation.split_whitespace().collect();
            let name = words[1];
            if crate::capabilities::planned_command_phase(name).is_none() {
                let mut parser = if matches!(name, "--help" | "--version" | "-h" | "-V") {
                    &app
                } else if name.starts_with('-') {
                    app.find_subcommand("rank").unwrap()
                } else {
                    app.find_subcommand(name)
                        .expect("documented command must exist")
                };
                // install-hook claude and ledger init have nested parsers.
                for word in words.iter().skip(2) {
                    if let Some(child) = parser.find_subcommand(word) {
                        parser = child;
                    } else {
                        break;
                    }
                }
                for word in &words[1..] {
                    if let Some(flag) = word.strip_prefix("--") {
                        let flag = flag.split('=').next().unwrap();
                        assert!(
                            parser
                                .get_arguments()
                                .any(|arg| arg.get_long() == Some(flag)),
                            "README documents unregistered {name} --{flag}"
                        );
                        checked += 1;
                    }
                }
            }
            invocation.clear();
        }
        assert!(
            checked > 30,
            "README invocation scan must not pass vacuously"
        );
        assert!(
            invocation.is_empty(),
            "unfinished README shell continuation"
        );
    }
}
