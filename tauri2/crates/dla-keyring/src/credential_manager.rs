//! Windows Credential Manager: one generic credential of the Windows user.

use std::ptr::null_mut;

use dla_sign_in::RememberedSignInError;
use windows_sys::Win32::{
    Foundation::{ERROR_NO_SUCH_LOGON_SESSION, ERROR_NOT_FOUND, GetLastError},
    Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredDeleteW, CredFree, CredReadW, CredWriteW,
    },
};
use zeroize::Zeroizing;

use crate::Keyring;

pub(crate) struct CredentialManagerKeyring {
    target: Vec<u16>,
}

impl CredentialManagerKeyring {
    pub(crate) fn new(identifier: &str) -> Self {
        Self {
            target: wide(&format!("{identifier}:sign-in")),
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn last_failure() -> RememberedSignInError {
    // SAFETY: reads the calling thread's last error code.
    match unsafe { GetLastError() } {
        ERROR_NO_SUCH_LOGON_SESSION => RememberedSignInError::Unavailable,
        code => RememberedSignInError::Failed(format!("Credential Manager error {code}")),
    }
}

impl Keyring for CredentialManagerKeyring {
    fn available(&self) -> bool {
        let mut found: *mut CREDENTIALW = null_mut();
        // SAFETY: the target ends in a NUL; a credential returned is freed
        // below and its secret is not read.
        let read = unsafe { CredReadW(self.target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) };
        if read != 0 {
            // SAFETY: `found` came from CredReadW and is freed once.
            unsafe { CredFree(found.cast_const().cast()) };
            return true;
        }
        // SAFETY: reads the calling thread's last error code.
        let error = unsafe { GetLastError() };
        error == ERROR_NOT_FOUND
    }

    fn write(&self, account: &str, entry: &[u8]) -> Result<(), RememberedSignInError> {
        let size = u32::try_from(entry.len())
            .ok()
            .filter(|size| *size <= CRED_MAX_CREDENTIAL_BLOB_SIZE)
            .ok_or_else(|| RememberedSignInError::Failed("the sign-in is too long".to_owned()))?;
        let mut target = self.target.clone();
        let mut user = wide(account);
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: size,
            CredentialBlob: entry.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: user.as_mut_ptr(),
            ..CREDENTIALW::default()
        };
        // SAFETY: the strings end in a NUL and outlive the call; Windows
        // copies the blob, the size of which is the entry's length.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(last_failure());
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<Zeroizing<Vec<u8>>>, RememberedSignInError> {
        let mut found: *mut CREDENTIALW = null_mut();
        // SAFETY: the target ends in a NUL; on success `found` points to a
        // credential that CredFree releases.
        if unsafe { CredReadW(self.target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
            // SAFETY: reads the calling thread's last error code.
            if unsafe { GetLastError() } == ERROR_NOT_FOUND {
                return Ok(Vec::new());
            }
            return Err(last_failure());
        }
        // SAFETY: CredReadW succeeded, so `found` is a valid credential whose
        // blob holds `CredentialBlobSize` bytes; the blob is wiped before the
        // credential is freed, and it is freed once.
        let entry = unsafe {
            let credential = &*found;
            let size = credential.CredentialBlobSize as usize;
            let blob = if credential.CredentialBlob.is_null() || size == 0 {
                Vec::new()
            } else {
                let bytes = std::slice::from_raw_parts_mut(credential.CredentialBlob, size);
                let copy = bytes.to_vec();
                bytes.fill(0);
                copy
            };
            CredFree(found.cast_const().cast());
            Zeroizing::new(blob)
        };
        Ok(vec![entry])
    }

    fn delete(&self) -> Result<(), RememberedSignInError> {
        // SAFETY: the target ends in a NUL.
        if unsafe { CredDeleteW(self.target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return Ok(());
        }
        // SAFETY: reads the calling thread's last error code.
        if unsafe { GetLastError() } == ERROR_NOT_FOUND {
            return Ok(());
        }
        Err(last_failure())
    }
}
