//! The receiver's real downloads listener in front of the Go mock SFTPGo, on
//! random loopback ports. Both come from DLA's server code, which is not part
//! of this repository: point DLA_GO_SELFTEST_BIN at them, or the tests that
//! need them skip. DLA_REQUIRE_GO_RECEIVER=1 makes them fail instead.

use std::{
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dla_remote::{ArchiveClient, Credentials, Endpoint};
use zeroize::Zeroizing;

pub const PASSWORD: &str = "local-demo";

pub struct GoServices {
    children: Vec<Child>,
    mock: u16,
    port: u16,
    _directories: Vec<tempfile::TempDir>,
}

impl Drop for GoServices {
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
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/selftest-bin"))
}

impl GoServices {
    /// Serves `archive` as /dlsite and `releases` as /releases; `None` when
    /// the binaries are missing.
    pub fn start(archive: Option<&Path>, releases: Option<&Path>) -> Option<Self> {
        let binaries = binaries();
        if !binaries.join("mockdav").is_file() || !binaries.join("receiver").is_file() {
            assert!(
                std::env::var_os("DLA_REQUIRE_GO_RECEIVER").is_none(),
                "Go self-test binaries are missing"
            );
            eprintln!("skipped: no Go self-test binaries (see DLA_GO_SELFTEST_BIN)");
            return None;
        }
        // A free port can be taken by another test's server before ours
        // binds it; ours then exits and the port answers for the other one.
        for _ in 0..5 {
            if let Some(services) = Self::spawn(&binaries, archive, releases) {
                return Some(services);
            }
        }
        panic!("the Go services did not start");
    }

    fn spawn(binaries: &Path, archive: Option<&Path>, releases: Option<&Path>) -> Option<Self> {
        let data = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let (mock, receiver, port) = (free_port(), free_port(), free_port());
        let mut mockdav = Command::new(binaries.join("mockdav"));
        mockdav
            .env("DLA_MOCK_LISTEN", format!("127.0.0.1:{mock}"))
            .env("DLA_MOCK_DATA", data.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(archive) = archive {
            mockdav.env("DLA_MOCK_DLSITE", archive);
        }
        if let Some(releases) = releases {
            mockdav.env("DLA_MOCK_RELEASES", releases);
        }
        let children = vec![
            mockdav.spawn().unwrap(),
            Command::new(binaries.join("receiver"))
                .env("DLA_RECEIVER_MODE", "mock")
                .env("DLA_RECEIVER_DATA", staging.path())
                .env(
                    "DLA_MOCK_URL",
                    format!("http://127.0.0.1:{mock}/dav/upload"),
                )
                .env("DLA_RECEIVER_LISTEN", format!("127.0.0.1:{receiver}"))
                .env("DLA_DOWNLOADS_LISTEN", format!("127.0.0.1:{port}"))
                // A paused account is asked about again after this, not
                // after 30 seconds doubling.
                .env("DLA_MOCK_SESSION_BACKOFF", "100ms")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        ];
        let mut services = Self {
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

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::self_test(&format!("http://127.0.0.1:{}/v1", self.port)).unwrap()
    }

    /// The downloads listener behind a pass-through that holds back the
    /// answer to the first request starting with `held`.
    pub fn pass_through(&self, held: &'static [u8]) -> PassThrough {
        PassThrough::start(self.port, held)
    }

    /// A client signed in with a demo account's password.
    pub fn client(&self, username: &str) -> Arc<ArchiveClient> {
        let credentials = Credentials {
            username: username.to_owned(),
            password: Zeroizing::new(PASSWORD.to_owned()),
        };
        Arc::new(ArchiveClient::new(&self.endpoint(), credentials).unwrap())
    }

    /// Calls one of the mock SFTPGo's controls, such as
    /// `accounts/demo-a/disable` or `outage/start`.
    pub fn mock_control(&self, control: &str) {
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
}

/// A loopback pass-through to one of the servers. It holds back the answer
/// to the first request starting with `held` until the test lets it go, so
/// the test can act between the servers' work and the app hearing of it.
pub struct PassThrough {
    port: u16,
    gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
    hold: Mutex<Hold>,
    changed: Condvar,
}

#[derive(Default)]
struct Hold {
    held: bool,
    released: bool,
    closed: bool,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, Hold> {
        self.hold.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// With the held answer in hand: waits until the test lets it go.
    fn hold_here(&self) {
        let mut hold = self.lock();
        hold.held = true;
        self.changed.notify_all();
        while !hold.released {
            hold = self
                .changed
                .wait(hold)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl PassThrough {
    fn start(target: u16, held: &'static [u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = Arc::new(Gate::default());
        let shared = Arc::clone(&gate);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    return;
                };
                if shared.lock().closed {
                    return;
                }
                let Ok(server) = TcpStream::connect(("127.0.0.1", target)) else {
                    continue;
                };
                let asked = Arc::new(AtomicBool::new(false));
                let answer = Arc::clone(&asked);
                let gate = Arc::clone(&shared);
                let (from_client, to_server) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                thread::spawn(move || {
                    pass(from_client, to_server, |chunk| {
                        if chunk.starts_with(held) {
                            asked.store(true, Ordering::SeqCst);
                        }
                    });
                });
                thread::spawn(move || {
                    pass(server, client, |_| {
                        if answer.swap(false, Ordering::SeqCst) {
                            gate.hold_here();
                        }
                    });
                });
            }
        });
        Self { port, gate }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::self_test(&format!("http://127.0.0.1:{}/v1", self.port)).unwrap()
    }

    /// Waits until the held answer has come back: the servers have done
    /// what the request asked.
    pub fn wait_held(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut hold = self.gate.lock();
        while !hold.held {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the request to hold never came");
            hold = self
                .gate
                .changed
                .wait_timeout(hold, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub fn release(&self) {
        self.gate.lock().released = true;
        self.gate.changed.notify_all();
    }
}

impl Drop for PassThrough {
    fn drop(&mut self) {
        self.release();
        self.gate.lock().closed = true;
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Copies one direction of a connection, showing each chunk to `seen`
/// before it goes on.
fn pass(mut from: TcpStream, mut to: TcpStream, mut seen: impl FnMut(&[u8])) {
    let mut buffer = [0; 16 << 10];
    while let Ok(read) = from.read(&mut buffer) {
        if read == 0 {
            break;
        }
        seen(&buffer[..read]);
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}
