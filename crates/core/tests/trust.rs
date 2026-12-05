//! Who may sync with this device. Holding the journal secret (a QR code anyone might photograph) only gets a peer to the door:
//! the first time an endpoint id shows up it is a *knock*, recorded and answered with nothing, until the owner taps accept on
//! this device. Removing a peer makes it a stranger again, so its next sync is a fresh knock.

use memorious_core::node::Node;
use memorious_core::trust::knock_code;
use memorious_core::Journal;
use tempfile::tempdir;

fn strict(path: &std::path::Path) -> Journal {
    let j = Journal::init(path, "pw").unwrap();
    j.set_require_approval(true).unwrap(); // the test build leaves the door open otherwise (feature `open-door`)
    j
}

fn strict_with(path: &std::path::Path, secret: [u8; 32]) -> Journal {
    let j = Journal::init_with_secret(path, secret, "pw").unwrap();
    j.set_require_approval(true).unwrap();
    j
}

#[test]
fn a_knock_code_is_short_stable_and_differs_per_endpoint() {
    let a = knock_code("a".repeat(64).as_str());
    assert_eq!(a, knock_code(&"a".repeat(64)));
    assert_ne!(a, knock_code(&"b".repeat(64)));
    assert_eq!(a.len(), 9, "XXXX-XXXX");
    assert_eq!(a.as_bytes()[4], b'-');
}

#[test]
fn a_stranger_is_not_allowed_until_accepted_and_a_removed_peer_is_a_stranger_again() {
    let d = tempdir().unwrap();
    let j = strict(&d.path().join("j"));
    assert!(!j.is_peer_allowed("peer-1").unwrap());
    j.record_knock("peer-1", Some("old ipad"), 1_000).unwrap();
    let k = j.knocks(2_000).unwrap();
    assert_eq!(k.len(), 1);
    assert_eq!((k[0].endpoint_id.as_str(), k[0].device.as_deref(), k[0].code.as_str()), ("peer-1", Some("old ipad"), knock_code("peer-1").as_str()));

    j.allow_peer("peer-1").unwrap();
    assert!(j.is_peer_allowed("peer-1").unwrap());
    assert!(j.knocks(2_000).unwrap().is_empty(), "accepting answers the knock");

    // it was a known peer with all its bookkeeping; removing forgets all of it
    j.record_sync_contact("peer-1", 5_000, Some("dev-x"), "ticket").unwrap();
    j.set_peer_required("peer-1", false).unwrap();
    j.remove_peer("peer-1").unwrap();
    assert!(!j.is_peer_allowed("peer-1").unwrap());
    assert!(j.store.meta_scan("peer_").unwrap().iter().all(|(k, _)| !k.ends_with("peer-1")), "no trace of the peer is left");
}

#[test]
fn knocks_expire_when_not_refreshed_repeat_knocks_collapse_and_the_list_is_capped() {
    let d = tempdir().unwrap();
    let j = strict(&d.path().join("j"));
    j.record_knock("p", None, 0).unwrap();
    j.record_knock("p", Some("name"), 500).unwrap();
    let k = j.knocks(600).unwrap();
    assert_eq!((k.len(), k[0].first_ms, k[0].last_ms, k[0].device.as_deref()), (1, 0, 500, Some("name")));
    assert!(j.knocks(500 + memorious_core::trust::KNOCK_TTL_MS + 1).unwrap().is_empty(), "a knock nobody refreshes is forgotten");
    for i in 0..40 {
        j.record_knock(&format!("spam-{i}"), None, 10_000 + i).unwrap();
    }
    assert_eq!(j.knocks(11_000).unwrap().len(), 20, "a flood cannot grow the list without bound");
    j.reject_knock("spam-39").unwrap();
    assert!(!j.knocks(11_000).unwrap().iter().any(|k| k.endpoint_id == "spam-39"));
}

#[test]
fn peers_known_before_this_feature_are_let_in_once() {
    let d = tempdir().unwrap();
    let j = strict(&d.path().join("j"));
    j.record_sync_contact("old-peer", 1, None, "ticket").unwrap();
    assert!(!j.is_peer_allowed("old-peer").unwrap());
    j.grandfather_known_peers().unwrap();
    assert!(j.is_peer_allowed("old-peer").unwrap());
    j.remove_peer("old-peer").unwrap();
    j.record_sync_contact("old-peer", 2, None, "ticket").unwrap();
    j.grandfather_known_peers().unwrap();
    assert!(!j.is_peer_allowed("old-peer").unwrap(), "it ran once: a removed peer is not let back in");
}

#[tokio::test]
async fn a_peer_with_the_secret_gets_nothing_until_the_owner_accepts_and_removal_resets_it() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    ja.capture_text("from the door keeper").unwrap();
    ja.set_require_approval(true).unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    let a = Node::spawn(ja).await.unwrap();
    let b = Node::spawn(jb).await.unwrap();

    // B knocks: refused, and told why; A learns B's id and code
    let err = b.sync_events_with(&a.addr()).await.unwrap_err();
    assert!(format!("{err:#}").contains("waiting for approval"), "{err:#}");
    assert_eq!(b.journal().list().unwrap().len(), 0, "nothing came back through the door");
    let knocks = a.journal().knocks(memorious_core::store::now_ms()).unwrap();
    assert_eq!(knocks.len(), 1);
    assert_eq!(knocks[0].endpoint_id, b.endpoint_id().to_string());
    assert_eq!(knocks[0].code, knock_code(&b.endpoint_id().to_string()));

    // A taps accept
    a.journal().allow_peer(&knocks[0].endpoint_id).unwrap();
    b.sync_events_with(&a.addr()).await.unwrap();
    assert_eq!(b.journal().list().unwrap().len(), 1);

    // A removes B: the next sync is a fresh knock, with nothing sent
    a.journal().remove_peer(&b.endpoint_id().to_string()).unwrap();
    a.journal().capture_text("after the removal").unwrap();
    let err = b.sync_events_with(&a.addr()).await.unwrap_err();
    assert!(format!("{err:#}").contains("waiting for approval"), "{err:#}");
    assert_eq!(b.journal().list().unwrap().len(), 1, "the new entry did not leak");
    assert_eq!(a.journal().knocks(memorious_core::store::now_ms()).unwrap().len(), 1);
    a.shutdown().await;
    b.shutdown().await;
}

/// The ask-to-join state is process-wide, so tests that drive it must not overlap.
static ASKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn asking_twice_pings_once_and_leaves_one_knock() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let a = std::sync::Arc::new(Node::spawn(strict(&dir.path().join("a"))).await.unwrap());
    let ticket = memorious_core::node::JournalTicket::decode(&a.ticket().unwrap()).unwrap();
    let addr = ticket.addr().unwrap();
    let b = std::sync::Arc::new(Node::spawn(Journal::init_with_secret(&dir.path().join("b"), ticket.secret, "pw").unwrap()).await.unwrap());

    let first = { let (b, addr) = (b.clone(), addr.clone()); tokio::spawn(async move { b.ask_to_join(&addr).await }) };
    // wait until the first request has been noticed by the other side
    while memorious_core::node::join_progress().map_or(true, |p| p.state != memorious_core::node::AskState::Knocking) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let second = b.ask_to_join(&addr).await;
    assert!(second.unwrap_err().downcast_ref::<memorious_core::node::AlreadyAsking>().is_some(), "a second ask does not start a second loop");
    assert_eq!(a.journal().knocks(memorious_core::store::now_ms()).unwrap().len(), 1, "one endpoint, one knock");

    let k = a.journal().knocks(memorious_core::store::now_ms()).unwrap()[0].clone();
    a.accept_knock(&k.endpoint_id).unwrap();
    first.await.unwrap().unwrap();
    assert!(memorious_core::node::join_progress().is_none());
}

#[tokio::test]
async fn a_joining_device_waits_showing_its_code_until_the_owner_accepts() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();

    // the owner taps accept a little after the knock shows up, once the code is on the joiner's screen
    let owner = a.clone();
    let tapper = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let (Some(p), Some(k)) = (memorious_core::node::join_progress(), owner.journal().knocks(memorious_core::store::now_ms()).unwrap().first().cloned()) {
                assert_eq!(p.code, k.code, "the joiner shows the code the approver sees");
                owner.accept_knock(&k.endpoint_id).unwrap();
                return;
            }
        }
    });
    let (b, _) = Node::pair_from_ticket(&dir.path().join("b"), &ticket, "pw").await.unwrap();
    tapper.await.unwrap();
    assert_eq!(b.journal().list().unwrap().len(), 1);
    assert!(memorious_core::node::join_progress().is_none(), "nothing is pending any more");
    b.shutdown().await;
}

#[tokio::test]
async fn a_wrong_master_password_is_asked_for_again_before_any_knock_and_one_knock_in_total() {
    use memorious_core::node::{join_progress, provide_passcode, AskState};
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();
    let b_root = dir.path().join("b");

    // the owner accepts the one knock; then, once the joiner says it needs the passcode, a person types the right one
    let owner = a.clone();
    let person = tokio::spawn(async move {
        let (mut accepted, mut provided) = (false, false);
        let mut knocks_seen = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let ks = owner.journal().knocks(memorious_core::store::now_ms()).unwrap();
            knocks_seen = knocks_seen.max(ks.len());
            if let (false, Some(k)) = (accepted, ks.first()) {
                owner.accept_knock(&k.endpoint_id).unwrap();
                accepted = true;
            }
            if let (false, Some(p)) = (provided, join_progress()) {
                if p.state == AskState::NeedsPasscode {
                    assert!(p.wrong_passcode, "a typed password that failed is reported as wrong");
                    provide_passcode("pw".into());
                    provided = true;
                }
            }
            if provided && accepted {
                return knocks_seen;
            }
        }
    });
    let (b, _, used) = Node::pair_from_ticket_prompting(&b_root, &ticket, "not-the-password", true).await.unwrap();
    let knocks_seen = person.await.unwrap();
    assert_eq!(used, "pw");
    assert_eq!(knocks_seen, 1, "one knock in total, however many passwords were tried");
    assert!(a.journal().knocks(memorious_core::store::now_ms()).unwrap().is_empty());
    assert_eq!(b.journal().list().unwrap().len(), 1);
    assert!(!memorious_core::node::join_identity_path(&b_root).exists(), "the journal owns the key now");
    assert!(join_progress().is_none());
    b.shutdown().await;
}

#[tokio::test]
async fn a_join_without_a_password_asks_for_it_and_every_try_is_the_same_device() {
    use memorious_core::node::{join_progress, provide_passcode, AskState};
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();
    let b_root = dir.path().join("b");
    let kept_device = {
        let mut n = b_root.as_os_str().to_owned();
        n.push(".join-device");
        std::path::PathBuf::from(n)
    };

    // the owner accepts; the person is asked for the password (none tried yet), types a wrong one, is told so, then the right one
    let owner = a.clone();
    let kept = kept_device.clone();
    let person = tokio::spawn(async move {
        let (mut accepted, mut typed_wrong, mut typed_right) = (false, false, false);
        let mut device_at_first_ask = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let ks = owner.journal().knocks(memorious_core::store::now_ms()).unwrap();
            if let (false, Some(k)) = (accepted, ks.first()) {
                owner.accept_knock(&k.endpoint_id).unwrap();
                accepted = true;
            }
            if let (false, Some(p)) = (typed_right, join_progress()) {
                if p.state == AskState::NeedsPasscode && !typed_wrong && !p.wrong_passcode {
                    device_at_first_ask = Some(std::fs::read_to_string(&kept).unwrap());
                    provide_passcode("not-the-password".into());
                    typed_wrong = true;
                } else if p.state == AskState::NeedsPasscode && typed_wrong && p.wrong_passcode {
                    assert_eq!(std::fs::read_to_string(&kept).unwrap(), device_at_first_ask.clone().unwrap(), "same device on every try");
                    provide_passcode("pw".into());
                    typed_right = true;
                }
            }
            if typed_right && accepted {
                return device_at_first_ask.unwrap();
            }
        }
    });
    // no password typed yet: an empty-minded placeholder, "not a guess"
    let (b, _, used) = Node::pair_from_ticket_prompting(&b_root, &ticket, "placeholder-never-typed", false).await.unwrap();
    let device = person.await.unwrap();
    assert_eq!(used, "pw");
    assert_eq!(b.journal().device_id(), device.trim(), "the journal that results is the device every try presented");
    assert!(!kept_device.exists(), "kept only while the join is going on");
    assert_eq!(b.journal().list().unwrap().len(), 1);
    b.shutdown().await;
}

/// The owner accepts the one knock; if `type_after_ask` is given, a person types it when asked for the password (and the owner's
/// password is changed to `change_to` first, if given, at that moment).
async fn run_join(
    a: std::sync::Arc<Node>,
    b_root: std::path::PathBuf,
    ticket: String,
    first_password: &str,
    first_is_a_guess: bool,
    when_asked: Option<(Option<&'static str>, &'static str)>,
) -> anyhow::Result<(Node, String)> {
    use memorious_core::node::{join_progress, provide_passcode, AskState};
    let owner = a.clone();
    // The door is derived from the master password, so a wrong or missing one is refused *before* the knock: the person types the
    // password first, and only then does a knock appear for the owner to accept.
    let person = tokio::spawn(async move {
        let (mut accepted, mut provided) = (false, when_asked.is_none());
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let ks = owner.journal().knocks(memorious_core::store::now_ms()).unwrap();
            if let (false, Some(k)) = (accepted, ks.first()) {
                owner.accept_knock(&k.endpoint_id).unwrap();
                accepted = true;
            }
            if let (false, Some((change_to, typed)), Some(p)) = (provided, when_asked, join_progress()) {
                if p.state == AskState::NeedsPasscode {
                    if let Some(new) = change_to {
                        owner.journal().rotate_master_password(new).unwrap(); // the owner changes it while the joiner is being asked
                    }
                    provide_passcode(typed.into());
                    provided = true;
                }
            }
            if provided && accepted {
                return;
            }
        }
    });
    let r = Node::pair_from_ticket_prompting(&b_root, &ticket, first_password, first_is_a_guess).await;
    let _ = person.await;
    r.map(|(n, _, used)| (n, used))
}

#[tokio::test]
async fn a_journal_whose_password_was_changed_is_joined_with_the_new_password() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    ja.rotate_master_password("changed-later").unwrap(); // the owner changes it before anyone joins
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();
    let (b, used) = run_join(a.clone(), dir.path().join("b"), ticket, "changed-later", true, None).await.expect("the new password joins");
    assert_eq!(used, "changed-later");
    assert_eq!(b.journal().list().unwrap().len(), 1);
    b.shutdown().await;
}

#[tokio::test]
async fn the_old_password_no_longer_joins_after_a_change_and_the_new_one_does() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    ja.rotate_master_password("changed-later").unwrap();
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();
    // typed the old one first; asked again; types the new one
    let (b, used) = run_join(a.clone(), dir.path().join("b"), ticket, "pw", true, Some((None, "changed-later"))).await.expect("then the new one joins");
    assert_eq!(used, "changed-later");
    b.shutdown().await;
}

#[tokio::test]
async fn a_password_changed_while_a_join_is_waiting_for_it_is_the_one_that_works() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    ja.capture_text("hello").unwrap();
    let a = std::sync::Arc::new(Node::spawn(ja).await.unwrap());
    let ticket = a.ticket().unwrap();
    // the joiner is accepted and asked for the password (placeholder, none typed); meanwhile the owner changes the password; the
    // person types the changed one
    let (b, used) = run_join(a.clone(), dir.path().join("b"), ticket, "never-typed", false, Some((Some("changed-while-waiting"), "changed-while-waiting")))
        .await
        .expect("the changed password works");
    assert_eq!(used, "changed-while-waiting");
    b.shutdown().await;
}

#[tokio::test]
async fn a_second_join_is_refused_before_it_touches_the_first_ones_journal() {
    let _one_at_a_time = ASKING.lock().await;
    let dir = tempdir().unwrap();
    let a = Node::spawn(strict(&dir.path().join("a"))).await.unwrap();
    let ticket = a.ticket().unwrap();
    let b_root = dir.path().join("b");
    let first = { let (r, t) = (b_root.clone(), ticket.clone()); tokio::spawn(async move { Node::pair_from_ticket(&r, &t, "pw").await }) };
    while join_progress_none() { tokio::time::sleep(std::time::Duration::from_millis(50)).await; }
    let second = Node::pair_from_ticket(&b_root, &ticket, "pw").await;
    assert!(second.err().unwrap().downcast_ref::<memorious_core::node::AlreadyAsking>().is_some());
    memorious_core::node::cancel_ask();
    let _ = first.await.unwrap();
}

fn join_progress_none() -> bool { memorious_core::node::join_progress().is_none() }

#[tokio::test]
async fn an_accept_or_a_removal_made_at_one_door_holds_at_all_of_them() {
    let dir = tempdir().unwrap();
    let ja = strict(&dir.path().join("a"));
    let secret = ja.secret();
    let a = Node::spawn(ja).await.unwrap();
    let b = Node::spawn(strict_with(&dir.path().join("b"), secret)).await.unwrap();
    let c = Node::spawn(strict_with(&dir.path().join("c"), secret)).await.unwrap();
    let (b_id, c_id) = (b.endpoint().id().to_string(), c.endpoint().id().to_string());

    // B and C each knock at A's door (a knock stays at that door: it is not in the log) and A's owner taps accept
    for n in [&b, &c] {
        let err = n.sync_events_with(&a.addr()).await.err().expect("a stranger knocks first");
        assert!(err.downcast_ref::<memorious_core::node::Knocking>().is_some());
    }
    assert!(a.journal().infra_events("peer_knock").unwrap().is_empty(), "knocks are not logged");
    for k in a.journal().knocks(memorious_core::store::now_ms()).unwrap() {
        a.accept_knock(&k.endpoint_id).unwrap();
    }
    for _ in 0..2 {
        b.sync_events_with(&a.addr()).await.unwrap();
        c.sync_events_with(&a.addr()).await.unwrap();
    }
    // the decisions travelled: C's log says B was accepted, though C's owner never tapped anything
    use memorious_core::membership::Decision;
    assert!(matches!(c.journal().log_decision(&b_id).unwrap(), Some(Decision::Accepted { .. })));
    assert!(matches!(b.journal().log_decision(&c_id).unwrap(), Some(Decision::Accepted { .. })));

    // so B can sync with C, which it has never met, without a knock; it is listed for the loops to dial
    assert!(b.peers().await.unwrap().iter().any(|p| p.endpoint_id == c_id && p.state == "pending"));
    b.sync_events_with(&c.addr()).await.expect("accepted network-wide: no knock");
    assert!(c.journal().knocks(memorious_core::store::now_ms()).unwrap().is_empty());

    // C removes B. C turns it away at once, and once A hears of it, A does too — whichever door B tries
    c.remove_peer(&b_id).unwrap();
    let err = b.sync_events_with(&c.addr()).await.err().expect("removed here");
    assert!(err.downcast_ref::<memorious_core::node::Knocking>().is_some());
    a.sync_events_with(&c.addr()).await.expect("A is still accepted at C");
    assert!(matches!(a.journal().log_decision(&b_id).unwrap(), Some(Decision::Removed { .. })));
    let err = b.sync_events_with(&a.addr()).await.err().expect("removed at A too");
    assert!(err.downcast_ref::<memorious_core::node::Knocking>().is_some());
    assert!(!c.peers().await.unwrap().iter().any(|p| p.endpoint_id == b_id), "and C does not dial it");

    // accepting it again, at any door, brings it back everywhere
    a.accept_knock(&b_id).unwrap();
    c.sync_events_with(&a.addr()).await.unwrap();
    assert!(matches!(c.journal().log_decision(&b_id).unwrap(), Some(Decision::Accepted { .. })));
    b.sync_events_with(&c.addr()).await.expect("accepted again");

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}
