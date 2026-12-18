use super::{
    EvictedHandle, HandleLookup, MAX_HANDLE_TOMBSTONES, MAX_SESSION_HANDLES, SgpSessionState,
};

fn evicted(symbol_id: &str) -> HandleLookup {
    HandleLookup::Evicted(Some(EvictedHandle {
        symbol_id: symbol_id.into(),
        selector: None,
    }))
}

#[test]
fn reused_handles_refresh_lru_order() {
    let mut session = SgpSessionState::with_capacity(2);
    assert_eq!(session.insert_handle("first"), "@s1");
    assert_eq!(session.insert_handle("second"), "@s2");
    assert_eq!(session.insert_handle("first"), "@s1");
    assert_eq!(session.insert_handle("third"), "@s3");
    assert_eq!(session.get_handle("@s2"), evicted("second"));
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Found("first".into())
    );
    assert_eq!(session.insert_handle("fourth"), "@s4");
    assert_eq!(session.get_handle("@s3"), evicted("third"));
    assert_eq!(session.insert_handle("second"), "@s5");
    assert_eq!(session.get_handle("@s2"), evicted("second"));
    for unknown in ["@s0", "@s6", "@sfoo", "first"] {
        assert_eq!(session.get_handle(unknown), HandleLookup::Unknown);
    }
}

#[test]
fn clear_forgets_the_active_ref_and_retires_handles() {
    let mut session = SgpSessionState::default();
    assert_eq!(session.active_ref(), None);
    session.set_active_ref("feature");
    assert_eq!(session.active_ref(), Some("feature"));
    assert_eq!(
        session.insert_handle_with_selector("first", Some("src/a.rs::first")),
        "@s1"
    );

    session.clear();
    assert_eq!(session.active_ref(), None);
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Evicted(Some(EvictedHandle {
            symbol_id: "first".into(),
            selector: Some("src/a.rs::first".into()),
        }))
    );
    assert_eq!(session.insert_handle("first"), "@s2");
}

#[test]
fn evicted_handles_name_their_symbol_and_selector() {
    let mut session = SgpSessionState::with_capacity(1);
    assert_eq!(
        session.insert_handle_with_selector("sym_emit_header", Some("src/emit.rs::emit_header")),
        "@s1"
    );
    assert_eq!(session.insert_handle("sym_other"), "@s2");
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Evicted(Some(EvictedHandle {
            symbol_id: "sym_emit_header".into(),
            selector: Some("src/emit.rs::emit_header".into()),
        }))
    );
}

#[test]
fn refreshing_a_handle_records_a_late_selector() {
    let mut session = SgpSessionState::with_capacity(1);
    assert_eq!(session.insert_handle("sym_a"), "@s1");
    assert_eq!(
        session.insert_handle_with_selector("sym_a", Some("src/a.rs::a")),
        "@s1"
    );
    assert_eq!(session.insert_handle("sym_b"), "@s2");
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Evicted(Some(EvictedHandle {
            symbol_id: "sym_a".into(),
            selector: Some("src/a.rs::a".into()),
        }))
    );
}

#[test]
fn default_capacity_retains_a_thousand_handles() {
    assert_eq!(MAX_SESSION_HANDLES, 1024);
    let mut session = SgpSessionState::default();
    for n in 0..MAX_SESSION_HANDLES {
        session.insert_handle(&format!("sym_{n}"));
    }
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Found("sym_0".into())
    );
    session.insert_handle("sym_overflow");
    // `@s1` was refreshed above, so `@s2` is now least recently used.
    assert_eq!(session.get_handle("@s2"), evicted("sym_1"));
    assert_eq!(
        session.get_handle("@s1"),
        HandleLookup::Found("sym_0".into())
    );
}

#[test]
fn tombstones_are_bounded_oldest_first() {
    let mut session = SgpSessionState::with_capacity(1);
    let total = MAX_HANDLE_TOMBSTONES + 3;
    for n in 0..total {
        session.insert_handle(&format!("sym_{n}"));
    }
    assert_eq!(session.tombstones.len(), MAX_HANDLE_TOMBSTONES);
    // `total - 1` handles were evicted, so the two oldest tombstones were dropped: still
    // `Evicted`, but nameless.
    assert_eq!(session.get_handle("@s1"), HandleLookup::Evicted(None));
    assert_eq!(session.get_handle("@s2"), HandleLookup::Evicted(None));
    assert_eq!(session.get_handle("@s3"), evicted("sym_2"));
    let newest = format!("@s{total}");
    assert_eq!(
        session.get_handle(&newest),
        HandleLookup::Found(format!("sym_{}", total - 1))
    );
}
