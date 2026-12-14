//! Local explicit skill requirement resolution and prompt directive parsing.
//!
//! Enforces contract boundary `p2_explicit_resolution`:
//! - Directives are resolved locally before prompt truncation or secret redaction.
//! - Directives in quoted text, code blocks, and tool output are ignored.
//! - Conflicting positive and negative directives produce `ConflictingDirective` failure.
//! - Hard limit of 32 explicit references; 33 or more references reject immediately.
//! - All-or-nothing resolution: any missing, ambiguous, shadowed, unverified, or
//!   forbidden explicit reference fails with `ExplicitResolutionResult::Unavailable` (Exit 5).
//! - Manual-only skills resolve to `manual_only` references without authorizing file-read bypass.
//! - Low-gate and overflow exact references resolve locally without calling Jev.

use super::resolution::{ExactResolution, ResolvedRoster};
use super::{InvocationKind, InvocationName};
use crate::identity::SkillId;
use crate::limits::{HOOK_STDIN_BYTES, MAX_EXPLICIT_REQUESTS};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Kind of directive parsed from a user prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectiveKind {
    Require,
    Exclude,
}

/// A parsed skill directive extracted from unquoted user prompt text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedDirective {
    pub target: String,
    pub kind: DirectiveKind,
}

/// Reason why an explicit skill reference failed resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnresolvedReason {
    Missing,
    Ambiguous,
    Shadowed,
    Unverified,
    Forbidden,
    ConflictingDirective,
    InvalidName,
}

impl UnresolvedReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Ambiguous => "ambiguous",
            Self::Shadowed => "shadowed",
            Self::Unverified => "unverified",
            Self::Forbidden => "forbidden",
            Self::ConflictingDirective => "conflicting-directive",
            Self::InvalidName => "invalid-name",
        }
    }
}

/// Detailed diagnostics for an unresolved explicit skill requirement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnresolvedRecord {
    pub target: String,
    pub reason: UnresolvedReason,
    pub diagnostic: String,
}

/// A successfully resolved explicit skill reference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedExplicitSkill {
    pub id: SkillId,
    pub invocation: InvocationName,
    pub kind: InvocationKind,
    pub manual_only: bool,
}

/// Request for resolving explicit requirements before truncation.
#[derive(Clone, Debug, Default)]
pub struct ExplicitResolutionRequest {
    /// Explicit IDs or invocation names from CLI `--require-skill`.
    pub cli_required_skills: Vec<String>,
    /// Explicit IDs or invocation names from CLI `--exclude-skill`.
    pub cli_excluded_skills: Vec<String>,
    /// Explicit skill IDs from normalized context envelope.
    pub context_skill_references: Vec<SkillId>,
    /// Explicit exclusions from normalized context envelope.
    pub context_excluded_skills: Vec<SkillId>,
    /// Raw unredacted user prompt before truncation.
    pub user_prompt: Option<String>,
}

/// Outcome of local explicit resolution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExplicitResolutionResult {
    /// All explicit references resolved successfully. Bypasses Jev and retrieval.
    Resolved {
        skills: Vec<ResolvedExplicitSkill>,
        excluded_skills: Vec<SkillId>,
    },
    /// No explicit requirements specified; proceed to normal ranking and Quill retrieval.
    NoneSpecified { excluded_skills: Vec<SkillId> },
    /// One or more explicit requirements failed resolution.
    /// Maps to Decision::Unavailable / ErrorKind::UnresolvedExplicit (Exit 5).
    Unavailable { unresolved: Vec<UnresolvedRecord> },
}

/// Fatal validation error during explicit resolution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExplicitResolutionError {
    TooManyExplicitReferences { count: usize, limit: usize },
    OversizedInput { bytes: usize, limit: usize },
}

impl std::fmt::Display for ExplicitResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyExplicitReferences { count, limit } => {
                write!(
                    f,
                    "explicit skill references count {count} exceeds limit {limit}"
                )
            }
            Self::OversizedInput { bytes, limit } => {
                write!(f, "user prompt bytes {bytes} exceeds limit {limit}")
            }
        }
    }
}

impl std::error::Error for ExplicitResolutionError {}

/// Parse explicit directives from prompt text, ignoring quoted strings and code blocks.
pub fn parse_prompt_directives(prompt: &str) -> Vec<ParsedDirective> {
    let mut directives = Vec::new();
    let sanitized = strip_quotes_and_code_blocks(prompt);

    for segment in directive_segments(&sanitized) {
        // A tab or an extra space inside "do not use skill" must not let
        // the shorter "do not use" form consume "skill" as its target.
        let normalized = segment.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut remaining = normalized.as_str();
        while !remaining.is_empty() {
            let (clause, next) = split_slash_clause(remaining);
            let before = directives.len();
            parse_clause(clause, &mut directives);
            // A slash embedded in an example or an unrelated command's
            // arguments is not an independent instruction.
            if directives.len() == before {
                break;
            }
            remaining = next;
        }
    }
    directives
}

fn slash_kind(command: &str) -> Option<DirectiveKind> {
    match command.to_ascii_lowercase().as_str() {
        "/use-skill" | "/require-skill" | "/skill" => Some(DirectiveKind::Require),
        "/exclude-skill" | "/no-skill" => Some(DirectiveKind::Exclude),
        _ => None,
    }
}

/// Recognize a subsequent named command only after a clause separator.
/// Never split a filesystem path or an invocation containing a slash.
fn split_slash_clause(text: &str) -> (&str, &str) {
    for (start, _) in text.match_indices('/') {
        let before = &text[..start];
        let joined = before.strip_suffix(' ').is_some_and(|prefix| {
            let last = prefix.rsplit(' ').next().unwrap_or_default();
            last.eq_ignore_ascii_case("and") || last.eq_ignore_ascii_case("but")
        });
        if !joined && !before.trim_end().ends_with(',') {
            continue;
        }
        let next = &text[start..];
        // The longest supported command is "/require-skill". Bound the
        // lookahead even for a long token full of commas and slashes.
        if let Some(end) = next.bytes().take(15).position(|byte| byte == b' ')
            && slash_kind(&next[..end]).is_some()
        {
            return (before.trim_end(), next);
        }
    }
    (text, "")
}

fn parse_clause(mut trimmed: &str, directives: &mut Vec<ParsedDirective>) {
    if trimmed.starts_with('/') {
        let Some((command, args)) = trimmed.split_once(' ') else {
            return;
        };
        let Some(kind) = slash_kind(command) else {
            return;
        };
        let (name, suffix) = directive_target(args);
        let target = clean_target_name(name);
        if target.is_empty() {
            return;
        }
        directives.push(ParsedDirective { target, kind });
        trimmed = suffix.trim_start();
        if !name.ends_with(',')
            && !trimmed.starts_with(',')
            && !trimmed.split_whitespace().next().is_some_and(|word| {
                word.eq_ignore_ascii_case("and") || word.eq_ignore_ascii_case("but")
            })
        {
            return;
        }
    }
    directives.extend(natural_directives(trimmed));
}

/// Longer phrases first: a shorter one at the same offset is the same phrase.
const DIRECTIVE_PREFIXES: &[&str] = &[
    "exclude skill ",
    "use skill ",
    "require skill ",
    "run skill ",
    "invoke skill ",
    "execute skill ",
    "use ", // Only the narrow "do not use X" / "don't use X" shorthand.
];

/// A comma may join two directives without a space. Only separate a
/// recognized next clause: never shorten an exact name like "alpha,beta"
/// into a different, potentially installed skill.
fn directive_target(args: &str) -> (&str, &str) {
    let (name, suffix) = args.split_once(' ').unwrap_or((args, ""));
    if let Some((target, next)) = name.rsplit_once(',')
        && !next.is_empty()
    {
        let clause = &args[target.len() + 1..];
        // Only the joining word and negation can precede an action.
        // Bound lookahead even in a long chain of directives.
        let mut rest = clause;
        let mut before = String::new();
        for _ in 0..=3 {
            if DIRECTIVE_PREFIXES.iter().any(|prefix| {
                rest.as_bytes()
                    .get(..prefix.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
                    && directive_kind(&before, prefix).is_some()
            }) {
                return (target, &args[target.len()..]);
            }
            let Some((word, tail)) = rest.split_once(' ') else {
                break;
            };
            let word = word.to_ascii_lowercase().replace('\u{2019}', "'");
            if !matches!(
                word.as_str(),
                "and"
                    | "but"
                    | "do"
                    | "must"
                    | "should"
                    | "not"
                    | "don't"
                    | "dont"
                    | "never"
                    | "shouldn't"
                    | "mustn't"
            ) {
                break;
            }
            before.push_str(&word);
            before.push(' ');
            rest = tail;
        }
    }
    (name, suffix)
}

/// A prohibition on running a skill excludes it from advisory ranking too.
/// A negated requirement ("don't require skill X") does not forbid using it.
/// Punctuation ends the clause: "No, use skill X" still requires X.
fn directive_kind(before: &str, prefix: &str) -> Option<DirectiveKind> {
    let mut words = before
        .split_whitespace()
        .rev()
        .map(|word| word.rsplit(',').next().unwrap_or_default());
    let word = words.next().unwrap_or_default().replace('\u{2019}', "'");
    let previous = words.next();
    let direct = word == "don't" || (word == "not" && previous == Some("do"));
    if prefix == "use " {
        return direct.then_some(DirectiveKind::Exclude);
    }
    let prohibited = direct
        || matches!(word.as_str(), "dont" | "never" | "shouldn't" | "mustn't")
        || (word == "not" && matches!(previous, Some("must" | "should")));
    let negated = prohibited
        || matches!(
            word.as_str(),
            "not" | "no" | "avoid" | "without" | "cannot" | "can't" | "won't"
        );
    match prefix {
        "exclude skill " => (!negated).then_some(DirectiveKind::Exclude),
        "require skill " => (!negated).then_some(DirectiveKind::Require),
        _ if prohibited => Some(DirectiveKind::Exclude),
        _ if negated => None,
        _ => Some(DirectiveKind::Require),
    }
}

/// Internal dots belong to exact invocation names. A terminal dot, or one
/// followed by whitespace, still separates ordinary prose sentences.
fn directive_segments(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices(['\n', ';', '.'])
        .filter(|(offset, delimiter)| {
            *delimiter != "."
                || text[offset + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .chain(std::iter::once((text.len(), "")))
        .scan(0, |start, (end, delimiter)| {
            let segment = &text[*start..end];
            *start = end + delimiter.len();
            Some(segment)
        })
}

/// Every `(offset, target)` a prefix introduces in the segment, not only the
/// first occurrence: "to reuse skill output, use skill deploy" must still see
/// the second. Where a longer prefix already matched at an offset, a shorter
/// one there is the same phrase and is skipped.
fn natural_directives(original: &str) -> impl Iterator<Item = ParsedDirective> {
    let line = original.to_ascii_lowercase();
    let mut found = BTreeMap::new();
    for &prefix in DIRECTIVE_PREFIXES {
        for (pos, _) in line.match_indices(prefix) {
            // Must be at line start or preceded by punctuation/space
            let bounded = pos == 0
                || line.as_bytes()[pos - 1].is_ascii_whitespace()
                || line.as_bytes()[pos - 1] == b'.'
                || line.as_bytes()[pos - 1] == b';'
                || line.as_bytes()[pos - 1] == b',';
            if !bounded || (prefix == "use " && line[pos..].starts_with("use skill ")) {
                continue;
            }
            let Some(kind) = directive_kind(&line[..pos], prefix) else {
                continue;
            };
            // ASCII case folding preserves byte offsets, but only the
            // directive vocabulary is case-insensitive. Targets are exact.
            let after = &original[pos + prefix.len()..];
            let (first_word, _) = directive_target(after);
            let target = clean_target_name(first_word);
            if !target.is_empty() && !(prefix == "use " && target.eq_ignore_ascii_case("skill")) {
                found.insert(pos, ParsedDirective { target, kind });
            }
        }
    }
    found.into_values()
}

fn clean_target_name(word: &str) -> String {
    // An opaque span may interrupt either a target or its introducing phrase.
    // Never turn the remaining fragment into a different explicit reference.
    if word.contains('\0') {
        return String::new();
    }
    word.trim_matches(|c: char| {
        !c.is_alphanumeric() && c != '-' && c != '_' && c != '.' && c != '/'
    })
    .to_string()
}

/// Remove Markdown examples before looking for user directives. An opaque span
/// leaves an opaque marker and segment boundary: removing a quoted target must
/// not manufacture a different requirement or treat a stranded "skill" keyword
/// as the target of the shorter "do not use" exclusion phrase. The marker is
/// internal to this parser and is rejected by `clean_target_name`.
/// English apostrophes / contractions (e.g. "don't", "can't") remain prose.
fn strip_quotes_and_code_blocks(text: &str) -> String {
    let text = strip_markdown_blocks(text);
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();

    // Index runs once so differently sized unmatched delimiters cannot cause
    // quadratic rescans. A code span closes only with a run of the same length,
    // including when the span crosses a newline.
    let mut backticks: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    let mut i = 0;
    while i < n {
        if chars[i] == '`' {
            let start = i;
            while i < n && chars[i] == '`' {
                i += 1;
            }
            backticks.entry(i - start).or_default().push((start, i));
        } else {
            i += 1;
        }
    }

    i = 0;
    while i < n {
        if chars[i] == '`' {
            let start = i;
            while i < n && chars[i] == '`' {
                i += 1;
            }
            let runs = &backticks[&(i - start)];
            let next = runs.partition_point(|(offset, _)| *offset <= start);
            out.push_str("\0\n");
            if let Some((_, end)) = runs.get(next) {
                i = *end;
            } else {
                // An unfinished example is not a positive instruction.
                break;
            }
            continue;
        }

        // 3. Double quotes "..."
        if chars[i] == '"' {
            out.push_str("\0\n");
            let mut j = i + 1;
            let mut end = None;
            while j < n {
                if chars[j] == '\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if chars[j] == '"' {
                    end = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(close_idx) = end {
                i = close_idx;
                continue;
            }
            break;
        }

        // 3b. Typographic quotes “...” and ‘...’, as phones and word processors
        // type them. A ’ inside a word is an apostrophe, never an opener.
        if let Some(close_quote) = match chars[i] {
            '\u{201C}' => Some('\u{201D}'),
            '\u{2018}' => Some('\u{2019}'),
            _ => None,
        } {
            out.push_str("\0\n");
            let close = chars[i + 1..].iter().enumerate().position(|(k, &c)| {
                c == close_quote
                    && !(close_quote == '\u{2019}'
                        && chars
                            .get(i + 2 + k)
                            .is_some_and(|next| next.is_alphanumeric()))
            });
            if let Some(offset) = close {
                i += offset + 2;
                continue;
            }
            break;
        }

        // 4. Single quotes '...'
        if chars[i] == '\'' {
            // Check if this is an apostrophe within a word (e.g. don't, can't, user's)
            let is_apostrophe = i > 0 && chars[i - 1].is_alphanumeric();
            if is_apostrophe {
                out.push('\'');
                i += 1;
                continue;
            }

            out.push_str("\0\n");
            // Otherwise, look for matching closing single quote
            let mut j = i + 1;
            let mut end = None;
            while j < n {
                if chars[j] == '\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if chars[j] == '\'' && !(j + 1 < n && chars[j + 1].is_alphanumeric()) {
                    end = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(close_idx) = end {
                i = close_idx;
                continue;
            }
            break;
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

/// Fenced and indented code and blockquotes have no directive authority.
/// Keep lazy quote continuation lines inside the quote until a blank line;
/// ambiguous quoted prose must not become a hard requirement. This is a narrow
/// authority filter, not a general Markdown renderer.
fn strip_markdown_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<(u8, usize)> = None;
    let mut quoted = false;
    let mut indented = false;
    let mut after_blank = true;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let run = if indent <= 3 {
            fence_run(trimmed)
        } else {
            None
        };
        if let Some((marker, count)) = fence {
            if run.is_some_and(|(found, length)| {
                found == marker && length >= count && trimmed[length..].trim().is_empty()
            }) {
                fence = None;
                after_blank = true;
            }
            out.push('\n');
            continue;
        }
        if line.trim().is_empty() {
            quoted = false;
            after_blank = true;
            out.push('\n');
            continue;
        }
        if (indent <= 3 && trimmed.starts_with('>')) || quoted {
            quoted = true;
            indented = false;
            after_blank = false;
            out.push('\n');
            continue;
        }
        if (after_blank || indented) && (indent >= 4 || trimmed.starts_with('\t')) {
            indented = true;
            out.push('\n');
            continue;
        }
        indented = false;
        after_blank = false;
        if let Some((marker, count)) = run
            && (marker != b'`' || !trimmed[count..].contains('`'))
        {
            fence = Some((marker, count));
            out.push('\n');
            continue;
        }
        out.push_str(line);
    }
    out
}

fn fence_run(line: &str) -> Option<(u8, usize)> {
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let count = line.bytes().take_while(|byte| *byte == marker).count();
    (count >= 3).then_some((marker, count))
}

/// Resolve all explicit requirements locally against the visible roster.
pub fn resolve_explicit_requirements(
    request: &ExplicitResolutionRequest,
    roster: &ResolvedRoster,
) -> Result<ExplicitResolutionResult, ExplicitResolutionError> {
    resolve_with_unresolved_count(request, roster, 0)
}

/// Native exact-file requirements that failed before name/ID resolution still
/// consume the same invocation-wide reference budget. Their diagnostics remain
/// with the caller; an unavailable target must not evade the input limit.
pub(crate) fn resolve_with_unresolved_count(
    request: &ExplicitResolutionRequest,
    roster: &ResolvedRoster,
    unresolved_count: usize,
) -> Result<ExplicitResolutionResult, ExplicitResolutionError> {
    // 1. Validate prompt input bounds before parsing
    if let Some(prompt) = &request.user_prompt {
        let bytes = prompt.len();
        if bytes > HOOK_STDIN_BYTES.max() {
            return Err(ExplicitResolutionError::OversizedInput {
                bytes,
                limit: HOOK_STDIN_BYTES.max(),
            });
        }
    }

    // 2. Parse directives from prompt if present
    let prompt_directives = request
        .user_prompt
        .as_deref()
        .map(parse_prompt_directives)
        .unwrap_or_default();

    // 3. Collect and deduplicate positive targets
    let mut positive_targets = Vec::new();
    let mut seen_positive = HashSet::new();

    // Context references
    for id in &request.context_skill_references {
        if seen_positive.insert(id.as_str().to_string()) {
            positive_targets.push((id.as_str().to_owned(), Some(id)));
        }
    }

    // CLI required skills
    for req in &request.cli_required_skills {
        if seen_positive.insert(req.clone()) {
            positive_targets.push((req.clone(), None));
        }
    }

    // Prompt positive directives
    for d in &prompt_directives {
        if d.kind == DirectiveKind::Require && seen_positive.insert(d.target.clone()) {
            positive_targets.push((d.target.clone(), None));
        }
    }

    // 4. Collect negative targets (exclusions)
    let mut negative_targets = HashSet::new();

    for exc in &request.cli_excluded_skills {
        negative_targets.insert(exc.clone());
    }
    for d in &prompt_directives {
        if d.kind == DirectiveKind::Exclude {
            negative_targets.insert(d.target.clone());
        }
    }

    // 5. Enforce 32-reference maximum limit BEFORE resolution
    let max_allowed = MAX_EXPLICIT_REQUESTS.max();
    let reference_count = positive_targets.len().saturating_add(unresolved_count);
    if reference_count > max_allowed {
        return Err(ExplicitResolutionError::TooManyExplicitReferences {
            count: reference_count,
            limit: max_allowed,
        });
    }

    let excluded_ids = request.context_excluded_skills.iter().cloned().collect();
    let resolved_exclusions = resolve_exclusions(&negative_targets, &excluded_ids, roster);
    if positive_targets.is_empty() {
        return Ok(ExplicitResolutionResult::NoneSpecified {
            excluded_skills: resolved_exclusions,
        });
    }

    // 8. Resolve each positive target against visible roster
    let mut resolved_skills = Vec::new();
    let mut resolved_ids = HashSet::new();

    let mut unresolved = Vec::new();
    for (target, structured_id) in positive_targets {
        if (structured_id.is_none() && negative_targets.contains(&target))
            || structured_id.is_some_and(|id| excluded_ids.contains(id))
        {
            unresolved.push(UnresolvedRecord {
                target: target.clone(),
                reason: UnresolvedReason::ConflictingDirective,
                diagnostic: format!(
                    "conflicting positive and negative directives for skill '{target}'"
                ),
            });
            continue;
        }

        // A supplied stable ID cannot authorize a different binding just
        // because its invocation name happens to spell the missing ID.
        let exact_res = if let Some(id) = structured_id {
            roster.exact_id(id)
        } else if let Ok(id) = SkillId::new(target.as_str()) {
            match roster.exact_id(&id) {
                ExactResolution::Missing => roster.exact_name(&target),
                other => other,
            }
        } else {
            roster.exact_name(&target)
        };

        match exact_res {
            ExactResolution::Resolved {
                id,
                invocation,
                kind,
            } => {
                if resolved_exclusions.contains(id) {
                    unresolved.push(UnresolvedRecord {
                        target: target.clone(),
                        reason: UnresolvedReason::ConflictingDirective,
                        diagnostic: format!(
                            "skill '{target}' ({}) conflicts with an explicit exclusion",
                            id.as_str()
                        ),
                    });
                } else if resolved_ids.insert(id.clone()) {
                    // An invocation name, an opaque ID and repeated user/CLI
                    // references can name the same binding. Validate every
                    // reference, but emit that binding only once. Distinct
                    // bindings retain their own restrictions and revalidation.
                    let manual_only = kind == InvocationKind::ManualOnly;
                    resolved_skills.push(ResolvedExplicitSkill {
                        id: id.clone(),
                        invocation: invocation.clone(),
                        kind,
                        manual_only,
                    });
                }
            }
            ExactResolution::Missing => {
                unresolved.push(UnresolvedRecord {
                    target: target.clone(),
                    reason: UnresolvedReason::Missing,
                    diagnostic: format!("skill '{target}' not found in visible roster"),
                });
            }
            ExactResolution::Ambiguous => {
                unresolved.push(UnresolvedRecord {
                    target: target.clone(),
                    reason: UnresolvedReason::Ambiguous,
                    diagnostic: format!("skill '{target}' has ambiguous visibility across sources"),
                });
            }
            ExactResolution::Shadowed => {
                unresolved.push(UnresolvedRecord {
                    target: target.clone(),
                    reason: UnresolvedReason::Shadowed,
                    diagnostic: format!("skill '{target}' is shadowed by a higher-priority root"),
                });
            }
            ExactResolution::Unverified => {
                unresolved.push(UnresolvedRecord {
                    target: target.clone(),
                    reason: UnresolvedReason::Unverified,
                    diagnostic: format!("skill '{target}' has unverified harness visibility"),
                });
            }
            ExactResolution::Forbidden => {
                unresolved.push(UnresolvedRecord {
                    target: target.clone(),
                    reason: UnresolvedReason::Forbidden,
                    diagnostic: format!("skill '{target}' is forbidden by invocation restrictions"),
                });
            }
        }
    }

    // 9. All-or-nothing: if any failed, return Unavailable; else Resolved
    if !unresolved.is_empty() {
        Ok(ExplicitResolutionResult::Unavailable { unresolved })
    } else {
        Ok(ExplicitResolutionResult::Resolved {
            skills: resolved_skills,
            excluded_skills: resolved_exclusions,
        })
    }
}

/// Exclusion is a restriction, not an invocation grant. Match actual identities
/// and invocation names even for ambiguous/unverified bindings, then exclude
/// every binding of that physical skill so another alias cannot bypass it.
/// ID syntax alone cannot distinguish an invocation name from an opaque ID.
fn resolve_exclusions(
    targets: &HashSet<String>,
    ids: &BTreeSet<SkillId>,
    roster: &ResolvedRoster,
) -> Vec<SkillId> {
    let mut unmatched: HashSet<&str> = targets.iter().map(String::as_str).collect();
    let mut excluded = ids.clone();
    for skill in roster.skills() {
        let mut matches = skill
            .bindings()
            .iter()
            .any(|binding| ids.contains(&binding.id));
        for binding in skill.bindings() {
            for key in [binding.id.as_str(), binding.invocation.as_str()] {
                if targets.contains(key) {
                    unmatched.remove(key);
                    matches = true;
                }
            }
        }
        if matches {
            excluded.extend(skill.bindings().iter().map(|binding| binding.id.clone()));
        }
    }
    // Preserve unknown explicit IDs for downstream policy comparisons, without
    // inventing an additional identity for a successfully matched name.
    excluded.extend(
        unmatched
            .into_iter()
            .filter_map(|target| SkillId::new(target).ok()),
    );
    excluded.into_iter().collect()
}
