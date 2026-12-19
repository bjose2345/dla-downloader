//! The client against the receiver's real downloads listener and the Go mock
//! SFTPGo behind it. Both come from DLA's server code, which is not part of
//! this repository: point DLA_GO_SELFTEST_BIN at them, or these tests skip.
//! DLA_REQUIRE_GO_RECEIVER=1 makes them fail instead.

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use dla_remote::{
    AccountRefusal, ArchiveClient, Credentials, Endpoint, Fetched, RangeChunk, Recovery,
    RemoteErrorKind,
};
use dla_sign_in::{
    KeptSignIn, RememberedSignIn, RememberedSignInError, RememberedSignInService,
    RememberedSignInStore, RememberedStep, SignInFailure, SignInProblem, SignInReceiver, Starting,
};
use zeroize::Zeroizing;

const PASSWORD: &str = "local-demo";

struct Services {
    children: Vec<Child>,
    mock: u16,
    port: u16,
    _directories: Vec<tempfile::TempDir>,
}

impl Drop for Services {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn binaries() -> PathBuf {
    std::env::var_os("DLA_GO_SELFTEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../build/selftest-bin")
        })
}

/// Serves `archive` as /dlsite through the receiver's downloads listener.
fn start(archive: &Path) -> Option<Services> {
    let binaries = binaries();
    if !binaries.join("mockdav").is_file() || !binaries.join("receiver").is_file() {
        assert!(
            std::env::var_os("DLA_REQUIRE_GO_RECEIVER").is_none(),
            "Go self-test binaries are missing"
        );
        eprintln!("skipped: no Go self-test binaries (see DLA_GO_SELFTEST_BIN)");
        return None;
    }
    // A free port can be taken by another test's server before ours binds
    // it; ours then exits and the port answers for the other one.
    for _ in 0..5 {
        if let Some(services) = spawn(&binaries, archive) {
            return Some(services);
        }
    }
    panic!("the Go services did not start");
}

fn spawn(binaries: &Path, archive: &Path) -> Option<Services> {
    let data = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let (mock, receiver, port) = (free_port(), free_port(), free_port());
    let children = vec![
        Command::new(binaries.join("mockdav"))
            .env("DLA_MOCK_LISTEN", format!("127.0.0.1:{mock}"))
            .env("DLA_MOCK_DATA", data.path())
            .env("DLA_MOCK_DLSITE", archive)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        Command::new(binaries.join("receiver"))
            .env("DLA_RECEIVER_MODE", "mock")
            .env("DLA_MOCK_SESSION_BACKOFF", "100ms")
            .env("DLA_RECEIVER_DATA", staging.path())
            .env(
                "DLA_MOCK_URL",
                format!("http://127.0.0.1:{mock}/dav/upload"),
            )
            .env("DLA_RECEIVER_LISTEN", format!("127.0.0.1:{receiver}"))
            .env("DLA_DOWNLOADS_LISTEN", format!("127.0.0.1:{port}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ];
    let mut services = Services {
        children,
        mock,
        port,
        _directories: vec![data, staging],
    };
    for (index, port) in [mock, port].into_iter().enumerate() {
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            if !matches!(services.children[index].try_wait(), Ok(None)) {
                return None;
            }
            assert!(Instant::now() < deadline, "port {port} did not open");
            thread::sleep(Duration::from_millis(50));
        }
    }
    thread::sleep(Duration::from_millis(150));
    services
        .children
        .iter_mut()
        .all(|child| matches!(child.try_wait(), Ok(None)))
        .then_some(services)
}

impl Services {
    fn endpoint(&self) -> Endpoint {
        Endpoint::self_test(&format!("http://127.0.0.1:{}/v1", self.port)).unwrap()
    }

    fn client(&self, username: &str, password: &str) -> ArchiveClient {
        ArchiveClient::new(
            &self.endpoint(),
            Credentials {
                username: username.to_owned(),
                password: Zeroizing::new(password.to_owned()),
            },
        )
        .unwrap()
    }

    /// One of the mock SFTPGo's controls, such as `outage/start`.
    fn control(&self, control: &str) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.mock)).unwrap();
        write!(
            stream,
            "POST /mock/{control} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 2"), "{control}: {answer}");
    }

    /// One app run: a client signed in by nothing yet, and its sign-in
    /// service on `store`.
    fn run(
        &self,
        store: &Arc<MemoryStore>,
    ) -> (Arc<ArchiveClient>, RememberedSignInService<ArchiveClient>) {
        let client = Arc::new(ArchiveClient::signed_out(&self.endpoint()).unwrap());
        let service = RememberedSignInService::new(
            Arc::clone(store) as Arc<dyn RememberedSignInStore>,
            Arc::clone(&client),
        );
        assert!(service.probe());
        (client, service)
    }
}

/// A stand-in for the system's password store; never the real one.
#[derive(Default)]
struct MemoryStore(Mutex<Option<(String, String, u64, u32)>>);

impl MemoryStore {
    fn token(&self) -> Option<String> {
        self.0.lock().unwrap().as_ref().map(|kept| kept.1.clone())
    }
}

impl RememberedSignInStore for MemoryStore {
    fn available(&self) -> bool {
        true
    }

    fn save(&self, sign_in: &RememberedSignIn) -> Result<(), RememberedSignInError> {
        let session = &sign_in.session;
        *self.0.lock().unwrap() = Some((
            session.account.clone(),
            session.token.as_str().to_owned(),
            session.ends_at,
            sign_in.swaps,
        ));
        Ok(())
    }

    fn load(&self) -> Result<Option<RememberedSignIn>, RememberedSignInError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .clone()
            .map(|(account, token, ends_at, swaps)| RememberedSignIn {
                session: dla_sign_in::SessionToken {
                    account,
                    token: Zeroizing::new(token),
                    ends_at,
                },
                swaps,
            }))
    }

    fn forget(&self) -> Result<(), RememberedSignInError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn problem<T>(answer: Result<T, dla_remote::RemoteError>) -> Option<SignInProblem> {
    answer.err().map(|error| error.problem())
}

fn archive() -> tempfile::TempDir {
    let archive = tempfile::tempdir().unwrap();
    fs::create_dir_all(archive.path().join("2026-10")).unwrap();
    fs::write(
        archive.path().join("2026-10/RJ01234567 作品.zip"),
        b"0123456789abcdefghij",
    )
    .unwrap();
    fs::write(archive.path().join("2026-10/_manifest.json"), b"{}").unwrap();
    archive
}

#[test]
fn signs_in_lists_fetches_and_resumes_through_the_download_service() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    assert!(services.endpoint().probe().is_ok());
    let client = services.client("demo-a", PASSWORD);
    let info = client.verify().unwrap();
    assert_eq!(info.root, "/dlsite");
    assert_eq!(info.max_downloads, 1);

    let months = client.list("/dlsite").unwrap();
    assert!(
        months
            .iter()
            .any(|entry| entry.name == "2026-10" && entry.is_dir)
    );
    let files = client.list("/dlsite/2026-10").unwrap();
    let zip = files
        .iter()
        .find(|entry| entry.name == "RJ01234567 作品.zip")
        .expect("the archive is listed");
    assert_eq!(zip.path, "/dlsite/2026-10/RJ01234567 作品.zip");
    assert_eq!(zip.size, 20);
    assert!(zip.modified.is_some());

    let Fetched::Content { data, .. } = client
        .fetch("/dlsite/2026-10/_manifest.json", 1 << 20, None)
        .unwrap()
    else {
        panic!("the manifest has content");
    };
    assert_eq!(data, b"{}");

    let RangeChunk::Data { data, total, etag } = client.read_range(&zip.path, 0, 8, None).unwrap()
    else {
        panic!("a first chunk");
    };
    assert_eq!((data.as_slice(), total), (&b"01234567"[..], 20));
    let RangeChunk::Data { data, .. } = client
        .read_range(&zip.path, 15, 8, etag.as_deref())
        .unwrap()
    else {
        panic!("a resumed chunk");
    };
    assert_eq!(data, b"fghij");
    assert!(matches!(
        client.read_range(&zip.path, 8, 8, Some("Thu, 01 Jan 1970 00:00:00 GMT")),
        Ok(RangeChunk::Changed)
    ));

    let refused = services.client("demo-a", "wrong").verify().unwrap_err();
    assert_eq!(refused.kind, RemoteErrorKind::Status(401));
    let outside = client.list("/private").unwrap_err();
    assert_eq!(outside.kind, RemoteErrorKind::Status(400));
}

#[test]
fn the_account_changes_its_email_and_password_through_the_download_service() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    let client = services.client("demo-a", PASSWORD);
    assert_eq!(client.email().unwrap(), "");
    assert_eq!(
        client.set_email(" t3@example.org ").unwrap(),
        "t3@example.org"
    );
    assert_eq!(client.email().unwrap(), "t3@example.org");
    assert_eq!(
        client.change_password("short"),
        Err(AccountRefusal::Rule {
            rule: "too_short".into(),
            detail: "The new password is too short.".into()
        })
    );
    assert_eq!(
        services
            .client("demo-a", "wrong")
            .change_password("a-new-password"),
        Err(AccountRefusal::Current)
    );
    client.change_password("a-new-password").unwrap();
    services
        .client("demo-a", "a-new-password")
        .verify()
        .unwrap();
    assert_eq!(
        services
            .client("demo-a", PASSWORD)
            .verify()
            .unwrap_err()
            .kind,
        RemoteErrorKind::Status(401)
    );

    let recovery = Recovery::new(&services.endpoint()).unwrap();
    recovery.send_code("demo-a").unwrap();
    assert!(matches!(
        recovery.reset("demo-a", "not-the-code", "another-password"),
        Err(AccountRefusal::Rule { rule, .. }) if rule == "code"
    ));
}

#[test]
fn a_kept_session_is_swapped_at_each_start_and_ends_on_every_device() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    let store = Arc::new(MemoryStore::default());
    let (first, service) = services.run(&store);
    let kept = service
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();
    assert_eq!(kept, KeptSignIn::Kept);
    assert!(first.verify().unwrap().sessions);
    assert!(first.list("/dlsite/2026-10").is_ok());
    let until = service.remembered_until("demo-a").unwrap();
    let fortnight = now() + 14 * 24 * 3600;
    assert!(until.abs_diff(fortnight) < 120, "{until} {fortnight}");
    let token = store.token().unwrap();
    assert!(token.starts_with("dla1.") && token.len() == 71);
    assert_eq!(first.email(), Err(AccountRefusal::PasswordRequired));
    drop((first, service));

    let (second, service) = services.run(&store);
    assert_eq!(service.starting(), Some(Starting::Reading));
    assert_eq!(service.step(now()), RememberedStep::SignedIn);
    // Compared without printing either token.
    assert!(store.token().unwrap() != token);
    assert_eq!(service.remembered_until("demo-a"), Some(until));
    assert!(second.list("/dlsite").is_ok());
    let RangeChunk::Data { data, .. } = second
        .read_range("/dlsite/2026-10/RJ01234567 作品.zip", 0, 4, None)
        .unwrap()
    else {
        panic!("a chunk with the swapped token");
    };
    assert_eq!(data, b"0123");
    // The token before the swap is retired, and within its grace minute it
    // only gets the ordinary answer.
    assert_eq!(
        problem(second.check_token(&token)),
        Some(SignInProblem::Ended)
    );
    assert!(second.list("/dlsite").is_ok());

    let (elsewhere, other) = services.run(&Arc::new(MemoryStore::default()));
    other
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();
    assert!(elsewhere.list("/dlsite").is_ok());

    service.sign_out_everywhere().unwrap();
    assert_eq!(second.signed_in_as(), None);
    assert_eq!(store.token(), None);
    assert_eq!(
        problem(elsewhere.list("/dlsite")),
        Some(SignInProblem::Ended)
    );
    assert_eq!(elsewhere.signed_in_as(), None);
}

#[test]
fn a_lost_swap_reply_costs_nothing_at_the_next_start() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    let (other, other_service) = services.run(&Arc::new(MemoryStore::default()));
    other_service
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();
    let store = Arc::new(MemoryStore::default());
    let (first, service) = services.run(&store);
    service
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();
    drop((first, service));
    let kept = store.token().unwrap();

    // A start whose swap reply never arrived: the service issued a token
    // that nobody kept.
    let (lost, _) = services.run(&Arc::new(MemoryStore::default()));
    lost.swap(&kept).unwrap();
    let (next, service) = services.run(&store);
    assert_eq!(service.step(now()), RememberedStep::SignedIn);
    // Compared without printing either token.
    assert!(store.token().unwrap() != kept);
    assert!(next.list("/dlsite").is_ok());
    assert!(other.list("/dlsite").is_ok());
}

#[test]
fn signing_out_ends_the_session_on_the_service() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    let store = Arc::new(MemoryStore::default());
    let (client, service) = services.run(&store);
    service
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();
    let token = store.token().unwrap();

    service.sign_out(now()).unwrap();
    assert_eq!(store.token(), None);
    assert_eq!(client.signed_in_as(), None);
    assert_eq!(service.end_due(now()), 0);
    assert_eq!(
        problem(client.check_token(&token)),
        Some(SignInProblem::Ended)
    );
}

#[test]
fn a_paused_account_keeps_its_session_and_a_new_password_ends_it() {
    let archive = archive();
    let Some(services) = start(archive.path()) else {
        return;
    };
    let store = Arc::new(MemoryStore::default());
    let (client, service) = services.run(&store);
    service
        .sign_in("demo-a", Zeroizing::new(PASSWORD.into()), true, now())
        .unwrap();

    services.control("accounts/demo-a/disable");
    assert_eq!(
        problem(client.list("/dlsite")),
        Some(SignInProblem::Refused)
    );
    assert_eq!(client.signed_in_as().as_deref(), Some("demo-a"));
    drop((client, service));

    let (client, service) = services.run(&store);
    assert_eq!(service.step(now()), RememberedStep::Waiting);
    assert_eq!(
        service.starting(),
        Some(Starting::Waiting(SignInProblem::Refused))
    );
    assert!(store.token().is_some());

    services.control("accounts/demo-a/enable");
    thread::sleep(Duration::from_millis(300));
    assert!(service.try_now());
    assert_eq!(service.step(now()), RememberedStep::SignedIn);
    assert!(client.list("/dlsite").is_ok());

    services.control("outage/start");
    assert_eq!(
        problem(client.list("/dlsite")),
        Some(SignInProblem::Unavailable)
    );
    assert_eq!(client.signed_in_as().as_deref(), Some("demo-a"));
    services.control("outage/end");
    assert!(client.list("/dlsite").is_ok());

    services
        .client("demo-a", PASSWORD)
        .change_password("a-new-password")
        .unwrap();
    assert_eq!(problem(client.list("/dlsite")), Some(SignInProblem::Ended));
    assert_eq!(client.signed_in_as(), None);
    assert!(service.ended_by_receiver().unwrap());
    assert_eq!(store.token(), None);
    assert!(service.notice());
}
