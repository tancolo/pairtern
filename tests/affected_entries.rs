use pairtern::{PendingReport, RunState, RunStatus};

fn synthetic_entry(
    run_key: &str,
    state: RunState,
    verify_ack_only: bool,
    issues: Vec<&str>,
) -> RunStatus {
    RunStatus {
        run_key: run_key.to_string(),
        state,
        task_id: None,
        origin_thread_id: None,
        message_id: None,
        delivery_outcome: None,
        resolution_decision: None,
        resolved_at: None,
        acknowledged_at: None,
        verify_ack_only,
        next_action: String::new(),
        issues: issues.into_iter().map(String::from).collect(),
    }
}

#[test]
fn entries_with_issues_handles_empty_and_clean_reports() {
    let empty_clean = PendingReport {
        entries: Vec::new(),
        has_inconsistent: false,
    };
    assert_eq!(empty_clean.entries_with_issues(), 0);
    assert_eq!(empty_clean.total_issue_count(), 0);

    let empty_flagged = PendingReport {
        entries: Vec::new(),
        has_inconsistent: true,
    };
    assert_eq!(empty_flagged.entries_with_issues(), 0);
    assert_eq!(empty_flagged.total_issue_count(), 0);

    let clean_entries = PendingReport {
        entries: vec![
            synthetic_entry("run-1", RunState::AwaitingReview, false, vec![]),
            synthetic_entry("run-2", RunState::AwaitingReview, true, vec![]),
            synthetic_entry("run-3", RunState::Inconsistent, false, vec![]),
        ],
        has_inconsistent: true,
    };
    assert_eq!(clean_entries.entries_with_issues(), 0);
    assert_eq!(clean_entries.total_issue_count(), 0);
}

#[test]
fn entries_with_issues_counts_mixed_multiple_and_duplicate_issues_once_per_entry() {
    let report = PendingReport {
        entries: vec![
            synthetic_entry("run-clean", RunState::AwaitingReview, false, vec![]),
            synthetic_entry(
                "run-multi",
                RunState::Inconsistent,
                false,
                vec!["run.json: invalid", "claim.json: mismatch"],
            ),
            synthetic_entry(
                "run-dup",
                RunState::Inconsistent,
                false,
                vec!["missing required run.json", "missing required run.json"],
            ),
            synthetic_entry(
                "run-flagged",
                RunState::AwaitingReview,
                true,
                vec!["unexpected warning"],
            ),
        ],
        has_inconsistent: true,
    };

    assert_eq!(report.entries_with_issues(), 3);
    assert_eq!(report.total_issue_count(), 5);
}

#[test]
fn entries_with_issues_ignores_flags_state_and_repeated_run_keys() {
    let report = PendingReport {
        entries: vec![
            synthetic_entry(
                "run-same",
                RunState::AwaitingReview,
                false,
                vec!["duplicate issue", "duplicate issue"],
            ),
            synthetic_entry(
                "run-same",
                RunState::Inconsistent,
                true,
                vec!["duplicate issue"],
            ),
            synthetic_entry("run-same", RunState::Inconsistent, false, vec![]),
        ],
        has_inconsistent: false,
    };

    assert_eq!(report.entries_with_issues(), 2);
    assert_eq!(report.entries_with_issues(), 2);
    assert_eq!(report.total_issue_count(), 3);
}
