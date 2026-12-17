use super::invocations::RunOutcome;

#[test]
fn a_silent_run_is_distinct_from_an_empty_reply() {
    let silent = RunOutcome::Silent {
        session_id: "chat".into(),
    };
    let reply = RunOutcome::Final {
        session_id: "chat".into(),
        output: vec![],
    };
    assert_ne!(silent, reply);
}
