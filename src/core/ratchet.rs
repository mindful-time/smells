use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::{
    core::model::Implementation,
    policy::{Mode, Policy, Selection},
    report::{Finding, Report},
};

/// Auditable summary of a two-snapshot Git-reference Debt Envelope ratchet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RatchetSummary {
    pub reference_ref: String,
    pub reference_commit: String,
    pub reference_blockers: usize,
    pub candidate_blockers: usize,
    pub regressed_blockers: usize,
    pub legacy_within_envelope: usize,
    /// Review findings in the reference snapshot before filtering.
    pub reference_review: usize,
    /// Review findings in the reference snapshot excluding non-blocking CRAP estimates,
    /// for apples-to-apples burn-rate ledger tracking with `smells doctor`.
    #[serde(skip)]
    pub reference_comparable_review: usize,
    /// Review findings whose rule, path and symbol already matched in the reference.
    pub legacy_review: usize,
    #[serde(skip)]
    pub legacy_review_keys: BTreeSet<FindingKey>,
    pub burndown_delta: isize,
    pub reference_suppressions: usize,
    pub candidate_suppressions: usize,
    pub new_suppressions: usize,
    pub suppression_guardrail_triggered: bool,
    pub policy_changed: bool,
    pub policy_weakened_rules: Vec<String>,
}

/// Default-on, machine-verifiable run completeness and anti-gaming attestation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RunAttestation {
    pub complete: bool,
    pub exit_code: u8,
    pub rules_selected: usize,
    pub rules_measured: usize,
    pub rules_incomplete: usize,
    pub history_complete: bool,
    pub policy_sha256: String,
    pub suppressions_total: usize,
    pub ratchet_active: bool,
}

/// Immutable comparison context passed into the pure ratchet engine.
pub(crate) struct RatchetContext<'a> {
    pub(crate) reference_ref: &'a str,
    pub(crate) reference_commit: &'a str,
    pub(crate) reference_policy_sha256: Option<&'a str>,
    pub(crate) candidate_policy_sha256: &'a str,
    pub(crate) reference_policy: Option<&'a Policy>,
    pub(crate) candidate_policy: &'a Policy,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EnvelopeScope {
    rule_id: String,
    implementations: Vec<String>,
}

type ReferenceByKey = BTreeMap<FindingKey, Vec<f64>>;
type ReferenceGroups = BTreeMap<EnvelopeScope, ReferenceByKey>;
type CandidateByKey = BTreeMap<FindingKey, Vec<(usize, f64)>>;
type CandidateGroups = BTreeMap<EnvelopeScope, CandidateByKey>;
/// Rule, path and symbol of a finding, used to match each surviving finding
/// against its own reference allowance before applying vacated-slot fallback.
pub(crate) type FindingKey = (String, String, String);

fn finding_key(finding: &Finding) -> FindingKey {
    (
        finding.rule_id.clone(),
        finding.location.path.clone(),
        finding.symbol.clone(),
    )
}

fn is_review(finding: &Finding) -> bool {
    matches!(finding.status.as_str(), "indicator" | "reported_by_role")
}

/// Keys of the candidate review findings that already matched in the reference, so a
/// `--base` Finding Log can list only the review findings the change introduced.
fn legacy_review_keys(reference: Option<&Report>, candidate: &Report) -> BTreeSet<FindingKey> {
    let Some(reference) = reference else {
        return BTreeSet::new();
    };
    let known: BTreeSet<_> = reference
        .evidence
        .findings
        .iter()
        .filter(|finding| is_review(finding))
        .map(finding_key)
        .collect();
    candidate
        .evidence
        .findings
        .iter()
        .filter(|finding| is_review(finding))
        .map(finding_key)
        .filter(|key| known.contains(key))
        .collect()
}

impl RatchetSummary {
    pub(crate) fn is_legacy_review(&self, finding: &Finding) -> bool {
        is_legacy_review(&self.legacy_review_keys, finding)
    }
}

fn is_legacy_review(legacy_review_keys: &BTreeSet<FindingKey>, finding: &Finding) -> bool {
    is_review(finding) && legacy_review_keys.contains(&finding_key(finding))
}

/// Extract a deterministic numeric burden for ordering findings within one rule.
pub(crate) fn finding_burden(finding: &Finding) -> f64 {
    value_burden(&finding.evaluation.observed)
}

fn value_burden(value: &serde_json::Value) -> f64 {
    if let Some(number) = value.as_f64() {
        return number;
    }
    if let Some(map) = value.as_object() {
        // Duplicate-code pairs observe `{intersection, union}`. Only the shared
        // token mass is debt: counting `union` would make diverging a copy look
        // worse, while growing both copies in lockstep must still regress.
        if let Some(shared) = map.get("intersection").and_then(serde_json::Value::as_f64) {
            return shared;
        }
        let sum: f64 = map.values().filter_map(serde_json::Value::as_f64).sum();
        if sum > 0.0 {
            return sum;
        }
    }
    1.0
}

/// Canonical set of manifest-owned implementations participating in a finding.
pub(crate) fn finding_implementation_scope(
    finding: &Finding,
    implementations: &[Implementation],
) -> Vec<String> {
    let mut owners = BTreeSet::new();
    for implementation in implementations {
        if finding_touches_implementation(finding, &implementation.source_files) {
            owners.insert(implementation.id.clone());
        }
    }
    owners.into_iter().collect()
}

fn finding_touches_implementation(finding: &Finding, source_files: &[String]) -> bool {
    source_files.binary_search(&finding.location.path).is_ok()
        || finding
            .related_locations
            .iter()
            .any(|location| source_files.binary_search(&location.path).is_ok())
}

/// Optimal two-pointer descending dominance match.
///
/// Both `reference` and `candidates` must be sorted in descending burden order.
/// Returns the candidate finding indices that cannot be covered by a distinct
/// equal-or-greater reference allowance.
pub(crate) fn envelope_regressed_indices(
    reference: &[f64],
    candidates: &[(usize, f64)],
) -> Vec<usize> {
    let mut ref_index = 0usize;
    let mut regressed = Vec::new();
    for &(finding_index, burden) in candidates {
        if ref_index < reference.len() && burden <= reference[ref_index] {
            ref_index += 1;
        } else {
            regressed.push(finding_index);
        }
    }
    regressed
}

/// Detect whether any required rule in the reference policy was weakened in the
/// candidate policy (mode downgrade or looser numeric parameter threshold).
pub(crate) fn detect_policy_weakening(
    reference_policy: Option<&Policy>,
    candidate_policy: &Policy,
) -> Vec<String> {
    let Some(reference) = reference_policy else {
        return Vec::new();
    };
    let mut weakened = Vec::new();
    for (rule_id, ref_rule) in &reference.rules {
        if ref_rule.mode != Mode::Required {
            continue;
        }
        let Some(cand_rule) = candidate_policy.rules.get(rule_id) else {
            weakened.push(rule_id.clone());
            continue;
        };
        if rule_selection_weakened(ref_rule, cand_rule) {
            weakened.push(rule_id.clone());
        }
    }
    weakened
}

fn rule_selection_weakened(reference: &Selection, candidate: &Selection) -> bool {
    if candidate.mode != Mode::Required {
        return true;
    }
    reference.parameters.iter().any(|(name, ref_value)| {
        let Some(cand_value) = candidate.parameters.get(name) else {
            return true;
        };
        parameter_weakened(name, *ref_value, *cand_value)
    })
}

fn parameter_weakened(name: &str, reference: u64, candidate: u64) -> bool {
    (name.starts_with("maximum") || name.starts_with("minimum")) && candidate > reference
}

fn reference_blocker_groups(reference_report: Option<&Report>) -> (ReferenceGroups, usize, usize) {
    let Some(report) = reference_report else {
        return (BTreeMap::new(), 0, 0);
    };
    let scopes = &report.implementation_scopes;
    let findings = &report.evidence.findings;
    let suppressions = findings
        .iter()
        .filter(|finding| finding.status == "ignored_match")
        .count();
    let mut groups: ReferenceGroups = BTreeMap::new();
    let mut blockers = 0usize;
    for finding in findings.iter().filter(|finding| finding.blocking) {
        blockers += 1;
        let scope = EnvelopeScope {
            rule_id: finding.rule_id.clone(),
            implementations: finding_implementation_scope(finding, scopes),
        };
        groups
            .entry(scope)
            .or_default()
            .entry(finding_key(finding))
            .or_default()
            .push(finding_burden(finding));
    }
    for by_key in groups.values_mut() {
        for burdens in by_key.values_mut() {
            burdens.sort_by(f64::total_cmp);
        }
    }
    (groups, blockers, suppressions)
}

/// Group candidate blockers by envelope scope and finding key, descending by burden.
fn candidate_blocker_groups(candidate_report: &Report) -> (CandidateGroups, usize, usize) {
    let scopes = &candidate_report.implementation_scopes;
    let findings = &candidate_report.evidence.findings;
    let suppressions = findings
        .iter()
        .filter(|finding| finding.status == "ignored_match")
        .count();
    let mut groups: CandidateGroups = BTreeMap::new();
    let mut blockers = 0usize;
    for (index, finding) in findings.iter().enumerate() {
        if !finding.blocking {
            continue;
        }
        blockers += 1;
        let scope = EnvelopeScope {
            rule_id: finding.rule_id.clone(),
            implementations: finding_implementation_scope(finding, scopes),
        };
        groups
            .entry(scope)
            .or_default()
            .entry(finding_key(finding))
            .or_default()
            .push((index, finding_burden(finding)));
    }
    for by_key in groups.values_mut() {
        for entries in by_key.values_mut() {
            entries.sort_by(|(left_idx, left_burden), (right_idx, right_burden)| {
                right_burden
                    .total_cmp(left_burden)
                    .then_with(|| left_idx.cmp(right_idx))
            });
        }
    }
    (groups, blockers, suppressions)
}

#[derive(Default)]
struct KeyMatch {
    regressed: Vec<usize>,
    vacated: Vec<f64>,
    unmatched: Vec<(usize, f64)>,
}

/// Match candidates of one `(rule, path, symbol)` against their own reference
/// burdens first so a worsened symbol consumes its own allowance instead of
/// leaking a higher slot to unrelated or newly added findings.
fn match_same_key(refs: &[f64], cands: &[(usize, f64)]) -> KeyMatch {
    let mut available = refs.to_vec();
    let mut overflow = Vec::new();
    for &(index, burden) in cands {
        if let Some(pos) = available.iter().position(|&allowed| allowed >= burden) {
            available.remove(pos);
        } else {
            overflow.push((index, burden));
        }
    }
    let paired = overflow.len().min(available.len());
    let regressed = overflow[..paired].iter().map(|&(index, _)| index).collect();
    let unmatched = overflow[paired..].to_vec();
    let vacated = available[..available.len() - paired].to_vec();
    KeyMatch {
        regressed,
        vacated,
        unmatched,
    }
}

fn scope_regressed_indices(
    ref_by_key: Option<&ReferenceByKey>,
    cand_by_key: &CandidateByKey,
) -> Vec<usize> {
    let mut regressed = Vec::new();
    let mut vacated = Vec::new();
    let mut unmatched = Vec::new();
    for (key, cands) in cand_by_key {
        let refs = ref_by_key
            .and_then(|map| map.get(key))
            .map_or(&[][..], Vec::as_slice);
        let matched = match_same_key(refs, cands);
        regressed.extend(matched.regressed);
        vacated.extend(matched.vacated);
        unmatched.extend(matched.unmatched);
    }
    collect_disappeared_reference_slots(ref_by_key, cand_by_key, &mut vacated);
    vacated.sort_by(|left, right| right.total_cmp(left));
    unmatched.sort_by(|(left_idx, left_burden), (right_idx, right_burden)| {
        right_burden
            .total_cmp(left_burden)
            .then_with(|| left_idx.cmp(right_idx))
    });
    regressed.extend(envelope_regressed_indices(&vacated, &unmatched));
    regressed
}

fn collect_disappeared_reference_slots(
    ref_by_key: Option<&ReferenceByKey>,
    cand_by_key: &CandidateByKey,
    vacated: &mut Vec<f64>,
) {
    let Some(ref_map) = ref_by_key else {
        return;
    };
    for (key, refs) in ref_map {
        if !cand_by_key.contains_key(key) {
            vacated.extend_from_slice(refs);
        }
    }
}

/// Compare candidate against reference Debt Envelope and enforce default-on
/// anti-gaming guardrails (burndown lock, suppression growth, policy weakening).
pub(crate) fn apply_ratchet(
    reference_report: Option<&Report>,
    candidate_report: &mut Report,
    context: &RatchetContext<'_>,
) {
    if let Some(reference) = reference_report
        && reference.summary.error_count != 0
    {
        candidate_report.error(format!(
            "reference snapshot {} ({}) failed closed with {} error(s)",
            context.reference_ref, context.reference_commit, reference.summary.error_count
        ));
    }

    let (reference_groups, reference_blockers, reference_suppressions) =
        reference_blocker_groups(reference_report);
    let (candidate_groups, candidate_blockers, candidate_suppressions) =
        candidate_blocker_groups(candidate_report);

    let mut regressed = BTreeSet::new();
    for (scope, candidates) in &candidate_groups {
        for index in scope_regressed_indices(reference_groups.get(scope), candidates) {
            regressed.insert(index);
        }
    }

    for (index, finding) in candidate_report.evidence.findings.iter_mut().enumerate() {
        if finding.blocking && !regressed.contains(&index) {
            finding.blocking = false;
            finding.status = "legacy_within_envelope".into();
        }
    }
    let legacy_within_envelope = candidate_blockers.saturating_sub(regressed.len());
    let reference_review = reference_report.map_or(0, |report| report.summary.review_signals);
    let reference_comparable_review =
        reference_report.map_or(0, crate::burn_rate::comparable_review_count);
    let legacy_review_keys = legacy_review_keys(reference_report, candidate_report);
    let legacy_review = candidate_report
        .evidence
        .findings
        .iter()
        .filter(|finding| is_legacy_review(&legacy_review_keys, finding))
        .count();

    let new_suppressions = candidate_suppressions.saturating_sub(reference_suppressions);
    let policy_changed = context
        .reference_policy_sha256
        .is_some_and(|ref_sha| ref_sha != context.candidate_policy_sha256);
    let policy_weakened_rules =
        detect_policy_weakening(context.reference_policy, context.candidate_policy);

    let summary = RatchetSummary {
        reference_ref: context.reference_ref.to_string(),
        reference_commit: context.reference_commit.to_string(),
        reference_blockers,
        candidate_blockers,
        regressed_blockers: regressed.len(),
        legacy_within_envelope,
        reference_review,
        reference_comparable_review,
        legacy_review,
        legacy_review_keys,
        burndown_delta: candidate_blockers.cast_signed() - reference_blockers.cast_signed(),
        reference_suppressions,
        candidate_suppressions,
        new_suppressions,
        suppression_guardrail_triggered: new_suppressions > 0,
        policy_changed,
        policy_weakened_rules,
    };

    candidate_report.ratchet = Some(summary);
    candidate_report.finish();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy;
    use serde_json::json;

    #[test]
    fn two_pointer_dominance_allows_equal_or_better_and_blocks_worsened_or_extra() {
        assert_eq!(
            envelope_regressed_indices(&[150.0, 120.0], &[(0, 140.0), (1, 110.0)]),
            Vec::<usize>::new()
        );
        assert_eq!(
            envelope_regressed_indices(&[150.0, 120.0], &[(0, 160.0), (1, 140.0)]),
            vec![0]
        );
        assert_eq!(
            envelope_regressed_indices(&[150.0, 120.0], &[(0, 150.0), (1, 125.0)]),
            vec![1]
        );
        assert_eq!(
            envelope_regressed_indices(&[150.0], &[(0, 110.0), (1, 105.0)]),
            vec![1]
        );
        assert_eq!(envelope_regressed_indices(&[], &[(0, 101.0)]), vec![0]);
    }

    #[test]
    fn identity_first_matching_blocks_both_worsened_and_newly_added_findings() {
        let old_key = (
            "typescript.function_lines".into(),
            "src/existing.ts".into(),
            "existing".into(),
        );
        let new_key = (
            "typescript.function_lines".into(),
            "src/added.ts".into(),
            "added".into(),
        );
        let refs = BTreeMap::from([(old_key.clone(), vec![277.0])]);
        let cands = BTreeMap::from([(old_key, vec![(0, 278.0)]), (new_key, vec![(1, 137.0)])]);
        let mut regressed = scope_regressed_indices(Some(&refs), &cands);
        regressed.sort_unstable();
        assert_eq!(regressed, vec![0, 1]);
    }

    #[test]
    fn identity_first_matching_preserves_rename_allowance_and_same_key_multisets() {
        let renamed_old = (
            "rust.function_lines".into(),
            "src/old.rs".into(),
            "legacy".into(),
        );
        let renamed_new = (
            "rust.function_lines".into(),
            "src/new.rs".into(),
            "renamed".into(),
        );
        let anon_key = (
            "typescript.function_lines".into(),
            "src/a.ts".into(),
            "<anonymous>".into(),
        );
        let refs = BTreeMap::from([
            (renamed_old, vec![150.0]),
            (anon_key.clone(), vec![105.0, 140.0]),
        ]);
        let cands = BTreeMap::from([
            (renamed_new, vec![(0, 150.0)]),
            (anon_key, vec![(1, 145.0), (2, 105.0)]),
        ]);
        assert_eq!(scope_regressed_indices(Some(&refs), &cands), vec![1]);
    }

    #[test]
    #[expect(
        clippy::float_cmp,
        reason = "burdens built from small integers are exact in f64"
    )]
    fn value_burden_handles_scalars_objects_and_non_numeric_values() {
        assert_eq!(value_burden(&json!(113)), 113.0);
        assert_eq!(
            value_burden(&json!({"changes": 5, "responsibilities": 3})),
            8.0
        );
        assert_eq!(
            value_burden(&json!({"intersection": 40, "union": 44})),
            40.0
        );
        assert_eq!(value_burden(&json!({"flag": true})), 1.0);
        assert_eq!(value_burden(&json!("match")), 1.0);
    }

    #[test]
    fn policy_weakening_detects_mode_downgrade_and_looser_thresholds() {
        let registry = policy::registry("rust-v1").unwrap();
        let raw = include_str!("../../examples/quality-policy.json");
        let reference = policy::parse(raw, &registry).unwrap();
        let mut weakened = policy::parse(raw, &registry).unwrap();
        assert!(detect_policy_weakening(Some(&reference), &weakened).is_empty());
        assert!(detect_policy_weakening(None, &weakened).is_empty());

        weakened
            .rules
            .get_mut("rust.function_lines")
            .unwrap()
            .parameters
            .insert("maximum".into(), 200);
        weakened
            .rules
            .get_mut("rust.function_arguments")
            .unwrap()
            .mode = Mode::Report;

        let detected = detect_policy_weakening(Some(&reference), &weakened);
        assert_eq!(
            detected,
            vec!["rust.function_arguments", "rust.function_lines"]
        );
    }

    #[test]
    fn parameter_weakening_distinguishes_tighter_from_looser_bounds() {
        assert!(parameter_weakened("maximum", 100, 120));
        assert!(!parameter_weakened("maximum", 100, 100));
        assert!(!parameter_weakened("maximum", 100, 80));
        assert!(parameter_weakened("minimum_tokens", 20, 30));
        assert!(!parameter_weakened("minimum_tokens", 20, 15));
        assert!(!parameter_weakened("other", 10, 20));
    }

    #[test]
    fn apply_ratchet_sets_summary_and_comparable_reference_review() {
        let registry = policy::registry("rust-v1").unwrap();
        let raw = include_str!("../../examples/quality-policy.json");
        let parsed = policy::parse(raw, &registry).unwrap();
        let history = crate::core::model::History::default();
        let mut reference = Report::new(&registry, &parsed, "git_ref", &[], &history);
        let loc = crate::report::Location {
            path: "src/lib.rs".into(),
            line: 1,
            column: 1,
        };
        reference.finding(
            &parsed,
            "rust.function_crap",
            "f_crap",
            &loc,
            "crap",
            json!(12),
            ">",
            json!(10),
            true,
            json!({}),
        );
        reference.evidence.findings[0].blocking = false;
        reference.evidence.findings[0].status = "indicator".into();
        reference.summary.review_signals = 2;
        let mut candidate = Report::new(&registry, &parsed, "working_tree", &[], &history);
        let ctx = RatchetContext {
            reference_ref: "HEAD",
            reference_commit: "abc1234",
            reference_policy_sha256: Some("sha"),
            candidate_policy_sha256: "sha",
            reference_policy: Some(&parsed),
            candidate_policy: &parsed,
        };
        apply_ratchet(Some(&reference), &mut candidate, &ctx);
        let summary = candidate.ratchet.as_ref().unwrap();
        assert_eq!(summary.reference_review, 2);
        assert_eq!(summary.reference_comparable_review, 1);
    }
}
