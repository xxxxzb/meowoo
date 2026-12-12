//! Credential store for subscription URLs (OS Keychain on macOS, in-memory for tests).

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;

use thiserror::Error;

const SERVICE_NAME: &str = "app.meowoo";
const ITEM_NOT_FOUND_EXIT_CODE: i32 = -25300i32 & 0xff;

#[derive(Debug, Error)]
pub enum KeychainError {
    #[error("keychain command failed: {0}")]
    Backend(String),
}

pub trait CredentialStore: Send + Sync {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError>;
    fn load(&self, account: &str) -> Result<Option<String>, KeychainError>;
    fn delete(&self, account: &str) -> Result<(), KeychainError>;
}

#[derive(Default, Debug)]
pub struct PlatformKeychain;

impl CredentialStore for PlatformKeychain {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let out = Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                SERVICE_NAME,
                "-a",
                account,
                "-w",
                secret,
            ])
            .output()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(KeychainError::Backend(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ))
        }
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let out = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                SERVICE_NAME,
                "-a",
                account,
                "-w",
            ])
            .output()
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        if out.status.success() {
            Ok(Some(
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ))
        } else {
            Ok(None)
        }
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let out = Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", SERVICE_NAME, "-a", account])
            .output()
            .map_err(|err| KeychainError::Backend(err.to_string()))?;
        if out.status.success() || out.status.code() == Some(ITEM_NOT_FOUND_EXIT_CODE) {
            Ok(())
        } else {
            Err(KeychainError::Backend(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ))
        }
    }
}

#[derive(Default, Debug)]
pub struct InMemoryCredentialStore {
    inner: Mutex<HashMap<String, String>>,
}

impl CredentialStore for InMemoryCredentialStore {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        self.inner
            .lock()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .get(account)
            .cloned())
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        self.inner
            .lock()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))?
            .remove(account);
        Ok(())
    }
}
