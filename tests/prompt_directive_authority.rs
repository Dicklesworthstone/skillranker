#![cfg(unix)]
//! Quoted examples cannot acquire local user authority or bypass inference.
//! Genuine directives still resolve offline, including duplicate name/ID forms.

use serde_json::{Value, json};
use skillranker::roster::explicit::{DirectiveKind, ParsedDirective, parse_prompt_directives};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

fn required(name: &str) -> ParsedDirective {
    ParsedDirective {
        target: name.to_owned(),
        kind: DirectiveKind::Require,
    }
}

fn excluded(name: &str) -> ParsedDirective {
    ParsedDirective {
        target: name.to_owned(),
        kind: DirectiveKind::Exclude,
    }
}

const EXAMPLES: &[&str] = &[
    "> use skill example",
    "   > /use-skill example",
    "> A quoted instruction:\nuse skill example",
    "> > do not use skill example",
    "~~~text\n/use-skill example\n~~~",
    "  ~~~~text\n~~~\n/use-skill example\n~~~~",
    "````text\n```\n/use-skill example\n````",
    "~~~text\n~~~ still code\n/use-skill example\n~~~",
    "    /use-skill example",
    "\tdo not use skill example",
    "``use skill example``",
    "``literal ` tick; /use-skill example``",
    "`a multiline example\nuse skill example`",
    "\"A quote with \\\"embedded punctuation\\\"; use skill example\"",
    "'An example with \\'embedded punctuation\\'; do not use skill example'",
];

#[test]
fn markdown_and_escaped_quoted_examples_have_no_directive_authority() {
    for example in EXAMPLES {
        assert!(
            parse_prompt_directives(example).is_empty(),
            "quoted example became a directive: {example:?}"
        );
        // A real following instruction must survive the filtering.
        let prompt = format!("{example}\n\nUse skill Actual.Skill; don't use skill Other.Skill.");
        assert_eq!(
            parse_prompt_directives(&prompt),
            vec![required("Actual.Skill"), excluded("Other.Skill")],
            "{example:?}"
        );
    }
}

#[test]
fn stripping_examples_never_stitches_a_new_target_or_directive() {
    for prompt in [
        "Use skill `example` instead.",
        "Use skill \"example\" instead.",
        "Do not use skill 'example' here.",
        "Do not use skill`example` here.",
        "Don't use skill\"example\" here.",
        "Use skill part`example`rest.",
        "/use-skill part`example`rest",
        "Do not use skill 'unfinished",
        "Do not use skill `unfinished",
        "Do not use skill ‘unfinished",
        "use `an example` skill phantom",
        "use \"an example\" skill phantom",
    ] {
        assert!(parse_prompt_directives(prompt).is_empty(), "{prompt:?}");
    }
    assert_eq!(
        parse_prompt_directives("An example is `use skill wrong`. Please use skill right."),
        vec![required("right")]
    );
}

#[test]
fn unfinished_examples_never_become_hard_requirements() {
    for prompt in [
        "~~~text\nuse skill example",
        "````text\n```\nuse skill example",
        "An unfinished ` use skill example",
        "An unfinished \" use skill example",
        "An unfinished ‘ use skill example",
    ] {
        assert!(parse_prompt_directives(prompt).is_empty(), "{prompt:?}");
    }
}

#[test]
fn ordinary_apostrophes_and_actual_negative_directives_are_preserved() {
    assert_eq!(
        parse_prompt_directives(
            "The maintainers' recommendation: use skill alpha. Don't use skill beta."
        ),
        vec![required("alpha"), excluded("beta")]
    );
    assert_eq!(
        parse_prompt_directives("Don’t use skill beta; use skill alpha"),
        vec![excluded("beta"), required("alpha")]
    );
    // Wrapped prose without a preceding blank line is not indented code.
    assert_eq!(
        parse_prompt_directives("Please follow this instruction:\n    use skill alpha"),
        vec![required("alpha")]
    );
}

#[test]
fn prohibitions_cover_action_verbs_without_creating_spurious_authority() {
    for verb in ["use", "run", "invoke", "execute"] {
        for prohibition in ["Do not", "Don't", "Don’t", "Never", "must not", "mustn’t"] {
            let prompt = format!("{prohibition} {verb} skill Review.Tools, use skill Other.");
            assert_eq!(
                parse_prompt_directives(&prompt),
                vec![excluded("Review.Tools"), required("Other")],
                "{prompt:?}"
            );
        }
        let quoted = format!("Don't {verb} skill `Sample` instead.");
        assert!(parse_prompt_directives(&quoted).is_empty());
    }
    for prompt in [
        "Do not require skill alpha.",
        "Do not use skill.",
        "Don't use SKILL",
        "Don't exclude skill alpha.",
        "Why not run skill alpha?",
        "Please use alpha.",
        "/unrelated alpha, run skill beta",
        "/skill `example` and beta",
    ] {
        assert!(parse_prompt_directives(prompt).is_empty(), "{prompt:?}");
    }
    assert_eq!(
        parse_prompt_directives("Don't use alpha,never invoke skill beta"),
        vec![excluded("alpha"), excluded("beta")]
    );
    assert_eq!(
        parse_prompt_directives("/skill alpha, \"do not run skill alpha\""),
        vec![required("alpha")]
    );
    assert_eq!(
        parse_prompt_directives("/skill `example` and run skill beta"),
        vec![required("beta")]
    );
}

#[test]
fn compact_clauses_preserve_exact_targets_and_conflicts() {
    for prompt in [
        "/skill Review.Tools,do not run skill Review.Tools",
        "Use   skill Review.Tools,NEVER\tinvoke skill Review.Tools",
        "Use skill Review.Tools,but must not execute   skill Review.Tools",
        "Use skill Review.Tools,don’t use Review.Tools",
    ] {
        assert_eq!(
            parse_prompt_directives(prompt),
            vec![required("Review.Tools"), excluded("Review.Tools")],
            "{prompt:?}"
        );
    }
    assert_eq!(
        parse_prompt_directives("Don't use  skill alpha,use skill beta,exclude skill gamma"),
        vec![excluded("alpha"), required("beta"), excluded("gamma")]
    );
    for prompt in ["Use skill alpha,beta", "/skill alpha,beta"] {
        assert_eq!(
            parse_prompt_directives(prompt),
            vec![required("alpha,beta")]
        );
    }
}

#[test]
fn chained_commands_retain_each_directive_in_input_order() {
    for join in [",", ", ", " and ", " BUT "] {
        let text = format!("Use skill alpha{join}/NO-SKILL alpha{join}/skill Beta.Tools");
        assert_eq!(
            parse_prompt_directives(&text),
            vec![required("alpha"), excluded("alpha"), required("Beta.Tools")],
            "{text:?}"
        );
    }
    assert_eq!(
        parse_prompt_directives(
            "/skill Alpha,/exclude-skill Beta,invoke skill Gamma and /require-skill Delta"
        ),
        vec![
            required("Alpha"),
            excluded("Beta"),
            required("Gamma"),
            required("Delta")
        ]
    );
    for example in [
        "Compare /skill alpha and /skill beta",
        "/unrelated alpha, /skill beta",
        "/unrelated alpha and /require-skill beta",
        "Read /tmp/skill alpha and /tmp/skill beta",
    ] {
        assert!(parse_prompt_directives(example).is_empty(), "{example:?}");
    }
    assert_eq!(
        parse_prompt_directives(r#"/skill team/parser, "/no-skill team/parser""#),
        vec![required("team/parser")]
    );
}

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        // Retain the fixture: repository policy forbids automatic tree deletion.
        let root = std::env::temp_dir().join(format!(
            "sr-directive-authority-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for name in ["alpha", "beta", "manual"] {
            let dir = root.join("workspace/.claude/skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let restriction = if name == "manual" {
                "disable-model-invocation: true\nuser-invocable: true\n"
            } else {
                ""
            };
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\ndescription: Help review Rust code\n{restriction}---\nReview code carefully.\n"),
            )
            .unwrap();
        }
        for name in ["home", "config", "data", "cache"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        Self(root)
    }

    fn run(&self, prompt: &str, args: &[&str]) -> Output {
        self.run_with_events(prompt, &[], args)
    }

    fn run_with_events(&self, prompt: &str, events: &[Value], args: &[&str]) -> Output {
        self.run_with_references(prompt, events, &[], args)
    }

    fn run_with_references(
        &self,
        prompt: &str,
        events: &[Value],
        references: &[&str],
        args: &[&str],
    ) -> Output {
        let context = json!({
            "schema_version": 1, "harness": "claude_code", "producer_id": "authority-test",
            "workspace_root": self.0.join("workspace"), "session_id": "session-1",
            "agent_id": null, "branch_id": null, "context_epoch": null,
            "current_request": {"event_id": "request-1", "text": prompt,
                "attachments_omitted": false, "essential_attachment_missing": false},
            "events": events, "explicit_skill_references": references, "supplied_loads": []
        });
        std::fs::write(
            self.0.join("workspace/context.json"),
            serde_json::to_vec(&context).unwrap(),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .current_dir(self.0.join("workspace"))
            .args(["rank", "--context", "context.json", "--json"])
            .args(args)
            .output()
            .unwrap()
    }
}

fn success(output: Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_prohibitions_filter_before_ranking_and_survive_continuation() {
    let fixture = Fixture::new();
    let prompt = "Review the code. Don't invoke skill alpha, never execute skill beta.";
    let args = ["--offline", "--no-persist", "--timeout-ms", "10000"];
    let events = [
        json!({"event_id":"prior", "role":"user", "kind":"message", "text":prompt}),
        json!({"event_id":"request-1", "parent_id":"prior", "role":"user",
               "kind":"message", "text":"continue"}),
    ];
    for output in [
        fixture.run(prompt, &args),
        fixture.run("Don't use alpha,never invoke skill beta", &args),
        fixture.run_with_events("continue", &events, &args),
    ] {
        let doc = success(output);
        assert_eq!(doc["decision"], "abstain", "{doc}");
        assert_eq!(doc["reason"], "excluded");
        assert_eq!(doc["usage"]["http_attempts"], 0);
    }
    let doc = success(fixture.run("Do not run skill alpha. Review the code.", &["--dry-run"]));
    let wide = &doc["provider_request"]["stages"][0];
    assert_eq!(wide["candidates"], 1, "{doc}");
    let wire: Value = serde_json::from_str(wide["request"].as_str().unwrap()).unwrap();
    assert!(
        wire["questions"]["which"]["criteria"]
            .as_object()
            .unwrap()
            .values()
            .any(|text| text.as_str().unwrap().starts_with("beta: "))
    );
}

#[test]
fn cli_slash_commands_preserve_following_prohibitions_and_conflicts() {
    let fixture = Fixture::new();
    let args = ["--offline", "--no-persist", "--timeout-ms", "10000"];
    for prompt in [
        "/skill alpha, do not use skill alpha",
        "/skill alpha,/no-skill alpha",
        "Use skill alpha and /exclude-skill alpha",
        "/skill alpha,do not use skill alpha",
        "/use-skill alpha but don't run skill alpha",
        "/exclude-skill alpha and invoke skill alpha",
    ] {
        let output = fixture.run(prompt, &args);
        assert_eq!(output.status.code(), Some(5), "{prompt}: {output:?}");
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["decision"], "unavailable");
        assert_eq!(doc["error"]["kind"], "unresolved-explicit");
    }
    let doc = success(fixture.run("/no-skill alpha, invoke skill beta", &args));
    assert_eq!(doc["decision"], "explicit");
    assert_eq!(doc["skills"][0]["invocation_name"], "beta");
    assert_eq!(doc["usage"]["http_attempts"], 0);
}

#[test]
fn cli_examples_neither_bypass_inference_nor_create_missing_requirements() {
    let fixture = Fixture::new();
    for example in [
        "> use skill alpha",
        "~~~text\n/use-skill not-installed\n~~~",
        "``use skill alpha``",
        "    /use-skill not-installed",
    ] {
        let prompt = format!("Review the Rust changes and explain this example.\n\n{example}");
        let value = success(fixture.run(&prompt, &["--dry-run"]));
        assert_eq!(value["kind"], "preview", "{value}");
        assert!(value["local_decision"].is_null(), "{example:?}: {value}");
        assert_eq!(
            value["provider_request"]["stages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn cli_real_request_survives_quoted_conflicts_and_missing_examples() {
    let fixture = Fixture::new();
    for example in [
        "> do not use skill alpha",
        "~~~text\n/use-skill not-installed\n~~~",
        "``do not use skill alpha``",
        "    /exclude-skill alpha",
    ] {
        let prompt = format!("{example}\n\n/use-skill alpha");
        let value = success(fixture.run(&prompt, &["--offline", "--no-persist"]));
        assert_eq!(value["decision"], "explicit", "{value}");
        assert_eq!(value["skills"].as_array().unwrap().len(), 1);
        assert_eq!(value["skills"][0]["invocation_name"], "alpha");
        assert_eq!(value["usage"]["http_attempts"], 0);
    }
}

#[test]
fn cli_resolves_one_binding_once_when_requested_by_name_and_opaque_id() {
    let fixture = Fixture::new();
    for name in ["alpha", "manual"] {
        let first = success(fixture.run(
            &format!("/use-skill {name}"),
            &["--offline", "--no-persist"],
        ));
        let id = first["skills"][0]["skill_id"].as_str().unwrap();
        let repeated = success(fixture.run(
            &format!("/use-skill {name}"),
            &["--offline", "--no-persist", "--require-skill", id],
        ));
        assert_eq!(repeated["skills"], first["skills"]);
        assert_eq!(repeated["usage"]["http_attempts"], 0);

        // Deduplication never hides a real exclusion of that binding.
        let output = fixture.run(
            &format!("/exclude-skill {name}"),
            &["--offline", "--no-persist", "--require-skill", id],
        );
        assert_eq!(output.status.code(), Some(5));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["kind"], "unresolved-explicit");
    }
}

#[test]
fn imported_references_bind_only_by_id_and_every_failed_target_is_reported() {
    let fixture = Fixture::new();
    let args = ["--offline", "--no-persist"];
    let by_name = success(fixture.run("/use-skill alpha", &args));
    let id = by_name["skills"][0]["skill_id"].as_str().unwrap();
    let by_id = success(fixture.run_with_references("Review the code.", &[], &[id], &args));
    assert_eq!(by_id["skills"], by_name["skills"]);

    // The missing ID spells a real invocation name. Even a same-spelling
    // prompt directive cannot make that structured requirement resolve.
    let out = fixture.run_with_references("/use-skill alpha", &[], &["alpha"], &args);
    assert_eq!(out.status.code(), Some(5));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["unresolved"][0]["reference"], "alpha");
    assert_eq!(doc["unresolved"][0]["reason"], "missing");

    let out = fixture.run_with_references(
        "Use skill beta; do not use skill beta; use skill absent.",
        &[],
        &["alpha"],
        &args,
    );
    assert_eq!(out.status.code(), Some(5));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let failures: std::collections::BTreeMap<_, _> = doc["unresolved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["reference"].as_str().unwrap(),
                row["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        failures,
        [
            ("alpha", "missing"),
            ("beta", "conflicting-directive"),
            ("absent", "missing")
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn cli_distinguishes_case_sensitive_names_without_weakening_real_conflicts() {
    let fixture = Fixture::new();
    // Different roots also keep this fixture valid on a case-insensitive
    // filesystem: the actual invocation names remain distinct local identities.
    let upper = fixture.0.join("home/.claude/skills/Alpha");
    std::fs::create_dir_all(&upper).unwrap();
    std::fs::write(
        upper.join("SKILL.md"),
        "---\ndescription: Review the public API\n---\nReview API compatibility.\n",
    )
    .unwrap();
    for (prompt, expected) in [
        ("Use skill Alpha; do not use skill alpha.", "Alpha"),
        ("Use skill alpha; do not use skill Alpha.", "alpha"),
        (
            "Use skill Alpha. \"Do not use skill Alpha\" is a quoted example.",
            "Alpha",
        ),
    ] {
        let value = success(fixture.run(prompt, &["--offline", "--no-persist"]));
        assert_eq!(value["decision"], "explicit", "{value}");
        assert_eq!(value["skills"].as_array().unwrap().len(), 1);
        assert_eq!(value["skills"][0]["invocation_name"], expected);
        assert_eq!(value["usage"]["http_attempts"], 0);
    }
    let output = fixture.run(
        "Use skill Alpha; do not use skill Alpha.",
        &["--offline", "--no-persist"],
    );
    assert_eq!(output.status.code(), Some(5));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["decision"], "unavailable");
    assert_eq!(value["error"]["kind"], "unresolved-explicit");
}

#[test]
fn configured_exclusions_use_exact_bindings_and_preserve_alias_closure() {
    let fixture = Fixture::new();
    let skills = fixture.0.join("workspace/.claude/skills");
    let alias = skills.join("alpha_alias");
    let unrelated = skills.join("unrelated");
    std::fs::create_dir_all(&alias).unwrap();
    std::fs::create_dir_all(&unrelated).unwrap();
    std::os::unix::fs::symlink(skills.join("alpha/SKILL.md"), alias.join("SKILL.md")).unwrap();
    // The human-facing title matches another skill's callable name. It must
    // not give that other name authority over this independent skill.
    std::fs::write(
        unrelated.join("SKILL.md"),
        "---\nname: alpha\ndescription: Review an independent API\n---\nCheck API compatibility.\n",
    )
    .unwrap();
    let original = success(fixture.run(
        "/use-skill alpha",
        &["--offline", "--no-persist", "--timeout-ms", "10000"],
    ));
    let original_id = original["skills"][0]["skill_id"].as_str().unwrap();
    let config_dir = fixture.0.join("config/sr");
    std::fs::create_dir_all(&config_dir).unwrap();

    for target in ["alpha", "alpha_alias", original_id] {
        std::fs::write(
            config_dir.join("config.toml"),
            format!("[ranking]\nexclude_skills = [{target:?}]\n"),
        )
        .unwrap();
        let preview = success(fixture.run(
            "Review the public API changes.",
            &["--dry-run", "--timeout-ms", "10000"],
        ));
        assert_eq!(preview["kind"], "preview");
        assert!(preview["local_decision"].is_null(), "{preview}");
        let stage = &preview["provider_request"]["stages"][0];
        let request: Value = serde_json::from_str(stage["request"].as_str().unwrap()).unwrap();
        let criteria = request["questions"]["which"]["criteria"]
            .as_object()
            .unwrap();
        let candidates: Vec<&str> = criteria
            .iter()
            .filter(|(id, _)| id.as_str() != "__none__")
            .map(|(_, text)| text.as_str().unwrap())
            .collect();
        assert_eq!(stage["candidates"], 2, "{target}: {preview}");
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates.iter().any(|text| text.starts_with("beta: ")),
            "{target}: {candidates:?}"
        );
        assert!(
            candidates
                .iter()
                .any(|text| text.starts_with("unrelated: ")),
            "{target}: {candidates:?}"
        );

        // Excluding either binding or its opaque ID still excludes the whole
        // physical skill. Asking by another alias cannot bypass the preference.
        for name in ["alpha", "alpha_alias"] {
            let output = fixture.run(
                &format!("/use-skill {name}"),
                &["--offline", "--no-persist", "--timeout-ms", "10000"],
            );
            assert_eq!(output.status.code(), Some(5));
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["error"]["kind"], "unresolved-explicit");
            assert_eq!(value["usage"]["http_attempts"], 0);
        }
        let independent = success(fixture.run(
            "/use-skill unrelated",
            &["--offline", "--no-persist", "--timeout-ms", "10000"],
        ));
        assert_eq!(independent["skills"][0]["invocation_name"], "unrelated");
    }
}

#[test]
fn cli_exclusions_union_with_config_and_filter_both_explicit_and_ordinary_ranking() {
    let fixture = Fixture::new();
    let alpha = success(fixture.run("/use-skill alpha", &["--offline", "--no-persist"]));
    let alpha_id = alpha["skills"][0]["skill_id"].as_str().unwrap();
    let config_dir = fixture.0.join("config/sr");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[ranking]\nexclude_skills = [\"manual\"]\n",
    )
    .unwrap();
    let exclusions = ["--exclude-skill", alpha_id, "--exclude-skill", "beta"];
    for name in ["alpha", "beta", "manual"] {
        let mut args = vec!["--offline", "--no-persist", "--timeout-ms", "10000"];
        args.extend(exclusions);
        let output = fixture.run(&format!("/use-skill {name}"), &args);
        assert_eq!(output.status.code(), Some(5), "{name}: {output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["kind"], "unresolved-explicit");
        assert_eq!(value["usage"]["http_attempts"], 0);
    }

    let preview = success(fixture.run(
        "Review the Rust changes.",
        &[
            "--exclude-skill",
            alpha_id,
            "--dry-run",
            "--timeout-ms",
            "10000",
        ],
    ));
    let stage = &preview["provider_request"]["stages"][0];
    let request: Value = serde_json::from_str(stage["request"].as_str().unwrap()).unwrap();
    let candidates = request["questions"]["which"]["criteria"]
        .as_object()
        .unwrap();
    assert_eq!(stage["candidates"], 1, "{preview}");
    assert!(
        candidates
            .values()
            .any(|text| text.as_str().unwrap().starts_with("beta: "))
    );

    let fresh = success(fixture.run("/use-skill alpha", &["--offline", "--no-persist"]));
    assert_eq!(fresh["skills"][0]["skill_id"], alpha_id, "{fresh}");
}

#[test]
fn unresolved_explicit_names_are_redacted_in_both_public_error_fields() {
    let fixture = Fixture::new();
    let token = format!("ghp_{}", "a".repeat(36));
    for (name, displayed) in [
        (token.as_str(), "[REDACTED]"),
        ("absent-loader", "absent-loader"),
    ] {
        let output = fixture.run(
            &format!("/use-skill {name}"),
            &["--offline", "--no-persist", "--timeout-ms", "10000"],
        );
        assert_eq!(output.status.code(), Some(5));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["error"]["kind"], "unresolved-explicit");
        assert_eq!(document["unresolved"][0]["reason"], "missing");
        assert_eq!(document["unresolved"][0]["reference"], displayed);
        assert!(
            document["error"]["message"]
                .as_str()
                .unwrap()
                .contains(displayed)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&token));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&token));
    }
}

#[test]
fn invalid_or_oversized_explicit_diagnostics_withhold_the_whole_value() {
    use skillranker::output::{
        ErrorKind, MAX_TEXT_BYTES, OutputDocument, UnresolvedReason, UnresolvedReference,
    };

    for name in [
        "private\nreference".to_owned(),
        "x".repeat(MAX_TEXT_BYTES + 1),
    ] {
        let document = OutputDocument::failure_with_details(
            ErrorKind::UnresolvedExplicit,
            &name,
            "Inspect the roster.",
            false,
        )
        .with_unresolved(vec![UnresolvedReference {
            reference: name,
            reason: UnresolvedReason::Restricted,
        }])
        .unwrap();
        let value = document.as_value();
        assert_eq!(value["unresolved"][0]["reference"], "[REDACTED]");
        assert_eq!(
            value["error"]["message"],
            "The requested operation is unavailable."
        );
    }
}

#[test]
fn an_unresolved_historical_requirement_keeps_authority_on_the_next_turn() {
    let fixture = Fixture::new();
    let event = |id: &str, parent: Option<&str>, text: &str| {
        json!({
            "event_id": id, "parent_id": parent, "turn_id": null, "agent_id": null,
            "branch_id": null, "role": "user", "kind": "message", "timestamp_unix_ms": null,
            "text": text, "tool": null
        })
    };
    // A natural or slash directive names an invocation. It need not parse as
    // an opaque skill ID; even a reserved ID spelling must reach the roster.
    for prompt in ["continue", "/use-skill alpha"] {
        let events = [
            event("prior", None, "/use-skill __none__"),
            event("request-1", Some("prior"), prompt),
        ];
        let output = fixture.run_with_events(
            prompt,
            &events,
            &["--offline", "--no-persist", "--timeout-ms", "10000"],
        );
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(5), "{document}");
        assert_eq!(document["error"]["kind"], "unresolved-explicit");
        assert_eq!(document["unresolved"][0]["reference"], "__none__");
        assert_eq!(document["unresolved"][0]["reason"], "missing");
    }
}
