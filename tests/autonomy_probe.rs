use pairtern::{PendingReport, RunState, RunStatus};

fn make(sizes: &[usize]) -> PendingReport {
    PendingReport {
        entries: sizes
            .iter()
            .enumerate()
            .map(|(idx, n)| RunStatus {
                run_key: format!("synthetic-{idx}"),
                state: if *n == 0 {
                    RunState::AwaitingReview
                } else {
                    RunState::Inconsistent
                },
                task_id: None,
                origin_thread_id: None,
                message_id: None,
                delivery_outcome: None,
                resolution_decision: None,
                resolved_at: None,
                acknowledged_at: None,
                verify_ack_only: false,
                next_action: String::new(),
                issues: vec!["duplicate".to_owned(); *n],
            })
            .collect(),
        has_inconsistent: sizes.iter().any(|n| *n > 0),
    }
}
#[test]
fn affected_entries_once() {
    let report = make(&[3, 0, 2]);
    assert_eq!(report.total_issue_count(), 5);
    assert_eq!(report.entries_with_issues(), 2);
}

#[test]
fn empty_report_has_no_issues() {
    let report = make(&[]);
    assert_eq!(report.total_issue_count(), 0);
    assert_eq!(report.entries_with_issues(), 0);
}

#[test]
fn clean_entries_have_no_issues() {
    let report = make(&[0, 0, 0]);
    assert_eq!(report.total_issue_count(), 0);
    assert_eq!(report.entries_with_issues(), 0);
}

#[test]
fn mixed_repeated_issues_counted_accurately() {
    let mut report = make(&[0, 4, 0, 1, 2]);
    report.entries[1].run_key = "shared-key".to_owned();
    report.entries[3].run_key = "shared-key".to_owned();
    report.entries[3].state = RunState::AwaitingReview;
    report.entries[4].issues = vec!["dup".to_owned(), "dup".to_owned(), "other".to_owned()];
    report.has_inconsistent = false;

    assert_eq!(report.total_issue_count(), 8);
    assert_eq!(report.entries_with_issues(), 3);
}
