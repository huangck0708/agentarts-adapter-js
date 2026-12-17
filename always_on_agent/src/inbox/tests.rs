use super::EventKind;

#[test]
fn replies_and_mentions_resume_their_session() {
    let events = [
        EventKind::UserMessage {
            session_id: "chat".into(),
        },
        EventKind::Mention {
            session_id: "chat".into(),
        },
        EventKind::ApprovalReply {
            session_id: "chat".into(),
            call_id: "approval".into(),
        },
    ];
    for event in events {
        assert_eq!(event.session_id(), Some("chat"));
    }
}

#[test]
fn triggers_and_timers_start_new_sessions() {
    for event in [
        EventKind::Trigger,
        EventKind::ScheduleFire,
        EventKind::FollowUpFire,
    ] {
        assert_eq!(event.session_id(), None);
    }
}
