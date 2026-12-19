//! Signing in to DLA, and staying signed in on this computer for two weeks
//! with a session token (DLA Collab's `docs/SESSIONS.md`).
//!
//! The member types the password once. Without "Stay signed in" it signs
//! the app's requests in only while it runs. With it, the receiver exchanges
//! the password for a session token that ends two weeks after the password
//! was typed, and the system's password store keeps the token, the account
//! and that end, never the password.
//!
//! One token is in use at a time, held by the receiver port. At every start
//! the kept token is swapped for a new one, and the new one is kept before
//! it is first used: a token sent again after its successor was used ends
//! every session of the account. When the new one cannot be kept, this run
//! goes on with the old one and the new one is never sent. The receiver
//! ending the session forgets it at once; a refusal of the account, an
//! unavailable service or no connection keep it and try again later.

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use thiserror::Error;
use zeroize::Zeroizing;

/// Seconds from one try to the next while the receiver or the password
/// store cannot be reached: two minutes, then five, fifteen, and thirty from
/// then on.
const RETRY_AFTER: [u64; 4] = [2 * 60, 5 * 60, 15 * 60, 30 * 60];

/// A session token the receiver issued for an account.
pub struct SessionToken {
    /// The account as the receiver names it.
    pub account: String,
    pub token: Zeroizing<String>,
    /// Unix seconds when the receiver ends the session, two weeks after the
    /// password was typed. Swapping the token keeps it.
    pub ends_at: u64,
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionToken")
            .field("ends_at", &self.ends_at)
            .finish_non_exhaustive()
    }
}

/// The sign-in the system's password store keeps.
#[derive(Debug)]
pub struct RememberedSignIn {
    pub session: SessionToken,
    /// How often the token was swapped since the password was typed, so the
    /// newest of several copies in the store can be told apart.
    pub swaps: u32,
}

/// What signs the app's requests in.
pub enum Signer {
    /// The typed password, kept only in memory while the app runs.
    Password {
        account: String,
        password: Zeroizing<String>,
    },
    Token(SessionToken),
}

impl Signer {
    pub fn account(&self) -> &str {
        match self {
            Self::Password { account, .. } => account,
            Self::Token(session) => &session.account,
        }
    }
}

impl fmt::Debug for Signer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Password { .. } => "Signer::Password",
            Self::Token(_) => "Signer::Token",
        })
    }
}

/// Why the password store did not do what was asked. No variant ever holds
/// the secret.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum RememberedSignInError {
    /// No password store can be used on this computer, such as no Secret
    /// Service in the session.
    #[error("no system password store can be used")]
    Unavailable,
    /// The store is locked, and opening it would ask the member.
    #[error("the system password store is locked")]
    Locked,
    #[error("the system password store failed: {0}")]
    Failed(String),
}

/// The system's password store, holding at most one remembered sign-in.
pub trait RememberedSignInStore: Send + Sync {
    /// Whether a sign-in can be kept now without asking the member anything,
    /// such as to open a locked store. Answers within seconds.
    fn available(&self) -> bool;
    /// Keeps `sign_in` in place of any other. Once this returns `Ok`, the
    /// next load answers it.
    fn save(&self, sign_in: &RememberedSignIn) -> Result<(), RememberedSignInError>;
    fn load(&self) -> Result<Option<RememberedSignIn>, RememberedSignInError>;
    /// Deletes the remembered sign-in. Once this returns `Ok`, it is never
    /// loaded again, even when the store could not delete it yet.
    fn forget(&self) -> Result<(), RememberedSignInError>;
}

/// What the sign-in tells apart in the receiver's refusals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignInProblem {
    /// The typed password, or the account, was refused.
    Credentials,
    /// The receiver ended the session a request used: signed out, expired,
    /// or ended from another device.
    Ended,
    /// The receiver does not accept the account now, such as while a
    /// membership is paused.
    Refused,
    TooManyAttempts,
    /// The service, or its check of the account, cannot answer now.
    Unavailable,
    /// No connection to the service.
    Unreachable,
    SignInRequired,
    /// Anything else, such as an answer the app cannot read.
    Other,
}

/// A receiver's error, as far as signing in needs to know it.
pub trait SignInFailure: std::error::Error + Send + Sync + 'static {
    fn problem(&self) -> SignInProblem;
    /// The error for a request made while signed out.
    fn sign_in_required() -> Self;
}

/// The receiver as the app signs in to it, and the one holder of what signs
/// its requests in: every request of the app takes it from there.
pub trait SignInReceiver: Send + Sync {
    type Error: SignInFailure;
    /// Checks a typed password. Answers whether the receiver offers session
    /// tokens.
    fn check_password(&self, account: &str, password: &str) -> Result<bool, Self::Error>;
    /// Exchanges a typed password for a session token.
    fn open_session(&self, account: &str, password: &str) -> Result<SessionToken, Self::Error>;
    /// A new token for the same session and end.
    fn swap(&self, token: &str) -> Result<SessionToken, Self::Error>;
    /// Whether the receiver accepts the token's account now.
    fn check_token(&self, token: &str) -> Result<(), Self::Error>;
    /// Ends the token's session.
    fn end_session(&self, token: &str) -> Result<(), Self::Error>;
    /// Ends every session of the account the app is signed in as, with what
    /// signs it in: its token, or its typed password.
    fn end_every_session(&self) -> Result<(), Self::Error>;
    /// Signs the app's requests in with `signer` from now on.
    fn hold(&self, signer: Signer);
    /// Stops signing requests in, answering what signed them in.
    fn release(&self) -> Option<Signer>;
    fn held_account(&self) -> Option<String>;
}

/// Why a remembered sign-in ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignInEnd {
    /// The receiver ended the session: signed out, expired, or ended from
    /// another device.
    Receiver,
    /// Its end has passed on this computer's clock.
    Over,
}

/// What one step of [`RememberedSignInService::step`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RememberedStep {
    Idle,
    /// Signed in with the remembered sign-in.
    SignedIn,
    /// The receiver or the store could not be reached, or the receiver does
    /// not accept the account now; tried again later.
    Waiting,
    /// The remembered sign-in ended and is forgotten. With `sign_out`, the
    /// app was signed in with it and is signed out now.
    Ended {
        end: SignInEnd,
        sign_out: bool,
    },
}

/// How far the start is with the sign-in kept on this computer, while the
/// app is not signed in yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Starting {
    /// The password store has not answered yet.
    Reading,
    /// A kept sign-in was found and is being used.
    SigningIn,
    /// The receiver could not be reached, or does not accept the account
    /// now; tried again later.
    Waiting(SignInProblem),
}

/// What became of "Stay signed in" at a typed sign-in.
#[derive(Debug, Eq, PartialEq)]
pub enum KeptSignIn {
    Kept,
    /// The box was not ticked, or the store cannot keep anything.
    NotAsked,
    /// The receiver offers no session tokens; the password is never kept in
    /// their place.
    NoTokens,
    /// The receiver did not open a session.
    NotOpened(SignInProblem),
    NotSaved(RememberedSignInError),
    /// Nothing was asked to be kept, and an older remembered sign-in could
    /// not be forgotten.
    NotForgotten(RememberedSignInError),
}

/// Tokens of sessions the member left, still to be ended on the receiver.
struct Ending {
    token: Zeroizing<String>,
    ends_at: u64,
    due: u64,
    failures: usize,
}

pub struct RememberedSignInService<A: SignInReceiver> {
    store: Arc<dyn RememberedSignInStore>,
    receiver: Arc<A>,
    /// Store calls and changes of the holder run one at a time.
    calls: Mutex<()>,
    state: Mutex<State>,
}

struct State {
    available: bool,
    /// Whether the receiver offers session tokens, as it last answered.
    offers_tokens: Option<bool>,
    /// The account and end of the sign-in the store keeps, as far as this
    /// run knows; never its token.
    remembered: Option<Remembered>,
    /// When the remembered sign-in is to be tried next.
    due: Option<Due>,
    /// The store keeps a token this run was given, so it needs no swap.
    fresh: bool,
    /// The remembered sign-in ended and the member has not seen it yet.
    notice: bool,
    starting: Option<Starting>,
    /// Counts the member's own sign-ins and sign-outs and every end, so a
    /// try that ran meanwhile changes nothing.
    turn: u64,
    ending: Vec<Ending>,
}

#[derive(Clone)]
struct Remembered {
    account: String,
    ends_at: u64,
}

#[derive(Clone, Copy)]
struct Due {
    at: u64,
    failures: usize,
}

fn retry_after(failures: usize) -> u64 {
    RETRY_AFTER[failures.min(RETRY_AFTER.len() - 1)]
}

fn ended(error: &impl SignInFailure) -> bool {
    error.problem() == SignInProblem::Ended
}

/// An end that did not reach the receiver and is worth another try.
fn try_again(error: &impl SignInFailure) -> bool {
    matches!(
        error.problem(),
        SignInProblem::Unreachable | SignInProblem::Unavailable | SignInProblem::TooManyAttempts
    )
}

impl<A: SignInReceiver> RememberedSignInService<A> {
    /// The first [`Self::step`] signs in with what the store keeps.
    pub fn new(store: Arc<dyn RememberedSignInStore>, receiver: Arc<A>) -> Self {
        Self {
            store,
            receiver,
            calls: Mutex::new(()),
            state: Mutex::new(State {
                available: false,
                offers_tokens: None,
                remembered: None,
                due: Some(Due { at: 0, failures: 0 }),
                fresh: false,
                notice: false,
                starting: Some(Starting::Reading),
                turn: 0,
                ending: Vec::new(),
            }),
        }
    }

    fn calls(&self) -> MutexGuard<'_, ()> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks the store whether it can keep a sign-in now.
    pub fn probe(&self) -> bool {
        let _calls = self.calls();
        let available = self.store.available();
        self.state().available = available;
        available
    }

    /// Whether the store could keep a sign-in when the app last asked.
    pub fn store_ready(&self) -> bool {
        self.state().available
    }

    /// Whether the sign-in form may offer "Stay signed in": the store can
    /// keep a sign-in, and the receiver was not seen without session tokens.
    pub fn can_remember(&self) -> bool {
        let state = self.state();
        state.available && state.offers_tokens != Some(false)
    }

    /// Whether "Sign out of all devices" can be offered: signed in, to a
    /// receiver that offers session tokens.
    pub fn can_sign_out_everywhere(&self) -> bool {
        self.state().offers_tokens == Some(true) && self.receiver.held_account().is_some()
    }

    /// The remembered sign-in ended and the member has not seen it yet.
    pub fn notice(&self) -> bool {
        self.state().notice
    }

    pub fn dismiss_notice(&self) {
        self.state().notice = false;
    }

    /// How far the start is with the kept sign-in; `None` once there is
    /// nothing to wait for.
    pub fn starting(&self) -> Option<Starting> {
        self.state().starting
    }

    /// Makes the next try of a waiting start due now; the start is signing
    /// in again from here. Answers whether one was waiting.
    pub fn try_now(&self) -> bool {
        let mut state = self.state();
        if !matches!(state.starting, Some(Starting::Waiting(_))) {
            return false;
        }
        let Some(due) = &mut state.due else {
            return false;
        };
        due.at = 0;
        state.starting = Some(Starting::SigningIn);
        true
    }

    /// When [`Self::step`] or [`Self::end_due`] has something to do next, in
    /// Unix seconds.
    pub fn next_step_at(&self) -> Option<u64> {
        let state = self.state();
        let over = state
            .remembered
            .as_ref()
            .map(|remembered| remembered.ends_at);
        over.into_iter()
            .chain(state.due.map(|due| due.at))
            .chain(state.ending.iter().map(|ending| ending.due))
            .min()
    }

    /// When the remembered sign-in of `account` ends, in Unix seconds, while
    /// `account` has one.
    pub fn remembered_until(&self, account: &str) -> Option<u64> {
        self.state()
            .remembered
            .as_ref()
            .filter(|remembered| remembered.account == account)
            .map(|remembered| remembered.ends_at)
    }

    /// Signs in with what the member typed. With `stay`, and a receiver that
    /// offers session tokens, the password is exchanged for a token that the
    /// store keeps in place of any other, and the password is dropped;
    /// otherwise the password signs in for this run only and any remembered
    /// sign-in is forgotten. A session left behind is ended on the receiver.
    pub fn sign_in(
        &self,
        account: &str,
        password: Zeroizing<String>,
        stay: bool,
        now: u64,
    ) -> Result<KeptSignIn, A::Error> {
        let account = account.trim();
        let offers_tokens = self.receiver.check_password(account, &password)?;
        self.state().offers_tokens = Some(offers_tokens);
        let asked = stay && self.can_remember();
        let opened = asked.then(|| self.receiver.open_session(account, &password));

        let _calls = self.calls();
        let left = self.leave(now);
        self.end_all(left, now);
        let kept = match opened {
            None if stay && !offers_tokens => KeptSignIn::NoTokens,
            None => KeptSignIn::NotAsked,
            Some(Err(error)) => KeptSignIn::NotOpened(error.problem()),
            Some(Ok(session)) => {
                let sign_in = RememberedSignIn { session, swaps: 0 };
                match self.store.save(&sign_in) {
                    Ok(()) => {
                        let mut state = self.state();
                        state.available = true;
                        state.fresh = true;
                        state.remembered = Some(Remembered {
                            account: sign_in.session.account.clone(),
                            ends_at: sign_in.session.ends_at,
                        });
                        drop(state);
                        self.receiver.hold(Signer::Token(sign_in.session));
                        return Ok(KeptSignIn::Kept);
                    }
                    Err(error) => {
                        if matches!(
                            error,
                            RememberedSignInError::Unavailable | RememberedSignInError::Locked
                        ) {
                            self.state().available = false;
                        }
                        // Never used, so ending it costs the receiver nothing.
                        self.end_later(sign_in.session.token, sign_in.session.ends_at, now);
                        KeptSignIn::NotSaved(error)
                    }
                }
            }
        };
        let kept = match self.store.forget() {
            Err(error) if kept == KeptSignIn::NotAsked => KeptSignIn::NotForgotten(error),
            _ => kept,
        };
        self.receiver.hold(Signer::Password {
            account: account.to_owned(),
            password,
        });
        Ok(kept)
    }

    /// Everything the member leaves at a sign-in or sign-out: the turn moves
    /// on, and the tokens of the sessions held or kept are answered, to be
    /// ended. The caller holds the store.
    fn leave(&self, now: u64) -> Vec<SessionToken> {
        {
            let mut state = self.state();
            state.turn += 1;
            state.due = None;
            state.notice = false;
            state.starting = None;
            state.remembered = None;
            state.fresh = false;
        }
        let mut left = Vec::new();
        if let Some(Signer::Token(session)) = self.receiver.release() {
            left.push(session);
        }
        if let Ok(Some(kept)) = self.store.load()
            && !left
                .iter()
                .any(|session| session.token == kept.session.token)
        {
            left.push(kept.session);
        }
        left.retain(|session| session.ends_at > now);
        left
    }

    fn end_all(&self, left: Vec<SessionToken>, now: u64) {
        for session in left {
            self.end_later(session.token, session.ends_at, now);
        }
    }

    fn end_later(&self, token: Zeroizing<String>, ends_at: u64, now: u64) {
        self.state().ending.push(Ending {
            token,
            ends_at,
            due: now,
            failures: 0,
        });
    }

    /// The member signed out: the remembered sign-in is forgotten at once,
    /// and its session is ended on the receiver by [`Self::end_due`], again
    /// later while there is no connection.
    pub fn sign_out(&self, now: u64) -> Result<(), RememberedSignInError> {
        let _calls = self.calls();
        let left = self.leave(now);
        self.end_all(left, now);
        self.store.forget()
    }

    /// Ends every session of the account on the receiver, then signs out
    /// here. Without an answer from the receiver nothing changes.
    pub fn sign_out_everywhere(&self) -> Result<(), A::Error> {
        if self.receiver.held_account().is_none() {
            return Err(A::Error::sign_in_required());
        }
        self.receiver.end_every_session()?;
        let _calls = self.calls();
        {
            let mut state = self.state();
            state.turn += 1;
            state.due = None;
            state.notice = false;
            state.starting = None;
            state.remembered = None;
            state.fresh = false;
        }
        self.receiver.release();
        // Every session of the account is over, so nothing is left to end.
        let _ = self.store.forget();
        Ok(())
    }

    /// The receiver ended the session the app was signed in with, as a
    /// request in use found, and the receiver port has let go of it: the
    /// remembered sign-in is forgotten and the member is told once. A
    /// sign-in or sign-out the member made in between wins, and then nothing
    /// changes. Answers whether the sign-in ended here; an error means it
    /// ended but the store could not forget it.
    pub fn ended_by_receiver(&self) -> Result<bool, RememberedSignInError> {
        let _calls = self.calls();
        if self.receiver.held_account().is_some() {
            return Ok(false);
        }
        {
            let mut state = self.state();
            if state.remembered.is_none() {
                return Ok(false);
            }
            state.turn += 1;
            state.remembered = None;
            state.fresh = false;
            state.due = None;
            state.starting = None;
            state.notice = true;
        }
        self.store.forget().map(|()| true)
    }

    /// The receiver refused what the app was signed in with, such as a
    /// password changed meanwhile: the app is signed out here. A kept
    /// sign-in stays for the next start.
    pub fn sign_in_refused(&self) {
        let _calls = self.calls();
        if self.receiver.release().is_some() {
            self.state().turn += 1;
        }
    }

    /// One step of the work in the background: at start it swaps the kept
    /// token, keeps the new one and signs in with it, tries again when that
    /// is due, and ends the remembered sign-in once its end has passed.
    pub fn step(&self, now: u64) -> RememberedStep {
        let calls = self.calls();
        let (turn, over, due) = {
            let state = self.state();
            (
                state.turn,
                state
                    .remembered
                    .clone()
                    .filter(|remembered| remembered.ends_at <= now),
                state.due.filter(|due| due.at <= now),
            )
        };
        let held = self.receiver.held_account();
        if let Some(over) = over {
            return self.end(
                SignInEnd::Over,
                held.as_deref() == Some(over.account.as_str()),
            );
        }
        let Some(due) = due else {
            return RememberedStep::Idle;
        };
        if held.is_some() {
            let mut state = self.state();
            state.due = None;
            state.starting = None;
            return RememberedStep::Idle;
        }
        let kept = match self.store.load() {
            Ok(Some(kept)) => kept,
            Ok(None) => {
                let mut state = self.state();
                state.due = None;
                state.starting = None;
                state.remembered = None;
                state.fresh = false;
                return RememberedStep::Idle;
            }
            Err(RememberedSignInError::Unavailable) => {
                let mut state = self.state();
                state.due = None;
                state.starting = None;
                state.available = false;
                return RememberedStep::Idle;
            }
            Err(RememberedSignInError::Locked) => {
                self.state().available = false;
                return self.wait(now, due, None);
            }
            Err(RememberedSignInError::Failed(_)) => return self.wait(now, due, None),
        };
        if kept.session.ends_at <= now {
            return self.end(SignInEnd::Over, false);
        }
        let fresh = {
            let mut state = self.state();
            state.starting = Some(Starting::SigningIn);
            state.fresh
        };
        // The member's own sign-in must not wait for the receiver's answers.
        drop(calls);
        let session = if fresh {
            kept.session
        } else {
            let swapped = self.receiver.swap(&kept.session.token);
            let _calls = self.calls();
            if self.state().turn != turn {
                return RememberedStep::Idle;
            }
            match swapped {
                Ok(next) => {
                    let next = RememberedSignIn {
                        session: next,
                        swaps: kept.swaps.saturating_add(1),
                    };
                    // The new token is used only once it is kept; until then
                    // the receiver accepts the old one, and the next start
                    // swaps the old one again.
                    match self.store.save(&next) {
                        Ok(()) => {
                            self.state().fresh = true;
                            next.session
                        }
                        Err(_) => kept.session,
                    }
                }
                Err(error) if ended(&error) => return self.end(SignInEnd::Receiver, false),
                Err(error) => return self.wait(now, due, Some(error.problem())),
            }
        };
        let answer = self.receiver.check_token(&session.token);
        let _calls = self.calls();
        if self.state().turn != turn {
            return RememberedStep::Idle;
        }
        match answer {
            Ok(()) => {
                {
                    let mut state = self.state();
                    state.due = None;
                    state.starting = None;
                    state.available = true;
                    state.offers_tokens = Some(true);
                    state.remembered = Some(Remembered {
                        account: session.account.clone(),
                        ends_at: session.ends_at,
                    });
                }
                self.receiver.hold(Signer::Token(session));
                RememberedStep::SignedIn
            }
            Err(error) if ended(&error) => self.end(SignInEnd::Receiver, false),
            Err(error) => self.wait(now, due, Some(error.problem())),
        }
    }

    /// Ends on the receiver the sessions the member left whose try is due.
    /// Answers how many are still to be ended.
    pub fn end_due(&self, now: u64) -> usize {
        let due: Vec<Ending> = {
            let mut state = self.state();
            state.ending.retain(|ending| ending.ends_at > now);
            let (due, later) = std::mem::take(&mut state.ending)
                .into_iter()
                .partition(|ending| ending.due <= now);
            state.ending = later;
            due
        };
        let mut again = Vec::new();
        for mut ending in due {
            match self.receiver.end_session(&ending.token) {
                Err(error) if try_again(&error) => {
                    ending.due = now + retry_after(ending.failures);
                    ending.failures += 1;
                    again.push(ending);
                }
                _ => {}
            }
        }
        let mut state = self.state();
        state.ending.extend(again);
        state.ending.len()
    }

    /// Forgets the remembered sign-in for `end`. The caller holds the store.
    fn end(&self, end: SignInEnd, sign_out: bool) -> RememberedStep {
        {
            let mut state = self.state();
            state.turn += 1;
            state.remembered = None;
            state.fresh = false;
            state.due = None;
            state.starting = None;
            state.notice = true;
        }
        if sign_out {
            self.receiver.release();
        }
        let _ = self.store.forget();
        RememberedStep::Ended { end, sign_out }
    }

    /// Tries again later. `problem` is the receiver's answer that the start
    /// waits for; a store that cannot be read leaves the form to the member.
    fn wait(&self, now: u64, due: Due, problem: Option<SignInProblem>) -> RememberedStep {
        let mut state = self.state();
        state.due = Some(Due {
            at: now + retry_after(due.failures),
            failures: due.failures + 1,
        });
        state.starting = problem.map(Starting::Waiting);
        RememberedStep::Waiting
    }
}

#[cfg(test)]
mod tests;
