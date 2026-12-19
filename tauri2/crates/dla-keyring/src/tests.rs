use std::sync::{Arc, Mutex};

use super::*;

const TOKEN: &str = "dla1.AAAAAAAAAAAAAAAAAAAAAA.BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
const ENDS: u64 = 1_800_000_000;

/// A stand-in for the platform's store, never the real one.
#[derive(Clone, Default)]
struct FakeKeyring {
    entries: Arc<Mutex<Vec<Vec<u8>>>>,
    locked: Arc<Mutex<bool>>,
}

impl FakeKeyring {
    fn entries(&self) -> Vec<Vec<u8>> {
        self.entries.lock().unwrap().clone()
    }

    fn lock(&self, locked: bool) {
        *self.locked.lock().unwrap() = locked;
    }

    fn is_locked(&self) -> bool {
        *self.locked.lock().unwrap()
    }
}

impl Keyring for FakeKeyring {
    fn available(&self) -> bool {
        !self.is_locked()
    }

    fn write(&self, _account: &str, entry: &[u8]) -> Result<(), RememberedSignInError> {
        if self.is_locked() {
            return Err(RememberedSignInError::Locked);
        }
        *self.entries.lock().unwrap() = vec![entry.to_vec()];
        Ok(())
    }

    fn read(&self) -> Result<Vec<Zeroizing<Vec<u8>>>, RememberedSignInError> {
        let entries = self.entries();
        if self.is_locked() && !entries.is_empty() {
            return Err(RememberedSignInError::Locked);
        }
        Ok(entries.into_iter().map(Zeroizing::new).collect())
    }

    fn delete(&self) -> Result<(), RememberedSignInError> {
        if self.is_locked() && !self.entries().is_empty() {
            return Err(RememberedSignInError::Locked);
        }
        self.entries.lock().unwrap().clear();
        Ok(())
    }
}

fn store(folder: &tempfile::TempDir) -> (SystemPasswordStore, FakeKeyring) {
    let keyring = FakeKeyring::default();
    let store = SystemPasswordStore {
        keyring: Box::new(keyring.clone()),
        forgotten: folder.path().join("delivery").join("forget-sign-in"),
    };
    (store, keyring)
}

fn sign_in(account: &str, token: &str, ends_at: u64, swaps: u32) -> RememberedSignIn {
    RememberedSignIn {
        session: SessionToken {
            account: account.to_owned(),
            token: Zeroizing::new(token.to_owned()),
            ends_at,
        },
        swaps,
    }
}

fn loaded(store: &SystemPasswordStore) -> Option<(String, String, u64, u32)> {
    store.load().unwrap().map(|sign_in| {
        (
            sign_in.session.account,
            sign_in.session.token.as_str().to_owned(),
            sign_in.session.ends_at,
            sign_in.swaps,
        )
    })
}

#[test]
fn keeps_and_reads_back_a_token_and_its_end() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);

    store.save(&sign_in("member", TOKEN, ENDS, 3)).unwrap();

    assert_eq!(
        keyring.entries(),
        [format!("dla-sign-in 2\n{ENDS}\n3\nmember\n{TOKEN}").into_bytes()]
    );
    assert_eq!(
        loaded(&store),
        Some(("member".to_owned(), TOKEN.to_owned(), ENDS, 3))
    );
}

#[test]
fn refuses_what_it_could_not_read_back() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);

    for account in ["", "two\nlines", "carriage\rreturn"] {
        assert!(store.save(&sign_in(account, TOKEN, ENDS, 0)).is_err());
    }
    for token in ["", "two\nlines", "carriage\rreturn"] {
        assert!(store.save(&sign_in("member", token, ENDS, 0)).is_err());
    }
    assert!(keyring.entries().is_empty());
}

#[test]
fn an_entry_of_another_format_is_deleted_unread() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    *keyring.entries.lock().unwrap() =
        vec![format!("dla-sign-in 1\n{ENDS}\nmember\nthe password").into_bytes()];

    assert_eq!(loaded(&store), None);
    assert!(keyring.entries().is_empty());

    *keyring.entries.lock().unwrap() = vec![
        format!("dla-sign-in 2\n{ENDS}\n0\nmember\n{TOKEN}").into_bytes(),
        format!("dla-sign-in 1\n{ENDS}\nmember\nthe password").into_bytes(),
    ];
    assert_eq!(loaded(&store), None);
    assert!(keyring.entries().is_empty());
}

#[test]
fn deletes_an_entry_it_cannot_read() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    for entry in [
        b"dla-sign-in 9\n1\n0\nmember\ntoken".to_vec(),
        b"dla-sign-in 2\nnot a time\n0\nmember\ntoken".to_vec(),
        b"dla-sign-in 2\n1\nmany\nmember\ntoken".to_vec(),
        b"dla-sign-in 2\n1\n0\nmember".to_vec(),
        b"dla-sign-in 2\n1\n0\nmember\ntoken\nmore".to_vec(),
        vec![0xff, 0xfe, 0x00],
    ] {
        *keyring.entries.lock().unwrap() = vec![entry];

        assert_eq!(loaded(&store), None);
        assert!(keyring.entries().is_empty());
    }
}

#[test]
fn reads_the_newest_of_several_copies() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    *keyring.entries.lock().unwrap() = vec![
        format!("dla-sign-in 2\n{ENDS}\n4\nmember\nswapped-four").into_bytes(),
        format!("dla-sign-in 2\n{ENDS}\n5\nmember\nswapped-five").into_bytes(),
        format!("dla-sign-in 2\n{}\n9\nmember\nolder-session", ENDS - 60).into_bytes(),
    ];

    assert_eq!(
        loaded(&store),
        Some(("member".to_owned(), "swapped-five".to_owned(), ENDS, 5))
    );
}

#[test]
fn a_sign_in_forgotten_while_the_store_is_locked_is_never_loaded_again() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    store.save(&sign_in("member", TOKEN, ENDS, 0)).unwrap();
    keyring.lock(true);

    store.forget().unwrap();

    assert!(store.forgotten.exists());
    assert_eq!(fs::read(&store.forgotten).unwrap(), b"");
    assert_eq!(keyring.entries().len(), 1);
    assert_eq!(loaded(&store), None);
    assert_eq!(keyring.entries().len(), 1);

    keyring.lock(false);
    assert_eq!(loaded(&store), None);
    assert!(keyring.entries().is_empty());
    assert!(!store.forgotten.exists());
}

#[test]
fn a_new_sign_in_kept_after_a_failed_deletion_is_loaded() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    store.save(&sign_in("member", TOKEN, ENDS, 0)).unwrap();
    keyring.lock(true);
    store.forget().unwrap();
    keyring.lock(false);

    store
        .save(&sign_in("second", "other-token", ENDS + 60, 0))
        .unwrap();

    assert!(!store.forgotten.exists());
    assert_eq!(
        loaded(&store),
        Some(("second".to_owned(), "other-token".to_owned(), ENDS + 60, 0))
    );
}

#[test]
fn a_locked_store_is_neither_offered_nor_read() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    store.save(&sign_in("member", TOKEN, ENDS, 0)).unwrap();
    keyring.lock(true);

    assert!(!store.available());
    assert_eq!(store.load().unwrap_err(), RememberedSignInError::Locked);
    assert_eq!(
        store.save(&sign_in("member", TOKEN, ENDS, 1)),
        Err(RememberedSignInError::Locked)
    );
}

#[test]
fn neither_errors_nor_debug_output_carry_the_token() {
    let folder = tempfile::tempdir().unwrap();
    let (store, keyring) = store(&folder);
    keyring.lock(true);
    let errors = [
        store.save(&sign_in("member", TOKEN, ENDS, 0)).unwrap_err(),
        store
            .save(&sign_in("two\nlines", TOKEN, ENDS, 0))
            .unwrap_err(),
    ];
    for error in errors {
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains(TOKEN), "{text}");
        }
    }
    let debug = format!("{:?}", sign_in("member", TOKEN, ENDS, 0));
    assert!(!debug.contains(TOKEN), "{debug}");
}

#[test]
fn the_memory_store_keeps_one_sign_in_for_this_run_only() {
    let store = MemoryPasswordStore::default();
    assert!(store.available());
    assert!(store.load().unwrap().is_none());

    store.save(&sign_in("member", TOKEN, ENDS, 0)).unwrap();
    store
        .save(&sign_in("member", "swapped-token", ENDS, 1))
        .unwrap();

    let kept = store.load().unwrap().unwrap();
    assert_eq!(
        (
            kept.session.token.as_str(),
            kept.session.ends_at,
            kept.swaps
        ),
        ("swapped-token", ENDS, 1)
    );
    assert!(store.save(&sign_in("two\nlines", TOKEN, ENDS, 0)).is_err());
    store.forget().unwrap();
    assert!(store.load().unwrap().is_none());
}
