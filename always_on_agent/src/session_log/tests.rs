use super::SessionKey;

#[test]
fn session_identity_includes_the_agent() {
    let key = |agent_id: &str| SessionKey {
        agent_id: agent_id.into(),
        session_id: "same-session".into(),
    };
    assert_ne!(key("agent-A"), key("agent-B"));
}
