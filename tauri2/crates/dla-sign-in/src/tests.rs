use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use thiserror::Error;
use zeroize::Zeroizing;

use super::*;

const NOW: u64 = 1_800_000_000;
const ENDS: u64 = NOW + 14 * 24 * 60 * 60;
const PASSWORD: &str = "correct-horse-7319";

type Log = Arc<Mutex<Vec<String>>>;

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

#[derive(Debug, Error)]
#[error("the receiver said no")]
struct Refusal(SignInProblem);

impl SignInFailure for Refusal {
    fn problem(&self) -> SignInProblem {
        self.0
    }

    fn sign_in_required() -> Self {
        Self(SignInProblem::SignInRequired)
    }
}

struct FakeStore {
    log: Log,
    available: Mutex<bool>,
    fail_save: Mutex<bool>,
    load_error: Mutex<Option<RememberedSignInError>>,
    kept: Mutex<Option<(String, String, u64, u32)>>,
}

impl FakeStore {
    fn new(log: &Log) -> Arc<Self> {
        Arc::new(Self {
            log: Arc::clone(log),
            available: Mutex::new(true),
            fail_save: Mutex::new(false),
            load_error: Mutex::new(None),
            kept: Mutex::new(None),
        })
    }

    fn holding(log: &Log, token: &str, ends_at: u64) -> Arc<Self> {
        let store = Self::new(log);
        *store.kept.lock().unwrap() = Some(("member".to_owned(), token.to_owned(), ends_at, 0));
        store
    }

    fn token(&self) -> Option<String> {
        self.kept
            .lock()
            .unwrap()
            .as_ref()
            .map(|kept| kept.1.clone())
    }
}

impl RememberedSignInStore for FakeStore {
    fn available(&self) -> bool {
        *self.available.lock().unwrap()
    }

    fn save(&self, sign_in: &RememberedSignIn) -> Result<(), RememberedSignInError> {
        if *self.fail_save.lock().unwrap() {
            return Err(RememberedSignInError::Failed("disk full".to_owned()));
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("save {}", sign_in.session.token.as_str()));
        *self.kept.lock().unwrap() = Some((
            sign_in.session.account.clone(),
            sign_in.session.token.as_str().to_owned(),
            sign_in.session.ends_at,
            sign_in.swaps,
        ));
        Ok(())
    }

    fn load(&self) -> Result<Option<RememberedSignIn>, RememberedSignInError> {
        if let Some(error) = self.load_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(self
            .kept
            .lock()
            .unwrap()
            .clone()
            .map(|(account, token, ends_at, swaps)| RememberedSignIn {
                session: SessionToken {
                    account,
                    token: Zeroizing::new(token),
                    ends_at,
                },
                swaps,
            }))
    }

    fn forget(&self) -> Result<(), RememberedSignInError> {
        self.log.lock().unwrap().push("forget".to_owned());
        *self.kept.lock().unwrap() = None;
        Ok(())
    }
}

type During = Box<dyn FnOnce() + Send>;

/// The receiver's answers, scripted per request; what is not scripted is
/// accepted.
struct FakeReceiver {
    log: Log,
    offers_tokens: bool,
    answers: Mutex<HashMap<&'static str, Vec<SignInProblem>>>,
    issued: Mutex<u32>,
    held: Mutex<Option<Signer>>,
    during_swap: Mutex<Option<During>>,
}

impl FakeReceiver {
    fn new(log: &Log, offers_tokens: bool) -> Arc<Self> {
        Arc::new(Self {
            log: Arc::clone(log),
            offers_tokens,
            answers: Mutex::new(HashMap::new()),
            issued: Mutex::new(0),
            held: Mutex::new(None),
            during_swap: Mutex::new(None),
        })
    }

    fn refuse(&self, request: &'static str, problems: &[SignInProblem]) {
        self.answers
            .lock()
            .unwrap()
            .entry(request)
            .or_default()
            .extend_from_slice(problems);
    }

    fn answer(&self, request: &'static str, subject: &str) -> Result<(), Refusal> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{request} {subject}"));
        let problem = self
            .answers
            .lock()
            .unwrap()
            .get_mut(request)
            .filter(|queued| !queued.is_empty())
            .map(|queued| queued.remove(0));
        match problem {
            Some(problem) => Err(Refusal(problem)),
            None => Ok(()),
        }
    }

    fn issue(&self) -> SessionToken {
        let mut issued = self.issued.lock().unwrap();
        *issued += 1;
        SessionToken {
            account: "member".to_owned(),
            token: Zeroizing::new(format!("token-{issued}")),
            ends_at: ENDS,
        }
    }

    fn held(&self) -> Option<String> {
        self.held
            .lock()
            .unwrap()
            .as_ref()
            .map(|signer| match signer {
                Signer::Password { account, password } => {
                    format!("password {account} {}", **password)
                }
                Signer::Token(session) => format!("token {}", *session.token),
            })
    }
}

impl SignInReceiver for FakeReceiver {
    type Error = Refusal;

    fn check_password(&self, account: &str, password: &str) -> Result<bool, Refusal> {
        if password != PASSWORD {
            self.log
                .lock()
                .unwrap()
                .push(format!("check_password {account}"));
            return Err(Refusal(SignInProblem::Credentials));
        }
        self.answer("check_password", account)
            .map(|()| self.offers_tokens)
    }

    fn open_session(&self, account: &str, _password: &str) -> Result<SessionToken, Refusal> {
        self.answer("open_session", account).map(|()| self.issue())
    }

    fn swap(&self, token: &str) -> Result<SessionToken, Refusal> {
        let during = self.during_swap.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        self.answer("swap", token).map(|()| self.issue())
    }

    fn check_token(&self, token: &str) -> Result<(), Refusal> {
        self.answer("check_token", token)
    }

    fn end_session(&self, token: &str) -> Result<(), Refusal> {
        self.answer("end_session", token)
    }

    fn end_every_session(&self) -> Result<(), Refusal> {
        let signer = self.held().unwrap_or_default();
        self.answer("end_every_session", &signer)
    }

    fn hold(&self, signer: Signer) {
        *self.held.lock().unwrap() = Some(signer);
    }

    fn release(&self) -> Option<Signer> {
        self.held.lock().unwrap().take()
    }

    fn held_account(&self) -> Option<String> {
        self.held
            .lock()
            .unwrap()
            .as_ref()
            .map(|signer| signer.account().to_owned())
    }
}

type Service = RememberedSignInService<FakeReceiver>;

fn start(store: &Arc<FakeStore>, receiver: &Arc<FakeReceiver>) -> Arc<Service> {
    let service = Arc::new(RememberedSignInService::new(
        Arc::clone(store) as Arc<dyn RememberedSignInStore>,
        Arc::clone(receiver),
    ));
    service.probe();
    service
}

fn password() -> Zeroizing<String> {
    Zeroizing::new(PASSWORD.to_owned())
}

#[test]
fn a_ticked_sign_in_keeps_only_the_token_and_signs_in_with_it() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(
        service.sign_in(" member ", password(), true, NOW).unwrap(),
        KeptSignIn::Kept
    );

    assert_eq!(
        entries(&log),
        [
            "check_password member",
            "open_session member",
            "save token-1"
        ]
    );
    assert_eq!(receiver.held().as_deref(), Some("token token-1"));
    assert_eq!(service.remembered_until("member"), Some(ENDS));
    assert!(service.can_sign_out_everywhere());
    assert_eq!(service.starting(), None);
    let kept = store.kept.lock().unwrap().clone().unwrap();
    assert_eq!(kept, ("member".to_owned(), "token-1".to_owned(), ENDS, 0));
}

#[test]
fn a_sign_in_without_the_tick_signs_in_for_this_run_and_ends_the_kept_one() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(
        service.sign_in("member", password(), false, NOW).unwrap(),
        KeptSignIn::NotAsked
    );

    assert_eq!(store.token(), None);
    assert_eq!(
        receiver.held().as_deref(),
        Some(format!("password member {PASSWORD}").as_str())
    );
    assert_eq!(service.remembered_until("member"), None);
    assert_eq!(service.end_due(NOW), 0);
    assert!(entries(&log).contains(&"end_session token-old".to_owned()));
    assert!(
        !entries(&log)
            .iter()
            .any(|entry| entry.starts_with("open_session"))
    );
}

#[test]
fn a_wrong_password_changes_nothing() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    let error = service
        .sign_in("member", Zeroizing::new("wrong".into()), true, NOW)
        .unwrap_err();

    assert_eq!(error.problem(), SignInProblem::Credentials);
    assert_eq!(store.token().as_deref(), Some("token-old"));
    assert_eq!(receiver.held(), None);
}

#[test]
fn a_receiver_without_tokens_never_gets_the_password_kept() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    let receiver = FakeReceiver::new(&log, false);
    let service = start(&store, &receiver);
    assert!(service.can_remember());

    assert_eq!(
        service.sign_in("member", password(), true, NOW).unwrap(),
        KeptSignIn::NoTokens
    );

    assert_eq!(store.token(), None);
    assert!(!entries(&log).iter().any(|entry| entry.starts_with("save")));
    assert!(
        !entries(&log)
            .iter()
            .any(|entry| entry.starts_with("open_session"))
    );
    assert!(receiver.held().unwrap().starts_with("password member"));
    assert!(!service.can_remember());
    assert!(!service.can_sign_out_everywhere());
}

#[test]
fn a_session_the_receiver_does_not_open_leaves_the_password_for_this_run() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    let receiver = FakeReceiver::new(&log, true);
    receiver.refuse("open_session", &[SignInProblem::Unavailable]);
    let service = start(&store, &receiver);

    assert_eq!(
        service.sign_in("member", password(), true, NOW).unwrap(),
        KeptSignIn::NotOpened(SignInProblem::Unavailable)
    );

    assert!(receiver.held().unwrap().starts_with("password member"));
    assert_eq!(store.token(), None);
}

#[test]
fn a_token_the_store_cannot_keep_is_ended_and_the_password_signs_in_for_this_run() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    *store.fail_save.lock().unwrap() = true;
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert!(matches!(
        service.sign_in("member", password(), true, NOW).unwrap(),
        KeptSignIn::NotSaved(_)
    ));

    assert!(receiver.held().unwrap().starts_with("password member"));
    assert_eq!(service.end_due(NOW), 0);
    assert!(entries(&log).contains(&"end_session token-1".to_owned()));
}

#[test]
fn a_start_swaps_the_kept_token_keeps_the_new_one_and_only_then_uses_it() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.starting(), Some(Starting::Reading));
    let seen = Arc::clone(&service);
    let during = Arc::new(Mutex::new(None));
    let during_seen = Arc::clone(&during);
    *receiver.during_swap.lock().unwrap() = Some(Box::new(move || {
        *during_seen.lock().unwrap() = seen.starting();
    }));

    assert_eq!(service.step(NOW), RememberedStep::SignedIn);

    assert_eq!(*during.lock().unwrap(), Some(Starting::SigningIn));
    assert_eq!(
        entries(&log),
        ["swap token-old", "save token-1", "check_token token-1"]
    );
    assert_eq!(receiver.held().as_deref(), Some("token token-1"));
    assert_eq!(store.kept.lock().unwrap().as_ref().unwrap().3, 1);
    assert_eq!(service.remembered_until("member"), Some(ENDS));
    assert_eq!(service.starting(), None);
    assert_eq!(service.step(NOW + 1), RememberedStep::Idle);
}

#[test]
fn a_start_without_a_kept_sign_in_leaves_the_form_to_the_member() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.starting(), Some(Starting::Reading));

    assert_eq!(service.step(NOW), RememberedStep::Idle);

    assert_eq!(service.starting(), None);
    assert_eq!(service.next_step_at(), None);
    assert!(entries(&log).is_empty());
}

#[test]
fn a_new_token_the_store_cannot_keep_is_never_used() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    *store.fail_save.lock().unwrap() = true;
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(service.step(NOW), RememberedStep::SignedIn);

    assert_eq!(entries(&log), ["swap token-old", "check_token token-old"]);
    assert_eq!(receiver.held().as_deref(), Some("token token-old"));
    assert_eq!(store.token().as_deref(), Some("token-old"));
}

#[test]
fn an_ended_session_is_forgotten_and_told_once() {
    for request in ["swap", "check_token"] {
        let log = Log::default();
        let store = FakeStore::holding(&log, "token-old", ENDS);
        let receiver = FakeReceiver::new(&log, true);
        receiver.refuse(request, &[SignInProblem::Ended]);
        let service = start(&store, &receiver);

        assert_eq!(
            service.step(NOW),
            RememberedStep::Ended {
                end: SignInEnd::Receiver,
                sign_out: false
            },
            "{request}"
        );

        assert_eq!(store.token(), None);
        assert_eq!(receiver.held(), None);
        assert_eq!(service.starting(), None);
        assert!(service.notice());
        service.dismiss_notice();
        assert!(!service.notice());
        assert_eq!(service.next_step_at(), None);
    }
}

#[test]
fn a_refusal_or_no_answer_keeps_the_token_and_tries_again_later() {
    for problem in [
        SignInProblem::Refused,
        SignInProblem::Unavailable,
        SignInProblem::TooManyAttempts,
        SignInProblem::Unreachable,
    ] {
        let log = Log::default();
        let store = FakeStore::holding(&log, "token-old", ENDS);
        let receiver = FakeReceiver::new(&log, true);
        receiver.refuse("check_token", &[problem; 4]);
        let service = start(&store, &receiver);

        let mut now = NOW;
        for wait in [120, 300, 900, 1800] {
            assert_eq!(service.step(now), RememberedStep::Waiting, "{problem:?}");
            assert_eq!(service.starting(), Some(Starting::Waiting(problem)));
            assert_eq!(service.next_step_at(), Some(now + wait));
            assert_eq!(service.step(now + wait - 1), RememberedStep::Idle);
            now += wait;
        }
        assert!(store.token().is_some());
        assert!(!service.notice());

        assert_eq!(service.step(now), RememberedStep::SignedIn, "{problem:?}");
        assert!(receiver.held().unwrap().starts_with("token "));
        assert_eq!(service.starting(), None);
        assert!(
            !entries(&log).iter().any(|entry| entry == "forget"),
            "{problem:?}"
        );
        // The token swapped at the first try is kept, so later tries use it.
        assert_eq!(
            entries(&log)
                .iter()
                .filter(|entry| entry.starts_with("swap"))
                .count(),
            1
        );
    }
}

#[test]
fn trying_again_now_makes_the_waiting_start_due_and_keeps_the_schedule() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    receiver.refuse("swap", &[SignInProblem::Refused, SignInProblem::Refused]);
    let service = start(&store, &receiver);
    assert!(!service.try_now());

    assert_eq!(service.step(NOW), RememberedStep::Waiting);
    assert!(service.try_now());
    assert_eq!(service.starting(), Some(Starting::SigningIn));
    assert!(!service.try_now());
    assert_eq!(service.next_step_at(), Some(0));
    assert_eq!(service.step(NOW + 10), RememberedStep::Waiting);
    assert_eq!(
        service.starting(),
        Some(Starting::Waiting(SignInProblem::Refused))
    );
    assert_eq!(service.next_step_at(), Some(NOW + 10 + 300));
    assert!(service.try_now());
    assert_eq!(service.step(NOW + 20), RememberedStep::SignedIn);
    assert!(!service.try_now());
}

#[test]
fn a_store_that_cannot_be_read_leaves_the_form_to_the_member_and_is_tried_again() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    *store.load_error.lock().unwrap() = Some(RememberedSignInError::Failed("busy".into()));
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(service.step(NOW), RememberedStep::Waiting);

    assert_eq!(service.starting(), None);
    assert!(!service.try_now());
    *store.load_error.lock().unwrap() = None;
    assert_eq!(service.step(NOW + 120), RememberedStep::SignedIn);
}

#[test]
fn a_swap_without_an_answer_swaps_the_same_token_again() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    receiver.refuse("swap", &[SignInProblem::Unreachable]);
    let service = start(&store, &receiver);

    assert_eq!(service.step(NOW), RememberedStep::Waiting);
    assert_eq!(
        service.starting(),
        Some(Starting::Waiting(SignInProblem::Unreachable))
    );
    assert_eq!(service.step(NOW + 120), RememberedStep::SignedIn);

    assert_eq!(
        entries(&log),
        [
            "swap token-old",
            "swap token-old",
            "save token-1",
            "check_token token-1"
        ]
    );
}

#[test]
fn the_members_own_sign_in_during_a_swap_wins() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    let typed = Arc::clone(&service);
    *receiver.during_swap.lock().unwrap() = Some(Box::new(move || {
        typed.sign_in("member", password(), false, NOW).unwrap();
    }));

    assert_eq!(service.step(NOW), RememberedStep::Idle);

    assert!(receiver.held().unwrap().starts_with("password member"));
    assert_eq!(store.token(), None);
    assert_eq!(service.starting(), None);
    assert!(
        !entries(&log)
            .iter()
            .any(|entry| entry.starts_with("check_token"))
    );
}

#[test]
fn the_members_own_sign_in_while_the_start_waits_wins() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    receiver.refuse("swap", &[SignInProblem::Refused]);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::Waiting);

    service.sign_in("member", password(), true, NOW).unwrap();

    assert_eq!(service.starting(), None);
    assert!(!service.try_now());
    assert_eq!(receiver.held().as_deref(), Some("token token-1"));
    assert_eq!(service.step(NOW + 120), RememberedStep::Idle);
}

#[test]
fn the_end_on_this_computers_clock_signs_out() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    assert_eq!(service.next_step_at(), Some(ENDS));

    assert_eq!(service.step(ENDS - 1), RememberedStep::Idle);
    assert_eq!(
        service.step(ENDS),
        RememberedStep::Ended {
            end: SignInEnd::Over,
            sign_out: true
        }
    );
    assert_eq!(receiver.held(), None);
    assert_eq!(store.token(), None);
}

#[test]
fn a_kept_sign_in_past_its_end_is_forgotten_unsent() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", NOW);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(
        service.step(NOW),
        RememberedStep::Ended {
            end: SignInEnd::Over,
            sign_out: false
        }
    );
    assert_eq!(entries(&log), ["forget"]);
    assert_eq!(service.starting(), None);
    assert!(service.notice());
}

#[test]
fn signing_out_forgets_at_once_and_ends_the_session_once_the_receiver_answers() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    receiver.refuse(
        "end_session",
        &[SignInProblem::Unreachable, SignInProblem::Unavailable],
    );

    service.sign_out(NOW).unwrap();

    assert_eq!(store.token(), None);
    assert_eq!(receiver.held(), None);
    assert!(!service.notice());
    assert_eq!(service.end_due(NOW), 1);
    assert_eq!(service.next_step_at(), Some(NOW + 120));
    assert_eq!(service.end_due(NOW + 119), 1);
    assert_eq!(service.end_due(NOW + 120), 1);
    assert_eq!(service.next_step_at(), Some(NOW + 420));
    assert_eq!(service.end_due(NOW + 420), 0);
    assert_eq!(
        entries(&log)
            .iter()
            .filter(|entry| *entry == "end_session token-1")
            .count(),
        3
    );
}

#[test]
fn a_session_that_ended_meanwhile_is_not_ended_again() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    receiver.refuse("end_session", &[SignInProblem::Ended]);
    service.sign_out(NOW).unwrap();
    assert_eq!(service.end_due(NOW), 0);

    let store = FakeStore::holding(&log, "token-late", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    receiver.refuse("end_session", &[SignInProblem::Unreachable]);
    let service = start(&store, &receiver);
    service.sign_out(NOW).unwrap();
    assert_eq!(service.end_due(NOW), 1);
    assert_eq!(service.end_due(ENDS), 0);
}

#[test]
fn signing_out_everywhere_changes_nothing_without_an_answer() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    receiver.refuse("end_every_session", &[SignInProblem::Unreachable]);

    assert!(service.sign_out_everywhere().is_err());
    assert_eq!(receiver.held().as_deref(), Some("token token-1"));
    assert_eq!(store.token().as_deref(), Some("token-1"));

    service.sign_out_everywhere().unwrap();
    assert_eq!(receiver.held(), None);
    assert_eq!(store.token(), None);
    assert_eq!(service.end_due(NOW), 0);
    assert_eq!(
        entries(&log)
            .iter()
            .filter(|entry| entry.starts_with("end_every_session token token-1"))
            .count(),
        2
    );
}

#[test]
fn signing_out_everywhere_works_with_the_password_too() {
    let log = Log::default();
    let store = FakeStore::new(&log);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(
        service.sign_out_everywhere().unwrap_err().problem(),
        SignInProblem::SignInRequired
    );
    service.sign_in("member", password(), false, NOW).unwrap();
    assert!(service.can_sign_out_everywhere());

    service.sign_out_everywhere().unwrap();

    assert_eq!(receiver.held(), None);
    assert!(entries(&log).contains(&format!("end_every_session password member {PASSWORD}")));
}

#[test]
fn a_session_the_receiver_ended_in_use_is_forgotten_and_told() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    // The client lets go of a session the receiver ended before it tells.
    receiver.release();

    assert!(service.ended_by_receiver().unwrap());

    assert_eq!(receiver.held(), None);
    assert_eq!(store.token(), None);
    assert!(service.notice());
    assert_eq!(service.remembered_until("member"), None);
}

#[test]
fn an_end_heard_after_the_member_signed_in_again_changes_nothing() {
    for stay in [true, false] {
        let log = Log::default();
        let store = FakeStore::holding(&log, "token-old", ENDS);
        let receiver = FakeReceiver::new(&log, true);
        let service = start(&store, &receiver);
        assert_eq!(service.step(NOW), RememberedStep::SignedIn);
        receiver.release();
        service.sign_in("member", password(), stay, NOW).unwrap();
        let (held, kept) = (receiver.held(), store.token());

        assert!(!service.ended_by_receiver().unwrap());

        assert_eq!(receiver.held(), held, "stay {stay}");
        assert!(receiver.held().is_some(), "stay {stay}");
        assert_eq!(store.token(), kept, "stay {stay}");
        assert!(!service.notice(), "stay {stay}");
        if stay {
            assert_eq!(kept.as_deref(), Some("token-2"));
            assert_eq!(service.remembered_until("member"), Some(ENDS));
        }
    }
}

#[test]
fn an_end_heard_after_the_member_signed_out_tells_nothing() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);
    receiver.release();
    service.sign_out(NOW).unwrap();

    assert!(!service.ended_by_receiver().unwrap());

    assert!(!service.notice());
}

#[test]
fn a_refused_sign_in_signs_out_here_and_keeps_the_kept_one() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::SignedIn);

    service.sign_in_refused();

    assert_eq!(receiver.held(), None);
    assert_eq!(store.token().as_deref(), Some("token-1"));
}

#[test]
fn a_locked_store_is_tried_again_and_a_missing_one_is_not() {
    let log = Log::default();
    let store = FakeStore::holding(&log, "token-old", ENDS);
    *store.load_error.lock().unwrap() = Some(RememberedSignInError::Locked);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);

    assert_eq!(service.step(NOW), RememberedStep::Waiting);
    assert!(!service.store_ready());
    assert_eq!(service.starting(), None);
    *store.load_error.lock().unwrap() = None;
    assert!(service.probe());
    assert_eq!(service.step(NOW + 120), RememberedStep::SignedIn);

    let store = FakeStore::holding(&log, "token-old", ENDS);
    *store.load_error.lock().unwrap() = Some(RememberedSignInError::Unavailable);
    let receiver = FakeReceiver::new(&log, true);
    let service = start(&store, &receiver);
    assert_eq!(service.step(NOW), RememberedStep::Idle);
    assert_eq!(service.next_step_at(), None);
    assert_eq!(service.starting(), None);
}

#[test]
fn no_debug_output_carries_a_secret() {
    let session = SessionToken {
        account: "member".to_owned(),
        token: Zeroizing::new("token-secret".to_owned()),
        ends_at: ENDS,
    };
    let password = Signer::Password {
        account: "member".to_owned(),
        password: Zeroizing::new(PASSWORD.to_owned()),
    };
    for text in [
        format!("{session:?}"),
        format!("{password:?}"),
        format!("{:?}", Signer::Token(session)),
    ] {
        assert!(!text.contains("token-secret"), "{text}");
        assert!(!text.contains(PASSWORD), "{text}");
    }
}
