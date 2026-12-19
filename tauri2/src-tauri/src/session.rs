use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use dla_remote::{
    AccountRefusal, ArchiveClient, Credentials, Endpoint, Recovery, RemoteError, RemoteErrorKind,
};
use dla_sign_in::{
    RememberedSignInService, RememberedSignInStore, RememberedStep, SignInProblem, Starting,
};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::{local_store::LocalStore, mode::SELF_TEST_ACCOUNTS, system::unix_seconds};

pub type Notifier = Arc<dyn Fn(&SessionView) + Send + Sync>;
/// Whether the route to the download service is up, so a failed start is
/// told apart from one still connecting.
pub type RouteReady = Arc<dyn Fn() -> bool + Send + Sync>;

/// The longest the kept sign-in waits between looks, so the end of its two
/// weeks and a password store that opens later are seen in time.
const REMEMBERED_LOOK: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeCode {
    SignInRejected,
    /// The sign-in kept on this computer ended: on the service, or after its
    /// two weeks.
    SignInEnded,
    /// The service does not accept the account now, such as while its
    /// membership is paused.
    AccountRefused,
    /// Too many wrong passwords for this account; it has to wait.
    TooManyAttempts,
    SelfTestAccountOnly,
    Unreachable,
    Certificate,
    Incompatible,
    InvalidResponse,
    Server,
}

/// A stable code for the interface to phrase, plus untranslated technical
/// detail such as the server's own message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub code: NoticeCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl Notice {
    fn new(code: NoticeCode) -> Self {
        Self {
            code,
            detail: None,
            status: None,
        }
    }

    fn with_detail(code: NoticeCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: Some(detail.into()),
            status: None,
        }
    }
}

/// How far the start is with the sign-in kept on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartingView {
    /// The password store has not answered yet.
    Reading,
    SigningIn,
    /// DLA could not be reached; tried again on a schedule.
    Unreachable,
    /// DLA does not accept the account now; tried again on a schedule.
    Refused,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    /// Increases with every change so the interface can ignore stale views.
    pub revision: u64,
    pub account: Option<String>,
    pub notice: Option<Notice>,
    /// Set while a sign-in kept on this computer is being used at start.
    pub starting: Option<StartingView>,
    /// The sign-in form may offer "Stay signed in for 2 weeks".
    pub can_stay_signed_in: bool,
    /// The end of the kept sign-in, in Unix seconds, while signed in with it.
    pub signed_in_until: Option<u64>,
    pub can_sign_out_everywhere: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub version: &'static str,
    pub self_test: bool,
    pub service: String,
    pub last_account: Option<String>,
    pub remember_account: bool,
}

/// Why an account change (password, email, recovery) did not happen, as a
/// stable code for the interface to phrase, with untranslated detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountProblem {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AccountProblem {
    pub fn new(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            detail: None,
        }
    }

    fn with_detail(code: &str, detail: String) -> Self {
        Self {
            code: code.to_owned(),
            detail: Some(detail),
        }
    }
}

impl From<AccountRefusal> for AccountProblem {
    fn from(refusal: AccountRefusal) -> Self {
        match refusal {
            AccountRefusal::Current => Self::new("current"),
            AccountRefusal::TooMany => Self::new("too_many"),
            AccountRefusal::Rule { rule, detail } => Self {
                code: rule,
                detail: Some(detail).filter(|detail| !detail.is_empty()),
            },
            AccountRefusal::NotAllowed => Self::new("not_allowed"),
            AccountRefusal::PasswordRequired => Self::new("password_required"),
            AccountRefusal::Unavailable => Self::new("unavailable"),
            AccountRefusal::Failed(error) => Self::with_detail("failed", error.message),
        }
    }
}

/// Wakes the kept sign-in's background work before its next look, such as
/// to end at once a session the member left.
#[derive(Default)]
struct Nudge {
    due: Mutex<bool>,
    nudged: Condvar,
}

impl Nudge {
    fn nudge(&self) {
        *self.due.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.nudged.notify_all();
    }

    fn wait(&self, timeout: Duration) {
        let due = self.due.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut due, _) = self
            .nudged
            .wait_timeout_while(due, timeout, |due| !*due)
            .unwrap_or_else(PoisonError::into_inner);
        *due = false;
    }
}

/// The signed-in account: who it is, how it stays signed in, and its
/// password and email. The client it signs in is shared with the Library and
/// app updates.
pub struct Session {
    endpoint: Endpoint,
    client: Arc<ArchiveClient>,
    remembered: Arc<RememberedSignInService<ArchiveClient>>,
    store: LocalStore,
    route_ready: RouteReady,
    notify: Notifier,
    nudge: Nudge,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    notice: Option<Notice>,
    /// While a password change runs: whether a request found its session
    /// ended meanwhile. The change ends every session and signs in again
    /// itself.
    password_change: Option<bool>,
}

impl Session {
    /// `keeper` is the system's password store, which keeps a session
    /// token, never the password.
    pub fn new(
        endpoint: Endpoint,
        client: Arc<ArchiveClient>,
        keeper: Arc<dyn RememberedSignInStore>,
        store: LocalStore,
        route_ready: RouteReady,
        notify: Notifier,
    ) -> Self {
        Self {
            endpoint,
            remembered: Arc::new(RememberedSignInService::new(keeper, Arc::clone(&client))),
            client,
            store,
            route_ready,
            notify,
            nudge: Nudge::default(),
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn info(&self) -> AppInfo {
        AppInfo {
            version: env!("CARGO_PKG_VERSION"),
            self_test: self.endpoint.is_self_test(),
            service: self.endpoint.base().to_owned(),
            last_account: self.store.last_account(),
            remember_account: self.store.remembers_account(),
        }
    }

    pub fn view(&self) -> SessionView {
        self.view_of(&self.lock())
    }

    fn view_of(&self, inner: &Inner) -> SessionView {
        let account = self.client.signed_in_as();
        let remembered = &self.remembered;
        let starting = remembered
            .starting()
            .filter(|_| account.is_none())
            .map(|starting| match starting {
                Starting::Reading => StartingView::Reading,
                Starting::SigningIn => StartingView::SigningIn,
                // Still connecting: the next try follows once the route is up.
                Starting::Waiting(_) if !(self.route_ready)() => StartingView::SigningIn,
                Starting::Waiting(SignInProblem::Refused) => StartingView::Refused,
                Starting::Waiting(_) => StartingView::Unreachable,
            });
        let notice = inner.notice.clone().or_else(|| {
            (account.is_none() && remembered.notice()).then(|| Notice::new(NoticeCode::SignInEnded))
        });
        SessionView {
            revision: inner.revision,
            signed_in_until: account
                .as_deref()
                .and_then(|account| remembered.remembered_until(account)),
            account,
            notice,
            starting,
            can_stay_signed_in: remembered.can_remember(),
            can_sign_out_everywhere: remembered.can_sign_out_everywhere(),
        }
    }

    pub fn set_remember_account(&self, remember: bool) -> AppInfo {
        self.store.set_remember_account(remember);
        if remember && let Some(account) = self.client.signed_in_as() {
            self.store.set_last_account(&account);
        }
        self.info()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("session lock")
    }

    fn changed(&self, mut inner: MutexGuard<'_, Inner>) -> SessionView {
        inner.revision += 1;
        let view = self.view_of(&inner);
        drop(inner);
        (self.notify)(&view);
        view
    }

    fn changed_now(&self) -> SessionView {
        self.changed(self.lock())
    }

    fn fail(&self, notice: Notice) -> SessionView {
        let mut inner = self.lock();
        inner.notice = Some(notice);
        self.changed(inner)
    }

    pub fn signed_in(&self) -> bool {
        self.client.signed_in_as().is_some()
    }

    /// Signs in with what the member typed. With `stay_signed_in`, and a
    /// service that offers sessions, the password is exchanged for a session
    /// token that the system's password store keeps for two weeks; otherwise
    /// the password signs in for this run only, and any kept sign-in is
    /// forgotten. Blocks on the network; call it outside the async runtime.
    pub fn sign_in(
        &self,
        username: String,
        password: Zeroizing<String>,
        stay_signed_in: bool,
    ) -> SessionView {
        if self.signed_in() {
            return self.view();
        }
        if self.endpoint.is_self_test() && !SELF_TEST_ACCOUNTS.contains(&username.as_str()) {
            return self.fail(Notice::new(NoticeCode::SelfTestAccountOnly));
        }
        if let Err(error) =
            self.remembered
                .sign_in(&username, password, stay_signed_in, unix_seconds())
        {
            return self.fail(sign_in_notice(error));
        }
        self.store.set_last_account(username.trim());
        self.nudge.nudge();
        let mut inner = self.lock();
        inner.notice = None;
        self.changed(inner)
    }

    /// Signs out here at once and forgets the kept sign-in. Its session is
    /// ended on the service in the background, again later while there is no
    /// connection.
    pub fn sign_out(&self) -> SessionView {
        // A store that cannot forget now drops the sign-in at its next start,
        // when the service no longer knows its session.
        let _ = self.remembered.sign_out(unix_seconds());
        self.nudge.nudge();
        let mut inner = self.lock();
        inner.notice = None;
        self.changed(inner)
    }

    /// Ends every session of the account on the service, then signs out
    /// here. Without an answer from the service nothing changes. Blocks on
    /// the network.
    pub fn sign_out_everywhere(&self) -> Result<SessionView, Notice> {
        self.remembered
            .sign_out_everywhere()
            .map_err(sign_in_notice)?;
        self.nudge.nudge();
        let mut inner = self.lock();
        inner.notice = None;
        Ok(self.changed(inner))
    }

    /// Tries the kept sign-in again now, while the start waits for DLA.
    pub fn try_again(&self) -> SessionView {
        if !self.remembered.try_now() {
            return self.view();
        }
        self.nudge.nudge();
        self.changed_now()
    }

    /// The route to the download service changed. A start that waits for
    /// DLA tries again once the route is up.
    pub fn route_changed(&self, ready: bool) {
        if self.remembered.starting().is_none() {
            return;
        }
        if ready && self.remembered.try_now() {
            self.nudge.nudge();
        }
        self.changed_now();
    }

    /// The service ended the session a request used, and the client let go
    /// of it. A sign-in or sign-out the member made in between wins, and then
    /// nothing changes here; so does a password change under way, which
    /// signs in again itself.
    fn session_ended(&self) -> bool {
        if let Some(ended) = &mut self.lock().password_change {
            *ended = true;
            return false;
        }
        // A store that cannot forget now finds the session over at the next
        // start.
        if let Ok(false) = self.remembered.ended_by_receiver() {
            return false;
        }
        self.changed_now();
        true
    }

    /// Signs in with the kept sign-in at start, in the background, ends on the
    /// service the sessions the member left, and ends the kept sign-in once
    /// its two weeks are over. `on_session` runs after the app is signed in
    /// or out this way, as after the member does.
    pub fn stay_signed_in(self: &Arc<Self>, on_session: impl Fn() + Send + Sync + 'static) {
        let on_session = Arc::new(on_session);
        {
            let session = Arc::downgrade(self);
            let on_session = Arc::clone(&on_session);
            self.client
                .on_session_ended(Arc::new(move |_account: &str| {
                    if let Some(session) = session.upgrade()
                        && session.session_ended()
                    {
                        on_session();
                    }
                }));
        }
        let session = Arc::clone(self);
        let remembered = Arc::clone(&self.remembered);
        // Without the background work the kept sign-in is not used, and the
        // start screen offers the password. Nothing here waits for the
        // password store: this runs on the main thread.
        let _ = thread::Builder::new()
            .name("dla-kept-sign-in".into())
            .spawn(move || {
                loop {
                    if !remembered.store_ready() && remembered.probe() {
                        session.changed_now();
                    }
                    match remembered.step(unix_seconds()) {
                        RememberedStep::Idle => {}
                        RememberedStep::Waiting => {
                            session.changed_now();
                        }
                        RememberedStep::SignedIn => {
                            session.changed_now();
                            on_session();
                        }
                        RememberedStep::Ended { sign_out, .. } => {
                            session.changed_now();
                            if sign_out {
                                on_session();
                            }
                        }
                    }
                    remembered.end_due(unix_seconds());
                    let wait = remembered.next_step_at().map_or(REMEMBERED_LOOK, |at| {
                        Duration::from_secs(at.saturating_sub(unix_seconds()))
                    });
                    session
                        .nudge
                        .wait(wait.clamp(Duration::from_secs(1), REMEMBERED_LOOK));
                }
            });
    }

    /// Changes the signed-in account's password with the current one typed
    /// again. The service then ends every session of the account, so the
    /// app signs in again with the new password, kept for a new two weeks
    /// when the old sign-in was kept. Returns the account name. Blocks on
    /// the network.
    pub fn change_password(
        &self,
        current: Zeroizing<String>,
        new_password: Zeroizing<String>,
    ) -> Result<String, AccountProblem> {
        let username = self
            .client
            .signed_in_as()
            .ok_or(AccountProblem::new("signed_out"))?;
        // Read first: once the password changes, a request still using the
        // old token finds it ended, which forgets the kept sign-in.
        let stay = self.remembered.remembered_until(&username).is_some();
        self.lock().password_change = Some(false);
        let changed = self.change_and_sign_in(&username, current, new_password, stay);
        let ended = self.lock().password_change.take() == Some(true);
        if let Err(problem) = changed {
            // The password may have changed all the same, or the session
            // ended for another reason: that end counts now.
            if ended {
                self.session_ended();
            }
            return Err(problem);
        }
        self.nudge.nudge();
        self.changed_now();
        Ok(username)
    }

    fn change_and_sign_in(
        &self,
        username: &str,
        current: Zeroizing<String>,
        new_password: Zeroizing<String>,
        stay: bool,
    ) -> Result<(), AccountProblem> {
        self.typed(username.to_owned(), current)?
            .change_password(&new_password)
            .map_err(AccountProblem::from)?;
        if self
            .remembered
            .sign_in(username, new_password, stay, unix_seconds())
            .is_err()
        {
            // Its sessions are over and the new password could not be
            // checked: the member signs in again.
            let _ = self.remembered.sign_out(unix_seconds());
        }
        Ok(())
    }

    /// A client of its own for an account change, signed in with the
    /// password the member typed for it: the service never takes a session
    /// token for these.
    fn typed(
        &self,
        username: String,
        password: Zeroizing<String>,
    ) -> Result<ArchiveClient, AccountProblem> {
        ArchiveClient::new(&self.endpoint, Credentials { username, password })
            .map_err(|error| AccountProblem::with_detail("failed", error.to_string()))
    }

    /// The signed-in account's email address, "" without one. Signed in
    /// with a kept session, it is `password_required`.
    pub fn account_email(&self) -> Result<String, AccountProblem> {
        if !self.signed_in() {
            return Err(AccountProblem::new("signed_out"));
        }
        self.client.email().map_err(AccountProblem::from)
    }

    /// Sets the signed-in account's email address with the current password,
    /// asked for again. Returns the address as saved.
    pub fn set_email(
        &self,
        current: Zeroizing<String>,
        email: &str,
    ) -> Result<String, AccountProblem> {
        let username = self
            .client
            .signed_in_as()
            .ok_or(AccountProblem::new("signed_out"))?;
        self.typed(username, current)?
            .set_email(email)
            .map_err(AccountProblem::from)
    }

    fn recovery(&self) -> Result<Recovery, AccountProblem> {
        Recovery::new(&self.endpoint)
            .map_err(|error| AccountProblem::with_detail("failed", error.to_string()))
    }

    /// Asks for a reset code by email, signed out. Blocks on the network.
    pub fn send_reset_code(&self, username: &str) -> Result<(), AccountProblem> {
        self.recovery()?
            .send_code(username.trim())
            .map_err(AccountProblem::from)
    }

    /// Sets a new password with the emailed code. The service ends every
    /// session of the account. Blocks on the network.
    pub fn reset_password(
        &self,
        username: &str,
        code: &str,
        new_password: Zeroizing<String>,
    ) -> Result<(), AccountProblem> {
        self.recovery()?
            .reset(username.trim(), code.trim(), &new_password)
            .map_err(AccountProblem::from)
    }
}

/// Why a typed sign-in, or signing out of every device, did not happen.
fn sign_in_notice(error: RemoteError) -> Notice {
    match error.kind {
        // SFTPGo answers an account that may not use the service like a
        // wrong password, so the two are told apart nowhere.
        RemoteErrorKind::Status(401 | 403) => Notice::new(NoticeCode::SignInRejected),
        RemoteErrorKind::Status(429) => Notice::new(NoticeCode::TooManyAttempts),
        _ => server_notice(error),
    }
}

fn server_notice(error: RemoteError) -> Notice {
    match error.kind {
        RemoteErrorKind::Status(status) => Notice {
            code: NoticeCode::Server,
            detail: Some(error.message),
            status: Some(status),
        },
        RemoteErrorKind::Connection => Notice::with_detail(NoticeCode::Unreachable, error.message),
        RemoteErrorKind::Certificate => Notice::with_detail(NoticeCode::Certificate, error.message),
        RemoteErrorKind::Incompatible => {
            Notice::with_detail(NoticeCode::Incompatible, error.message)
        }
        RemoteErrorKind::SignInEnded | RemoteErrorKind::SignedOut => {
            Notice::new(NoticeCode::SignInEnded)
        }
        RemoteErrorKind::Refused => Notice::new(NoticeCode::AccountRefused),
        RemoteErrorKind::InvalidResponse | RemoteErrorKind::Paused => {
            Notice::new(NoticeCode::InvalidResponse)
        }
    }
}

#[cfg(test)]
mod tests;
