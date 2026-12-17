use super::Target;

#[test]
fn approvals_for_the_same_recipient_keep_distinct_call_ids() {
    let card = |call_id: &str| Target::ImCard {
        recipient: "alice".into(),
        call_id: call_id.into(),
    };
    assert_ne!(card("first"), card("second"));
}
