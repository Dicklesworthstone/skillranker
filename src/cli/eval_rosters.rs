//! Bind live evaluation labels, disclosure previews and paid calls to the
//! production roster of each normalized session.
use super::{Failure, finish_invocation, invalid};
use crate::evaluation::batch::{LiveEvaluationCase, RankingExperiment, VariantKind};
use crate::identity::HarnessId;
use crate::pipeline::roster::Source;
use crate::roster::resolution::ResolvedRoster;
use crate::runtime::{EntryClock, ProcessInvocation};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

type Snapshots = BTreeMap<Option<VariantKind>, [u8; 32]>;

pub(super) struct EvaluationRosters {
    pub ids: BTreeMap<String, BTreeSet<String>>,
    pub variant_ids: BTreeMap<VariantKind, BTreeSet<String>>,
    pub snapshots: BTreeMap<String, Snapshots>,
}

fn binding_ids(roster: &ResolvedRoster) -> BTreeSet<String> {
    roster
        .skills()
        .iter()
        .flat_map(|skill| skill.bindings().iter().map(|b| b.id.as_str().to_owned()))
        .collect()
}

impl EvaluationRosters {
    #[allow(clippy::too_many_arguments)]
    pub fn resolve<'a>(
        clock: &EntryClock,
        workspace: &Path,
        home: Option<&Path>,
        configured: &[crate::privacy::SkillRoot],
        cases: impl Iterator<Item = &'a LiveEvaluationCase>,
        manifest: Option<&Path>,
        variant_manifests: &BTreeMap<VariantKind, PathBuf>,
        overlays: Option<&crate::experiments::DescriptionOverlays>,
        experiment: Option<RankingExperiment>,
    ) -> Result<Self, Failure> {
        let mut harnesses = BTreeSet::new();
        for case in cases {
            let name = case.context["harness"]
                .as_str()
                .ok_or_else(|| invalid("A live case needs a normalized context harness"))?;
            harnesses.insert(
                HarnessId::new(name)
                    .map_err(|_| invalid("A live case has an invalid harness identifier"))?,
            );
        }
        let unavailable = |_| {
            (
                6u8,
                "timeout",
                "Local evaluation runtime unavailable".into(),
            )
        };
        let invocation = ProcessInvocation::from_clock(*clock).map_err(unavailable)?;
        let profile = harnesses
            .iter()
            .any(|harness| harness.as_str() == crate::adapter::CLAUDE_CODE_ID)
            .then(|| super::claude_profile_from_process(home))
            .transpose()?;
        let outcome = invocation.request_cx().map_err(unavailable).and_then(|cx| {
            let mut result = Self {
                ids: BTreeMap::new(),
                variant_ids: BTreeMap::new(),
                snapshots: BTreeMap::new(),
            };
            for harness in &harnesses {
                let load = |manifest: Option<&Path>| {
                    let source = Source {
                        workspace,
                        home,
                        claude_profile: profile.as_ref().and_then(crate::claude_profile::ClaudeProfile::override_directory),
                        manifest,
                        configured,
                        harness,
                    };
                    invocation
                        .runtime()
                        .block_on(source.load_concurrent(&cx, clock))
                };
                let baseline = load(manifest)?;
                let digest = crate::pipeline::evaluation_roster_digest(&baseline);
                let mut snapshots = BTreeMap::from([(None, digest)]);
                if let Some(overlays) = overlays {
                    baseline
                        .with_description_overlays(overlays)
                        .map_err(|error| {
                            let kind = error.kind();
                            (kind.exit_code() as u8, kind.as_str(), error.to_string())
                        })?;
                    snapshots.insert(Some(VariantKind::DescriptionOverlay), digest);
                }
                if let Some(experiment) = experiment {
                    snapshots.insert(Some(experiment.variant_kind()), digest);
                }
                for (kind, path) in variant_manifests {
                    let varied = load(Some(path))?;
                    super::validate_eval_roster_variant(&baseline, &varied, *kind)?;
                    let ids = binding_ids(&varied);
                    let frozen_ids = result
                        .variant_ids
                        .entry(*kind)
                        .or_insert_with(|| ids.clone());
                    if *frozen_ids != ids {
                        return Err(invalid(
                            "A roster variant resolves to different skills across harnesses",
                        ));
                    }
                    snapshots.insert(
                        Some(*kind),
                        crate::pipeline::evaluation_roster_digest(&varied),
                    );
                }
                result
                    .ids
                    .insert(harness.as_str().to_owned(), binding_ids(&baseline));
                result
                    .snapshots
                    .insert(harness.as_str().to_owned(), snapshots);
            }
            Ok(result)
        });
        finish_invocation(invocation, outcome)
    }

    pub fn digest(
        &self,
        case: &LiveEvaluationCase,
        variant: Option<VariantKind>,
    ) -> Option<[u8; 32]> {
        let snapshots = self.snapshots.get(case.context["harness"].as_str()?)?;
        snapshots
            .get(&variant)
            .or_else(|| snapshots.get(&None))
            .copied()
    }

    pub fn report_snapshots(&self) -> BTreeMap<String, String> {
        let mut report = BTreeMap::new();
        for (harness, snapshots) in &self.snapshots {
            for (kind, digest) in snapshots {
                let name = match kind {
                    None => "baseline",
                    Some(VariantKind::DescriptionOverlay) => "description-overlay",
                    Some(VariantKind::MultiviewRetrieval) => "multiview",
                    Some(VariantKind::PassageExcerpts) => "passages",
                    Some(VariantKind::DecoyRoster) => "decoy-roster",
                    Some(VariantKind::LookalikeRoster) => "lookalike-roster",
                    Some(VariantKind::HostileDescriptionRoster) => "hostile-description-roster",
                    Some(_) => continue,
                };
                let key = if self.snapshots.len() == 1 {
                    name.to_owned()
                } else {
                    format!("{name}/{harness}")
                };
                report.insert(key, blake3::Hash::from(*digest).to_hex().to_string());
            }
        }
        report
    }
}
