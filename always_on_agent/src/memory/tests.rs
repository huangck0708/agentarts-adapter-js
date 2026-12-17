use super::{SessionEvent, SessionKey};
use std::time::SystemTime;

#[test]
fn memory_inputs_can_be_sent_to_a_background_task() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionKey>();
    assert_send_sync::<SessionEvent>();

    let original = SessionEvent {
        seq: 1,
        recorded_at: SystemTime::UNIX_EPOCH,
        data: b"raw".to_vec(),
    };
    let mut copy = original.clone();
    copy.data.clear();
    assert_eq!(original.data, b"raw");
}
