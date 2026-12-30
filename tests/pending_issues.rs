use pairtern::{PendingReport, RunState, RunStatus};

fn synthetic_entry(
    run_key: &str,
    state: RunState,
    verify_ack_only: bool,
    issues: &[&str],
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
        next_action: "synthetic next action".to_string(),
        issues: issues.iter().map(|issue| (*issue).to_string()).collect(),
    }
}

#[test]
fn empty_report_and_entries_without_issues_return_zero() {
    let empty_report = PendingReport {
        entries: Vec::new(),
        has_inconsistent: false,
    };
    assert_eq!(empty_report.total_issue_count(), 0);

    let flagged_empty_report = PendingReport {
        entries: Vec::new(),
        has_inconsistent: true,
    };
    assert_eq!(flagged_empty_report.total_issue_count(), 0);

    let clean_entries_report = PendingReport {
        entries: vec![
            synthetic_entry("run-clean-1", RunState::AwaitingReview, false, &[]),
            synthetic_entry("run-clean-2", RunState::AwaitingReview, true, &[]),
            synthetic_entry("run-clean-3", RunState::Inconsistent, false, &[]),
        ],
        has_inconsistent: true,
    };
    assert_eq!(clean_entries_report.total_issue_count(), 0);
}

#[test]
fn mixed_entries_sum_all_issues_regardless_of_state_or_flags() {
    let entries = vec![
        synthetic_entry("run-01", RunState::AwaitingReview, false, &[]),
        synthetic_entry(
            "run-02",
            RunState::Inconsistent,
            false,
            &["run.json: bad version", "delivery.json: missing"],
        ),
        synthetic_entry(
            "run-03",
            RunState::AwaitingReview,
            true,
            &["synthetic warning on non-inconsistent state"],
        ),
        synthetic_entry(
            "run-04",
            RunState::Inconsistent,
            true,
            &[
                "claim.json: mismatch",
                "resolution.json: out of order",
                "ack.json: corrupt",
            ],
        ),
    ];

    let report_flagged = PendingReport {
        entries: entries.clone(),
        has_inconsistent: true,
    };
    let report_unflagged = PendingReport {
        entries,
        has_inconsistent: false,
    };

    assert_eq!(report_flagged.total_issue_count(), 6);
    assert_eq!(report_unflagged.total_issue_count(), 6);
}

#[test]
fn duplicate_issue_messages_are_counted_separately() {
    let report = PendingReport {
        entries: vec![
            synthetic_entry(
                "run-dup-1",
                RunState::Inconsistent,
                false,
                &["run.json: bad version", "run.json: bad version"],
            ),
            synthetic_entry(
                "run-dup-2",
                RunState::Inconsistent,
                true,
                &["run.json: bad version", "delivery.json: mismatch"],
            ),
            synthetic_entry(
                "run-dup-3",
                RunState::AwaitingReview,
                true,
                &["delivery.json: mismatch"],
            ),
        ],
        has_inconsistent: true,
    };

    assert_eq!(report.total_issue_count(), 5);
}
