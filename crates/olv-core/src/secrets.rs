use std::collections::HashMap;
use std::sync::Mutex;

use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("keychain error: {0}")]
    Keychain(String),
}

/// Where passwords and tokens live. Production code uses the OS keychain;
/// tests use [`MemorySecrets`].
pub trait SecretStore: Send + Sync {
    fn get(&self, id: Uuid) -> Result<Option<String>, SecretError>;
    fn set(&self, id: Uuid, secret: &str) -> Result<(), SecretError>;
    fn delete(&self, id: Uuid) -> Result<(), SecretError>;
}

const SERVICE: &str = "olvanthe";

/// Windows Credential Manager, macOS Keychain or Secret Service on Linux.
#[derive(Default)]
pub struct KeyringSecrets;

impl KeyringSecrets {
    fn entry(id: Uuid) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, &id.to_string())
            .map_err(|e| SecretError::Keychain(e.to_string()))
    }
}

impl SecretStore for KeyringSecrets {
    fn get(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        match Self::entry(id)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretError::Keychain(e.to_string())),
        }
    }

    fn set(&self, id: Uuid, secret: &str) -> Result<(), SecretError> {
        Self::entry(id)?
            .set_password(secret)
            .map_err(|e| SecretError::Keychain(e.to_string()))
    }

    fn delete(&self, id: Uuid) -> Result<(), SecretError> {
        match Self::entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError::Keychain(e.to_string())),
        }
    }
}

/// In-memory store for tests.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<Uuid, String>>);

impl SecretStore for MemorySecrets {
    fn get(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        Ok(self.0.lock().unwrap().get(&id).cloned())
    }
    fn set(&self, id: Uuid, secret: &str) -> Result<(), SecretError> {
        self.0.lock().unwrap().insert(id, secret.to_owned());
        Ok(())
    }
    fn delete(&self, id: Uuid) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(&id);
        Ok(())
    }
}
