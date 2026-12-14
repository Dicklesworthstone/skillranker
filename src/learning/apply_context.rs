//! Resolve the policy a user-scoped calibration write would actually activate.
//!
//! The CLI captures the workspace layer with the bounded configuration reader.
//! Recheck its full file digest before publication. Only managed ranking fields
//! participate in the policy projection; credentials are never read.

use super::{LearningError, ManagedRankingPolicy};
use crate::authorized_read::{AuthorizedRoot, AuthorizedRoots, ReadError};
use crate::config::{ConfigSources, RawValue, ResolvedConfig, SettingKey, ValueSource};
use crate::identity::ContentHash;
use crate::limits::CONFIG_FILE_BYTES;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const RANKING_KEYS: [SettingKey; 7] = [
    SettingKey::RankingGate,
    SettingKey::RankingFits,
    SettingKey::RankingWFit,
    SettingKey::RankingWPrior,
    SettingKey::RankingWPhase,
    SettingKey::RankingTop,
    SettingKey::RankingShortlist,
];

#[derive(Clone, Debug)]
pub(crate) struct CalibrationApplyContext {
    project: Vec<(String, RawValue)>,
    environment: Vec<(OsString, OsString)>,
    project_file: Option<(PathBuf, Option<ContentHash>)>,
}

impl CalibrationApplyContext {
    /// Freeze only ranking and routing settings represented by calibration.
    /// Library callers without a workspace retain a user/environment scope;
    /// the CLI adds its independently selected workspace with with_project.
    pub(crate) fn from_process() -> Self {
        let environment = [
            "SR_PROVIDER",
            "SR_MODEL",
            "SR_GATE",
            "SR_FITS",
            "SR_TOP",
            "SR_SHORTLIST",
        ]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
        .collect();
        Self {
            project: Vec::new(),
            environment,
            project_file: None,
        }
    }

    pub(crate) fn with_project(
        mut self,
        workspace: PathBuf,
        project: Vec<(String, RawValue)>,
        file_digest: Option<ContentHash>,
    ) -> Self {
        self.project = project
            .into_iter()
            .filter(|(path, _)| RANKING_KEYS.iter().any(|key| key.path() == path.as_str()))
            .collect();
        self.project_file = Some((workspace, file_digest));
        self
    }

    pub(crate) fn routing_environment(&self) -> Vec<(OsString, OsString)> {
        self.environment
            .iter()
            .filter(|(name, _)| name == "SR_PROVIDER" || name == "SR_MODEL")
            .cloned()
            .collect()
    }

    fn resolve(&self, user: &ManagedRankingPolicy) -> Result<ResolvedConfig, LearningError> {
        user.validate()?;
        let sources = ConfigSources {
            trusted_user: vec![
                ("ranking.gate".into(), RawValue::Float(user.gate_threshold)),
                ("ranking.fits".into(), RawValue::Float(user.fit_threshold)),
                ("ranking.w_fit".into(), RawValue::Float(user.w_fit)),
                ("ranking.w_prior".into(), RawValue::Float(user.w_prior)),
                ("ranking.w_phase".into(), RawValue::Float(user.w_phase)),
                ("ranking.top".into(), RawValue::Integer(user.top_k.into())),
                (
                    "ranking.shortlist".into(),
                    RawValue::Integer(user.shortlist_m.into()),
                ),
            ],
            project: self.project.clone(),
            environment: self
                .environment
                .iter()
                .filter(|(name, _)| name != "SR_PROVIDER" && name != "SR_MODEL")
                .cloned()
                .collect(),
            ..ConfigSources::default()
        };
        ResolvedConfig::resolve(sources, 0).map_err(|error| {
            LearningError::PolicyConflict(format!(
                "active ranking configuration is invalid: {error}"
            ))
        })
    }

    pub(crate) fn effective_policy(
        &self,
        user: &ManagedRankingPolicy,
    ) -> Result<ManagedRankingPolicy, LearningError> {
        self.resolve(user).map(|resolved| policy(&resolved))
    }

    pub(crate) fn require_selected(
        &self,
        selected: &ManagedRankingPolicy,
    ) -> Result<(), LearningError> {
        let prospective = self.resolve(selected)?;
        if policy(&prospective) != *selected {
            return Err(LearningError::PolicyConflict(format!(
                "selected managed policy would be masked by current overrides for {}; a trusted-user calibration write would not activate the evaluated policy",
                differences(&prospective, selected)
            )));
        }
        Ok(())
    }

    pub(crate) fn require_baseline(
        &self,
        user: &ManagedRankingPolicy,
        baseline: &ManagedRankingPolicy,
    ) -> Result<(), LearningError> {
        let active = self.resolve(user)?;
        if policy(&active) != *baseline {
            return Err(LearningError::PolicyConflict(format!(
                "active managed policy differs from the evaluated baseline for {}; this report does not establish improvement over the active policy",
                differences(&active, baseline)
            )));
        }
        Ok(())
    }

    /// Missing and empty are different snapshots. A newly created file,
    /// changed override, or unsafe replacement cannot authorize mutation
    /// based on the earlier workspace layer.
    pub(crate) fn require_project_unchanged(&self) -> Result<(), LearningError> {
        let Some((workspace, expected)) = &self.project_file else {
            return Ok(());
        };
        let unavailable = || {
            LearningError::PolicyConflict(
                "project configuration is unavailable; recapture the active workspace policy before applying".into(),
            )
        };
        let authorized = AuthorizedRoot::open_absolute(workspace).map_err(|_| unavailable())?;
        let current = match AuthorizedRoots::single(authorized).read_bounded(
            0,
            Path::new(".sr/config.toml"),
            CONFIG_FILE_BYTES,
        ) {
            Ok(bytes) => Some(ContentHash::from_bytes(bytes.bytes())),
            Err(ReadError::NotFound) => None,
            Err(_) => return Err(unavailable()),
        };
        if current != *expected {
            return Err(LearningError::PolicyConflict(
                "project configuration changed before calibration publication; recapture the active workspace policy before applying".into(),
            ));
        }
        Ok(())
    }
}

fn policy(config: &ResolvedConfig) -> ManagedRankingPolicy {
    let effective = config.effective();
    ManagedRankingPolicy {
        gate_threshold: effective.gate(),
        fit_threshold: effective.fits(),
        w_fit: effective.w_fit(),
        w_prior: effective.w_prior(),
        w_phase: effective.w_phase(),
        top_k: effective.top(),
        shortlist_m: effective.shortlist(),
    }
}

fn differences(actual: &ResolvedConfig, expected: &ManagedRankingPolicy) -> String {
    let actual_policy = policy(actual);
    let equal = [
        actual_policy.gate_threshold == expected.gate_threshold,
        actual_policy.fit_threshold == expected.fit_threshold,
        actual_policy.w_fit == expected.w_fit,
        actual_policy.w_prior == expected.w_prior,
        actual_policy.w_phase == expected.w_phase,
        actual_policy.top_k == expected.top_k,
        actual_policy.shortlist_m == expected.shortlist_m,
    ];
    RANKING_KEYS
        .iter()
        .zip(equal)
        .filter(|(_, same)| !same)
        .map(|(key, _)| match actual.source(*key) {
            ValueSource::Single(layer) => format!("{} ({})", key.path(), layer.as_str()),
            ValueSource::Union(_) => key.path().to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests;
