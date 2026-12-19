//! The session as the app wires it, against the receiver's real downloads
//! listener and the Go mock SFTPGo (see `go_services`): the shared client,
//! the Library following the sign-in, and a kept sign-in in a store in
//! memory, never the computer's own.

use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dla_keyring::MemoryPasswordStore;
use dla_sign_in::SignInReceiver;
use sha2::{Digest, Sha256};

use super::*;
use crate::{
    go_services::{GoServices, PASSWORD},
    library::{DownloadState, Library, LibraryView, RequestedFile},
};

const SIZE: usize = 256 << 10;

/// One app run: its session and Library on one client, wired as `lib.rs`
/// wires them.
struct App {
    session: Arc<Session>,
    library: Arc<Library>,
}

impl App {
    fn start(go: &GoServices, keeper: &Arc<MemoryPasswordStore>, data: &Path) -> Self {
        Self::with_notifier(go, keeper, data, Arc::new(|_| {}))
    }

    fn with_notifier(
        go: &GoServices,
        keeper: &Arc<MemoryPasswordStore>,
        data: &Path,
        notify: crate::library::LibraryNotifier,
    ) -> Self {
        Self::wired(go.endpoint(), keeper, data, notify, Arc::new(|_| {}))
    }

    /// `endpoint` is the downloads listener's, or a pass-through's in front
    /// of it.
    fn wired(
        endpoint: Endpoint,
        keeper: &Arc<MemoryPasswordStore>,
        data: &Path,
        notify: crate::library::LibraryNotifier,
        session_notify: Notifier,
    ) -> Self {
        let client = Arc::new(ArchiveClient::signed_out(&endpoint).unwrap());
        let session = Arc::new(Session::new(
            endpoint,
            Arc::clone(&client),
            Arc::clone(keeper) as Arc<dyn RememberedSignInStore>,
            LocalStore::new(None),
            Arc::new(|| true),
            session_notify,
        ));
        let mut library = Library::new(Arc::clone(&client), Some(data.to_owned()), notify);
        library.set_chunk_size(16 << 10);
        let library = Arc::new(library);
        let follower = Arc::clone(&library);
        session.stay_signed_in(move || {
            if client.signed_in_as().is_some() {
                follower.sign_in();
            } else {
                follower.sign_out();
            }
        });
        Self { session, library }
    }

    /// Signs in as the member does, through the `sign_in` command's steps.
    fn sign_in(&self, stay_signed_in: bool) -> SessionView {
        let view = self.session.sign_in(
            "demo-a".into(),
            Zeroizing::new(PASSWORD.into()),
            stay_signed_in,
        );
        if view.account.is_some() {
            self.library.sign_in();
        }
        view
    }
}

/// What the window was told: the account and the notice.
type Seen = (Option<String>, Option<NoticeCode>);

fn wait<T>(what: &str, mut done: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(value) = done() {
            return value;
        }
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// A month with one work, and its manifest.
fn archive() -> (tempfile::TempDir, Vec<u8>) {
    let archive = tempfile::tempdir().unwrap();
    let month = archive.path().join("2026-11");
    fs::create_dir_all(&month).unwrap();
    let data: Vec<u8> = (0..SIZE).map(|at| (at % 251) as u8).collect();
    fs::write(month.join("RJ01000003.zip"), &data).unwrap();
    let manifest = serde_json::json!({ "files": { "RJ01000003.zip": {
        "work_id": "RJ01000003",
        "title": "RJ01000003",
        "size": SIZE,
        "hashes": { "sha256": hex::encode(Sha256::digest(&data)) },
    }}});
    fs::write(month.join("_manifest.json"), manifest.to_string()).unwrap();
    (archive, data)
}

fn the_work() -> Vec<RequestedFile> {
    vec![RequestedFile {
        path: "/dlsite/2026-11/RJ01000003.zip".into(),
        size: SIZE as u64,
    }]
}

#[test]
fn a_kept_sign_in_signs_the_next_start_in_without_the_form() {
    let (archive, _) = archive();
    let Some(go) = GoServices::start(Some(archive.path()), None) else {
        return;
    };
    let keeper = Arc::new(MemoryPasswordStore::default());
    let data = tempfile::tempdir().unwrap();
    let first = App::start(&go, &keeper, data.path());
    wait("the store", || {
        first.session.view().can_stay_signed_in.then_some(())
    });
    let view = first.sign_in(true);
    assert_eq!(view.account.as_deref(), Some("demo-a"));
    let until = view.signed_in_until.expect("kept for two weeks");
    assert!(view.can_sign_out_everywhere);
    assert_eq!(view.starting, None);
    assert_eq!(
        first.session.account_email().unwrap_err().code,
        "password_required"
    );
    drop(first);

    let next = App::start(&go, &keeper, data.path());
    let view = wait("the kept sign-in", || {
        let view = next.session.view();
        view.account.is_some().then_some(view)
    });
    assert_eq!(view.signed_in_until, Some(until));
    assert_eq!(view.notice, None);
    wait("the catalog", || {
        let library = next.library.view();
        (library.files == 1 && library.refreshing.is_none()).then_some(())
    });

    let view = next.session.sign_out();
    assert_eq!(view.account, None);
    assert_eq!(view.notice, None);
    let after = App::start(&go, &keeper, data.path());
    let view = wait("an empty store", || {
        let view = after.session.view();
        (view.starting.is_none() && view.can_stay_signed_in).then_some(view)
    });
    assert_eq!(view.account, None);
}

#[test]
fn a_download_whose_session_ends_waits_for_the_next_sign_in_and_finishes() {
    let (archive, data) = archive();
    let Some(go) = GoServices::start(Some(archive.path()), None) else {
        return;
    };
    let keeper = Arc::new(MemoryPasswordStore::default());
    let folder = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    // Ends every session of the account on another device once the download
    // has its first part.
    let ender = go.client("demo-a");
    let ended = Arc::new(AtomicBool::new(false));
    let received = Arc::new(Mutex::new(0));
    let notify = {
        let ended = Arc::clone(&ended);
        let received = Arc::clone(&received);
        Arc::new(move |view: &LibraryView| {
            let Some(download) = view.downloads.first() else {
                return;
            };
            if download.state == DownloadState::Running
                && download.received > 0
                && !ended.swap(true, Ordering::SeqCst)
            {
                *received.lock().unwrap() = download.received;
                ender.end_every_session().unwrap();
            }
        })
    };
    let app = App::with_notifier(&go, &keeper, state.path(), notify);
    wait("the store", || {
        app.session.view().can_stay_signed_in.then_some(())
    });
    app.sign_in(true);
    wait("the catalog", || {
        let library = app.library.view();
        (library.files == 1 && library.refreshing.is_none()).then_some(())
    });

    app.library.queue(folder.path().to_owned(), the_work());
    let view = wait("the end of the session", || {
        let view = app.session.view();
        view.account.is_none().then_some(view)
    });
    assert_eq!(
        view.notice.map(|notice| notice.code),
        Some(NoticeCode::SignInEnded)
    );
    let waiting = wait("the download to wait", || {
        let library = app.library.view();
        let download = library.downloads.first().cloned()?;
        (download.state == DownloadState::Queued).then_some(download)
    });
    assert!(waiting.received >= *received.lock().unwrap() && waiting.received > 0);
    assert!(waiting.received < SIZE as u64);
    assert_eq!(waiting.notice, None);

    let view = app.sign_in(true);
    assert_eq!(view.notice, None);
    let done = wait("the download", || {
        let library = app.library.view();
        let download = library.downloads.first().cloned()?;
        (download.state == DownloadState::Done).then_some(download)
    });
    assert!(done.verified);
    assert_eq!(
        fs::read(folder.path().join("RJ01000003.zip")).unwrap(),
        data
    );
}

#[test]
fn a_new_password_signs_in_again_for_a_new_two_weeks() {
    let (archive, _) = archive();
    let Some(go) = GoServices::start(Some(archive.path()), None) else {
        return;
    };
    let keeper = Arc::new(MemoryPasswordStore::default());
    let data = tempfile::tempdir().unwrap();
    let app = App::start(&go, &keeper, data.path());
    wait("the store", || {
        app.session.view().can_stay_signed_in.then_some(())
    });
    let before = app.sign_in(true).signed_in_until.unwrap();
    let kept = keeper.load().unwrap().unwrap().session.token;

    let account = app
        .session
        .change_password(
            Zeroizing::new(PASSWORD.into()),
            Zeroizing::new("a-new-password".into()),
        )
        .unwrap();
    assert_eq!(account, "demo-a");

    let view = app.session.view();
    assert_eq!(view.account.as_deref(), Some("demo-a"));
    assert!(view.signed_in_until.unwrap() >= before);
    let renewed = keeper.load().unwrap().unwrap().session.token;
    // Compared without printing either token.
    assert!(renewed != kept);
    let old = ArchiveClient::signed_out(&go.endpoint()).unwrap();
    assert_eq!(
        old.check_token(&kept).unwrap_err().kind,
        RemoteErrorKind::SignInEnded
    );
    assert!(app.session.client.list("/dlsite").is_ok());
}

#[test]
fn a_password_change_stays_signed_in_when_the_old_token_is_refused_before_the_new_sign_in() {
    let (archive, _) = archive();
    let Some(go) = GoServices::start(Some(archive.path()), None) else {
        return;
    };
    let gate = go.pass_through(b"POST /v1/account/password");
    let keeper = Arc::new(MemoryPasswordStore::default());
    let data = tempfile::tempdir().unwrap();
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seeing = Arc::clone(&seen);
    let app = App::wired(
        gate.endpoint(),
        &keeper,
        data.path(),
        Arc::new(|_| {}),
        Arc::new(move |view: &SessionView| {
            let notice = view.notice.as_ref().map(|notice| notice.code);
            seeing.lock().unwrap().push((view.account.clone(), notice));
        }),
    );
    wait("the store", || {
        app.session.view().can_stay_signed_in.then_some(())
    });
    let before = app.sign_in(true).signed_in_until.unwrap();
    wait("the catalog", || {
        let library = app.library.view();
        (library.files == 1 && library.refreshing.is_none()).then_some(())
    });
    let kept = keeper.load().unwrap().unwrap().session.token;
    seen.lock().unwrap().clear();

    let session = Arc::clone(&app.session);
    let change = thread::spawn(move || {
        session.change_password(
            Zeroizing::new(PASSWORD.into()),
            Zeroizing::new("a-new-password".into()),
        )
    });
    // The service has changed the password and ended every session; the
    // app has not heard yet, and a request still uses the old token.
    gate.wait_held();
    let refused = app.session.client.list("/dlsite").unwrap_err();
    assert!(matches!(
        refused.kind,
        RemoteErrorKind::SignInEnded | RemoteErrorKind::SignedOut
    ));
    assert!(app.session.client.signed_in_as().is_none());
    gate.release();
    assert_eq!(change.join().unwrap().unwrap(), "demo-a");
    app.library.sign_in();

    let view = app.session.view();
    assert_eq!(view.account.as_deref(), Some("demo-a"));
    assert_eq!(view.notice, None);
    assert!(view.signed_in_until.unwrap() >= before);
    let renewed = keeper.load().unwrap().unwrap().session.token;
    // Compared without printing either token.
    assert!(renewed != kept);
    // The window never showed the member signed out, nor the end notice.
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|(account, notice)| account.as_deref() == Some("demo-a") && notice.is_none())
    );
    assert!(app.session.client.list("/dlsite").is_ok());
}

#[test]
fn a_paused_account_waits_at_start_and_signs_in_when_tried_again() {
    let (archive, _) = archive();
    let Some(go) = GoServices::start(Some(archive.path()), None) else {
        return;
    };
    let keeper = Arc::new(MemoryPasswordStore::default());
    let data = tempfile::tempdir().unwrap();
    let first = App::start(&go, &keeper, data.path());
    wait("the store", || {
        first.session.view().can_stay_signed_in.then_some(())
    });
    first.sign_in(true);
    drop(first);

    go.mock_control("accounts/demo-a/disable");
    let next = App::start(&go, &keeper, data.path());
    let view = wait("the refusal", || {
        let view = next.session.view();
        (view.starting == Some(StartingView::Refused)).then_some(view)
    });
    assert_eq!(view.account, None);
    assert_eq!(view.notice, None);
    assert!(keeper.load().unwrap().is_some());

    go.mock_control("accounts/demo-a/enable");
    thread::sleep(Duration::from_millis(300));
    let view = next.session.try_again();
    assert!(matches!(
        view.starting,
        Some(StartingView::SigningIn) | None
    ));
    let view = wait("the sign-in", || {
        let view = next.session.view();
        view.account.is_some().then_some(view)
    });
    assert_eq!(view.starting, None);
    assert!(view.signed_in_until.is_some());
}

#[test]
fn the_self_test_takes_only_the_demo_accounts_and_a_wrong_password_is_told() {
    let Some(go) = GoServices::start(None, None) else {
        return;
    };
    let keeper = Arc::new(MemoryPasswordStore::default());
    let data = tempfile::tempdir().unwrap();
    let app = App::start(&go, &keeper, data.path());

    let view = app
        .session
        .sign_in("member".into(), Zeroizing::new(PASSWORD.into()), true);
    assert_eq!(
        view.notice.map(|notice| notice.code),
        Some(NoticeCode::SelfTestAccountOnly)
    );
    let view = app
        .session
        .sign_in("demo-a".into(), Zeroizing::new("wrong".into()), true);
    assert_eq!(
        view.notice.map(|notice| notice.code),
        Some(NoticeCode::SignInRejected)
    );
    assert_eq!(view.account, None);
    assert!(keeper.load().unwrap().is_none());
}
