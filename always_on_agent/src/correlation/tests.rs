use super::Anchor;
use std::collections::HashSet;

#[test]
fn identical_anchor_ids_are_scoped_by_tenant_and_channel() {
    let anchor = |scope: &str, channel: &str| Anchor {
        scope: scope.into(),
        channel: channel.into(),
        anchor_id: "thread".into(),
    };
    let anchors = HashSet::from([
        anchor("alice", "im"),
        anchor("bob", "im"),
        anchor("alice", "web"),
        anchor("alice", "im"),
    ]);
    assert_eq!(anchors.len(), 3);
}
