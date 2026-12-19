//! Keeps the remembered sign-in in the system's password store: the Secret
//! Service on Linux (GNOME Keyring, KWallet), Credential Manager on Windows.
//! It holds the receiver's session token, never the password. Without such
//! a store nothing is kept; there is no fallback to a file.

use std::{
    fs, io,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
};

use dla_sign_in::{RememberedSignIn, RememberedSignInError, RememberedSignInStore, SessionToken};
use zeroize::Zeroizing;

#[cfg(windows)]
mod credential_manager;
#[cfg(target_os = "linux")]
mod secret_service_keyring;

/// The first line of a kept entry. An entry of any other format is deleted
/// unread.
const FORMAT: &str = "dla-sign-in 2";

/// The app's one entry in the platform's password store.
trait Keyring: Send + Sync {
    /// Whether an entry can be written now without asking the member, such
    /// as to open a locked store.
    fn available(&self) -> bool;
    fn write(&self, account: &str, entry: &[u8]) -> Result<(), RememberedSignInError>;
    /// Every copy that can be read without asking the member; `Locked` when
    /// there are copies but none of them can.
    fn read(&self) -> Result<Vec<Zeroizing<Vec<u8>>>, RememberedSignInError>;
    /// Deletes every copy; `Locked` when one cannot be deleted without asking
    /// the member.
    fn delete(&self) -> Result<(), RememberedSignInError>;
}

pub struct SystemPasswordStore {
    keyring: Box<dyn Keyring>,
    /// Written when a forgotten sign-in could not be deleted yet, such as
    /// from a locked store. While it exists nothing is loaded, and each load
    /// tries the deletion again. It holds nothing.
    forgotten: PathBuf,
}

impl SystemPasswordStore {
    /// `identifier` is the app's own identifier from its configuration and
    /// names the entry; `label` is how the store's own window shows it.
    pub fn new(identifier: &str, label: &str, forgotten: PathBuf) -> Self {
        Self {
            keyring: system_keyring(identifier, label),
            forgotten,
        }
    }

    fn mark_forgotten(&self) -> Result<(), RememberedSignInError> {
        if let Some(folder) = self.forgotten.parent() {
            fs::create_dir_all(folder).map_err(file_failure)?;
        }
        fs::write(&self.forgotten, b"").map_err(file_failure)
    }

    fn clear_forgotten(&self) -> Result<(), RememberedSignInError> {
        match fs::remove_file(&self.forgotten) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(file_failure(error)),
            _ => Ok(()),
        }
    }
}

fn file_failure(error: io::Error) -> RememberedSignInError {
    RememberedSignInError::Failed(error.to_string())
}

#[cfg(target_os = "linux")]
fn system_keyring(identifier: &str, label: &str) -> Box<dyn Keyring> {
    Box::new(secret_service_keyring::SecretServiceKeyring::new(
        identifier, label,
    ))
}

#[cfg(windows)]
fn system_keyring(identifier: &str, _label: &str) -> Box<dyn Keyring> {
    Box::new(credential_manager::CredentialManagerKeyring::new(
        identifier,
    ))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn system_keyring(_identifier: &str, _label: &str) -> Box<dyn Keyring> {
    Box::new(NoKeyring)
}

#[cfg(not(any(target_os = "linux", windows)))]
struct NoKeyring;

#[cfg(not(any(target_os = "linux", windows)))]
impl Keyring for NoKeyring {
    fn available(&self) -> bool {
        false
    }

    fn write(&self, _account: &str, _entry: &[u8]) -> Result<(), RememberedSignInError> {
        Err(RememberedSignInError::Unavailable)
    }

    fn read(&self) -> Result<Vec<Zeroizing<Vec<u8>>>, RememberedSignInError> {
        Err(RememberedSignInError::Unavailable)
    }

    fn delete(&self) -> Result<(), RememberedSignInError> {
        Err(RememberedSignInError::Unavailable)
    }
}

impl RememberedSignInStore for SystemPasswordStore {
    fn available(&self) -> bool {
        self.keyring.available()
    }

    fn save(&self, sign_in: &RememberedSignIn) -> Result<(), RememberedSignInError> {
        let entry = encode(sign_in)?;
        // The marker would delete this new entry at the next load.
        self.clear_forgotten()?;
        self.keyring.write(&sign_in.session.account, &entry)
    }

    fn load(&self) -> Result<Option<RememberedSignIn>, RememberedSignInError> {
        if self.forgotten.exists() {
            if self.keyring.delete().is_ok() {
                let _ = self.clear_forgotten();
            }
            return Ok(None);
        }
        let entries = self.keyring.read()?;
        let readable: Option<Vec<RememberedSignIn>> =
            entries.iter().map(|entry| decode(entry)).collect();
        match readable {
            _ if entries.is_empty() => Ok(None),
            Some(copies) => Ok(copies
                .into_iter()
                .max_by_key(|sign_in| (sign_in.session.ends_at, sign_in.swaps))),
            None => self.forget().map(|()| None),
        }
    }

    fn forget(&self) -> Result<(), RememberedSignInError> {
        match self.keyring.delete() {
            Ok(()) => {
                let _ = self.clear_forgotten();
                Ok(())
            }
            Err(_) => self.mark_forgotten(),
        }
    }
}

/// Keeps the sign-in in this run's memory only, for the self-test and the
/// tests: nothing reaches the system's password store or a file.
#[derive(Default)]
pub struct MemoryPasswordStore {
    entry: Mutex<Option<Zeroizing<Vec<u8>>>>,
}

impl MemoryPasswordStore {
    fn entry(&self) -> MutexGuard<'_, Option<Zeroizing<Vec<u8>>>> {
        self.entry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RememberedSignInStore for MemoryPasswordStore {
    fn available(&self) -> bool {
        true
    }

    fn save(&self, sign_in: &RememberedSignIn) -> Result<(), RememberedSignInError> {
        *self.entry() = Some(encode(sign_in)?);
        Ok(())
    }

    fn load(&self) -> Result<Option<RememberedSignIn>, RememberedSignInError> {
        Ok(self.entry().as_deref().and_then(|entry| decode(entry)))
    }

    fn forget(&self) -> Result<(), RememberedSignInError> {
        *self.entry() = None;
        Ok(())
    }
}

/// The entry's five lines: the format, the Unix second the session ends,
/// how often its token was swapped, the account and the token. Built in one
/// buffer of its final size, so no copy of the token is left behind unwiped.
fn encode(sign_in: &RememberedSignIn) -> Result<Zeroizing<Vec<u8>>, RememberedSignInError> {
    let session = &sign_in.session;
    if session.account.is_empty()
        || session.account.contains(['\n', '\r'])
        || session.token.is_empty()
        || session.token.contains(['\n', '\r'])
    {
        return Err(RememberedSignInError::Failed(
            "this sign-in cannot be kept".to_owned(),
        ));
    }
    let ends_at = session.ends_at.to_string();
    let swaps = sign_in.swaps.to_string();
    let lines = [
        FORMAT,
        ends_at.as_str(),
        swaps.as_str(),
        session.account.as_str(),
        session.token.as_str(),
    ];
    let mut entry = Zeroizing::new(Vec::with_capacity(
        lines.iter().map(|line| line.len() + 1).sum(),
    ));
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            entry.push(b'\n');
        }
        entry.extend_from_slice(line.as_bytes());
    }
    Ok(entry)
}

fn decode(entry: &[u8]) -> Option<RememberedSignIn> {
    let text = std::str::from_utf8(entry).ok()?;
    let mut lines = text.split('\n');
    if lines.next()? != FORMAT {
        return None;
    }
    let ends_at = lines.next()?.parse().ok()?;
    let swaps = lines.next()?.parse().ok()?;
    let account = lines.next()?;
    let token = lines.next()?;
    (lines.next().is_none() && !account.is_empty() && !token.is_empty()).then(|| RememberedSignIn {
        session: SessionToken {
            account: account.to_owned(),
            token: Zeroizing::new(token.to_owned()),
            ends_at,
        },
        swaps,
    })
}

#[cfg(test)]
mod tests;
