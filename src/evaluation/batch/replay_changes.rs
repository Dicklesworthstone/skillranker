//! Observable changes between two replayed policies on the same batch.
use crate::replay::ReplayPolicy;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub decision: String,
    pub skill_ids: Vec<String>,
}

impl Recommendation {
    fn from_decision(doc: &Value) -> Option<Self> {
        let decision = doc["decision"].as_str()?;
        let skill_ids = match doc.get("skills") {
            Some(skills) => skills
                .as_array()?
                .iter()
                .map(|s| s["skill_id"].as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            None if decision == "unavailable" => Vec::new(),
            None => return None,
        };
        Some(Self {
            decision: decision.to_owned(),
            skill_ids,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecommendationChange {
    pub case_id: String,
    pub baseline: Recommendation,
    pub comparison: Recommendation,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplayPolicyComparison {
    pub baseline_override: Option<ReplayPolicy>,
    pub comparison_override: ReplayPolicy,
    pub cases_requested: usize,
    pub paired_cases: usize,
    pub unknown_cases: usize,
    pub changed_recommendations: usize,
    pub unchanged_recommendations: usize,
    pub changed_decisions: usize,
    pub changed_top_skills: usize,
    pub changed_ordered_skill_lists: usize,
    pub change_details_omitted: usize,
    pub change_details: Vec<RecommendationChange>,
}

impl ReplayPolicyComparison {
    pub(super) fn new(
        requested: usize,
        baseline: Option<&ReplayPolicy>,
        comparison: &ReplayPolicy,
    ) -> Self {
        Self {
            cases_requested: requested,
            unknown_cases: requested,
            baseline_override: baseline.cloned(),
            comparison_override: comparison.clone(),
            ..Self::default()
        }
    }

    /// Called only after both replays have finished within their deadline.
    /// Missing outcomes never certify unchanged recommendations.
    pub(super) fn observe_pair(&mut self, case_id: &str, envelope: &Value) {
        let (Some(baseline), Some(comparison)) = (
            Recommendation::from_decision(&envelope["recomputed"]),
            Recommendation::from_decision(&envelope["comparison"]),
        ) else {
            return;
        };
        self.paired_cases += 1;
        self.unknown_cases -= 1;
        if baseline == comparison {
            self.unchanged_recommendations += 1;
            return;
        }
        self.changed_recommendations += 1;
        self.changed_decisions += usize::from(baseline.decision != comparison.decision);
        self.changed_top_skills += usize::from(baseline.skill_ids.first() != comparison.skill_ids.first());
        self.changed_ordered_skill_lists += usize::from(baseline.skill_ids != comparison.skill_ids);
        let change = RecommendationChange {
            case_id: case_id.to_owned(),
            baseline,
            comparison,
        };
        // Leave room in the 2 MiB output contract for the ordinary batch
        // report. Oversized details still contribute to every aggregate.
        if self.change_details.len() < 64 && serde_json::to_vec(&change).is_ok_and(|v| v.len() <= 4096) {
            self.change_details.push(change);
        } else {
            self.change_details_omitted += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compares_published_decision_and_ordered_ids_without_inventing_loss() {
        let mut report = ReplayPolicyComparison::new(4, None, &ReplayPolicy::default());
        let base = json!({"decision":"ranked","skills":[{"skill_id":"a","score":0.7},{"skill_id":"b"}]});
        let reordered = json!({"decision":"ranked","skills":[{"skill_id":"b"},{"skill_id":"a"}]});
        let mut rescored = base.clone();
        rescored["skills"][0]["score"] = json!(0.8);
        for (id, comp) in [("order", reordered), ("scores", rescored), ("missing", Value::Null)] {
            report.observe_pair(id, &json!({"recomputed":base, "comparison":comp}));
        }
        assert_eq!(report.paired_cases, 2);
        assert_eq!(report.unknown_cases, 2);
        assert_eq!(report.changed_recommendations, 1);
        assert_eq!(report.unchanged_recommendations, 1);
        assert_eq!(report.changed_top_skills, 1);
        assert_eq!(report.changed_ordered_skill_lists, 1);
        assert_eq!(report.changed_decisions, 0);
        assert_eq!(report.change_details[0].comparison.skill_ids, ["b", "a"]);
    }
}
