//! The Secret Service on the session bus: GNOME Keyring, or KWallet through
//! its Secret Service interface.

use std::{collections::HashMap, time::Duration};

use dla_sign_in::RememberedSignInError;
use secret_service::{EncryptionType, Error, blocking::SecretService};
use zeroize::Zeroizing;

use crate::Keyring;

/// Bounds every call on the bus, so a store that does not answer holds
/// nothing up for long. A locked store is never asked to open, since that
/// shows the member a password window and waits for it without a bound.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct SecretServiceKeyring {
    service: String,
    label: String,
}

impl SecretServiceKeyring {
    pub(crate) fn new(identifier: &str, label: &str) -> Self {
        Self {
            service: identifier.to_owned(),
            label: label.to_owned(),
        }
    }

    fn attributes(&self) -> HashMap<&str, &str> {
        HashMap::from([("service", self.service.as_str()), ("kind", "sign-in")])
    }
}

fn connect<'a>() -> Result<SecretService<'a>, RememberedSignInError> {
    let connection = zruntime::block_on(
        zbus::connection::Builder::session()
            .method_timeout(CALL_TIMEOUT)
            .build(),
    )
    .map_err(|error| failure(connection_error(error)))?;
    SecretService::connect_with_existing(EncryptionType::Dh, connection).map_err(failure)
}

fn connection_error(error: zbus::Error) -> Error {
    match error {
        zbus::Error::Address(_) | zbus::Error::InterfaceNotFound => Error::Unavailable,
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::NotFound => {
            Error::Unavailable
        }
        error => Error::Zbus(error),
    }
}

fn failure(error: Error) -> RememberedSignInError {
    const UNAVAILABLE: [&str; 2] = [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
    ];
    match error {
        Error::Unavailable | Error::NoResult => RememberedSignInError::Unavailable,
        Error::Locked | Error::Prompt | Error::PromptDisconnected => RememberedSignInError::Locked,
        Error::Zbus(zbus::Error::MethodError(name, _, _))
            if UNAVAILABLE.contains(&name.as_str()) =>
        {
            RememberedSignInError::Unavailable
        }
        Error::Zbus(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.Secret.Error.IsLocked" =>
        {
            RememberedSignInError::Locked
        }
        Error::ZbusFdo(
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_),
        ) => RememberedSignInError::Unavailable,
        error => RememberedSignInError::Failed(error.to_string()),
    }
}

impl Keyring for SecretServiceKeyring {
    fn available(&self) -> bool {
        connect()
            .and_then(|service| {
                let collection = service.get_default_collection().map_err(failure)?;
                collection.is_locked().map_err(failure)
            })
            .is_ok_and(|locked| !locked)
    }

    fn write(&self, _account: &str, entry: &[u8]) -> Result<(), RememberedSignInError> {
        let service = connect()?;
        let collection = service.get_default_collection().map_err(failure)?;
        if collection.is_locked().map_err(failure)? {
            return Err(RememberedSignInError::Locked);
        }
        collection
            .create_item(&self.label, self.attributes(), entry, true, "text/plain")
            .map_err(failure)?;
        Ok(())
    }

    fn read(&self) -> Result<Vec<Zeroizing<Vec<u8>>>, RememberedSignInError> {
        let service = connect()?;
        let found = service.search_items(self.attributes()).map_err(failure)?;
        if found.unlocked.is_empty() && !found.locked.is_empty() {
            return Err(RememberedSignInError::Locked);
        }
        found
            .unlocked
            .iter()
            .map(|item| item.get_secret().map(Zeroizing::new).map_err(failure))
            .collect()
    }

    fn delete(&self) -> Result<(), RememberedSignInError> {
        let service = connect()?;
        let found = service.search_items(self.attributes()).map_err(failure)?;
        for item in &found.unlocked {
            item.delete().map_err(failure)?;
        }
        if found.locked.is_empty() {
            Ok(())
        } else {
            Err(RememberedSignInError::Locked)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session without a bus reads as no password store, never as a
    /// failure to show: the box is hidden and nothing is kept.
    #[test]
    fn a_session_without_a_bus_has_no_password_store() {
        assert_eq!(
            failure(connection_error(zbus::Error::Address(
                "no session bus".to_owned()
            ))),
            RememberedSignInError::Unavailable
        );
        assert_eq!(
            failure(connection_error(zbus::Error::InputOutput(
                std::sync::Arc::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            ))),
            RememberedSignInError::Unavailable
        );
        assert_eq!(failure(Error::Locked), RememberedSignInError::Locked);
    }
}
