use super::{Anchor, Receipt};

#[test]
fn copying_a_receipt_preserves_the_reply_anchor() {
    let receipt = Receipt {
        remote_id: "message".into(),
        anchor: Some(Anchor {
            scope: "tenant".into(),
            channel: "im".into(),
            anchor_id: "thread".into(),
        }),
    };
    let copy = receipt.clone();
    assert_eq!(copy.remote_id, receipt.remote_id);
    assert_eq!(copy.anchor, receipt.anchor);
}
