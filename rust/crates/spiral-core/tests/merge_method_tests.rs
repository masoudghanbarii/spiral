//! The merge-method policy (issue #5027), one test per pitfall it covers.

use serde_json::{json, Value};
use spiral_core::merge_method::{resolve, MergeMethod};
use MergeMethod::{Merge, Rebase, Squash};

fn allows(methods: &[&str]) -> Value {
    json!({"type": "pull_request", "parameters": {"allowed_merge_methods": methods}})
}

fn sent(wanted: &[MergeMethod], rules: &[Value]) -> Result<MergeMethod, String> {
    resolve(wanted, Some(rules), None).map(|decided| decided.method)
}

#[test]
fn unset_is_the_squash_merge_whatever_the_rules_say() {
    let rules = [allows(&["merge"])];
    assert_eq!(sent(&[], &rules), Ok(Squash));
}

#[test]
fn the_preference_wins_only_where_the_branch_permits_it() {
    assert_eq!(sent(&[Rebase, Merge], &[]), Ok(Rebase));
    assert_eq!(sent(&[Rebase, Merge], &[allows(&["merge"])]), Ok(Merge));
    let linear = [json!({"type": "required_linear_history"})];
    assert_eq!(sent(&[Merge, Squash], &linear), Ok(Squash));
}

#[test]
fn every_rule_must_permit_the_method_and_none_permitted_is_a_refusal() {
    let rules = [allows(&["squash", "merge"]), allows(&["merge", "rebase"])];
    assert_eq!(sent(&[Squash, Merge], &rules), Ok(Merge));
    assert_eq!(
        sent(&[Squash], &rules),
        Err("no configured merge method is permitted; the branch permits merge".into())
    );
}

#[test]
fn repository_switches_narrow_and_never_authorize() {
    let repository = json!({"allow_squash_merge": false, "allow_merge_commit": true});
    let rules = [allows(&["squash", "rebase"])];
    let decided = resolve(&[Squash, Merge, Rebase], Some(&rules), Some(&repository));
    assert_eq!(decided.map(|d| d.method), Ok(Rebase));
}

#[test]
fn an_unread_rule_set_sends_squash_only_when_it_is_configured() {
    let decided = resolve(&[Rebase, Squash], None, None);
    assert_eq!(decided.map(|d| d.method), Ok(Squash));
    assert_eq!(
        resolve(&[Rebase, Merge], None, None),
        Err("branch rules unreadable and squash is not configured".into())
    );
    assert_eq!(resolve(&[], None, None).map(|d| d.method), Ok(Squash));
}
