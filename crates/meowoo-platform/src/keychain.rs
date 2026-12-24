//! Credential store for subscription URLs (OS Keychain on macOS, in-memory for tests).

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;

use crate::util::run_command_with_timeout;

const SECURITY_BIN: &str = "/usr/bin/security";
const SERVICE_NAME: &str = "app.meowoo";
const ITEM_NOT_FOUND_EXIT_CODE: i32 = -25300i32 & 0xff;
const KEYCHAIN_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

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

impl<T: CredentialStore + ?Sized> CredentialStore for Arc<T> {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        (**self).store(account, secret)
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        (**self).load(account)
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        (**self).delete(account)
    }
}

/// Runs [`CredentialStore::store`] on Tokio's blocking pool so async workers never stall on Keychain I/O.
///
/// # Errors
/// Returns [`KeychainError::Backend`] if the credential store fails or the blocking task is cancelled.
pub async fn store_async<K: CredentialStore + 'static>(
    store: Arc<K>,
    account: impl Into<String>,
    secret: impl Into<String>,
) -> Result<(), KeychainError> {
    let account = account.into();
    let secret = secret.into();
    tokio::task::spawn_blocking(move || store.store(&account, &secret))
        .await
        .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
}

/// Runs [`CredentialStore::load`] on Tokio's blocking pool so async workers never stall on Keychain I/O.
///
/// # Errors
/// Returns [`KeychainError::Backend`] if the credential store fails or the blocking task is cancelled.
pub async fn load_async<K: CredentialStore + 'static>(
    store: Arc<K>,
    account: impl Into<String>,
) -> Result<Option<String>, KeychainError> {
    let account = account.into();
    tokio::task::spawn_blocking(move || store.load(&account))
        .await
        .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
}

/// Runs [`CredentialStore::delete`] on Tokio's blocking pool so async workers never stall on Keychain I/O.
///
/// # Errors
/// Returns [`KeychainError::Backend`] if the credential store fails or the blocking task is cancelled.
pub async fn delete_async<K: CredentialStore + 'static>(
    store: Arc<K>,
    account: impl Into<String>,
) -> Result<(), KeychainError> {
    let account = account.into();
    tokio::task::spawn_blocking(move || store.delete(&account))
        .await
        .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
}

#[derive(Default, Debug, Clone, Copy)]
pub struct PlatformKeychain;

impl PlatformKeychain {
    /// Stores a credential on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns [`KeychainError::Backend`] if storing fails or the blocking task fails.
    pub async fn store_async(
        &self,
        account: impl Into<String>,
        secret: impl Into<String>,
    ) -> Result<(), KeychainError> {
        let this = *self;
        let account = account.into();
        let secret = secret.into();
        tokio::task::spawn_blocking(move || this.store(&account, &secret))
            .await
            .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
    }

    /// Loads a credential on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns [`KeychainError::Backend`] if loading fails (e.g. locked keychain, denial, timeout).
    pub async fn load_async(
        &self,
        account: impl Into<String>,
    ) -> Result<Option<String>, KeychainError> {
        let this = *self;
        let account = account.into();
        tokio::task::spawn_blocking(move || this.load(&account))
            .await
            .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
    }

    /// Deletes a credential on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns [`KeychainError::Backend`] if deleting fails or the blocking task fails.
    pub async fn delete_async(&self, account: impl Into<String>) -> Result<(), KeychainError> {
        let this = *self;
        let account = account.into();
        tokio::task::spawn_blocking(move || this.delete(&account))
            .await
            .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
    }

    fn store_in_keychain(
        keychain: Option<&Path>,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), KeychainError> {
        let stdin_cmd = format_security_add_stdin(service, account, secret, keychain)?;
        let out = run_command_with_timeout(
            Command::new(SECURITY_BIN).arg("-i"),
            Some(stdin_cmd.as_bytes()),
            KEYCHAIN_COMMAND_TIMEOUT,
        )
        .map_err(|e| KeychainError::Backend(e.to_string()))?;
        parse_store_output(out.status.success(), out.status.code())
    }

    fn load_from_keychain(
        keychain: Option<&Path>,
        service: &str,
        account: &str,
    ) -> Result<Option<String>, KeychainError> {
        let mut cmd = Command::new(SECURITY_BIN);
        cmd.args(["find-generic-password", "-s", service, "-a", account, "-w"]);
        if let Some(path) = keychain {
            cmd.arg(path);
        }
        let out = run_command_with_timeout(&mut cmd, None, KEYCHAIN_COMMAND_TIMEOUT)
            .map_err(|e| KeychainError::Backend(e.to_string()))?;
        parse_load_output(
            out.status.success(),
            out.status.code(),
            &out.stdout,
            &out.stderr,
        )
    }

    fn delete_from_keychain(
        keychain: Option<&Path>,
        service: &str,
        account: &str,
    ) -> Result<(), KeychainError> {
        let mut cmd = Command::new(SECURITY_BIN);
        cmd.args(["delete-generic-password", "-s", service, "-a", account]);
        if let Some(path) = keychain {
            cmd.arg(path);
        }
        let out = run_command_with_timeout(&mut cmd, None, KEYCHAIN_COMMAND_TIMEOUT)
            .map_err(|err| KeychainError::Backend(err.to_string()))?;
        parse_delete_output(out.status.success(), out.status.code(), &out.stderr)
    }
}

fn quote_security_arg(value: &str) -> Result<String, KeychainError> {
    if value.contains(['\0', '\r', '\n']) {
        return Err(KeychainError::Backend(
            "keychain argument contains disallowed control character".into(),
        ));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

fn format_security_add_stdin(
    service: &str,
    account: &str,
    secret: &str,
    keychain: Option<&Path>,
) -> Result<String, KeychainError> {
    let quoted_service = quote_security_arg(service)?;
    let quoted_account = quote_security_arg(account)?;
    let secret_hex = hex::encode(secret.as_bytes());
    let mut line = format!(
        "add-generic-password -U -s {quoted_service} -a {quoted_account} -X \"{secret_hex}\""
    );
    if let Some(path) = keychain {
        let path_str = path
            .to_str()
            .ok_or_else(|| KeychainError::Backend("keychain path is not valid UTF-8".into()))?;
        let quoted_path = quote_security_arg(path_str)?;
        line.push(' ');
        line.push_str(&quoted_path);
    }
    line.push('\n');
    Ok(line)
}

fn format_command_failure(code: Option<i32>, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).trim().to_string();
    if !text.is_empty() {
        return text;
    }
    match code {
        Some(c) => format!("security exited with status {c}"),
        None => "security terminated by signal".into(),
    }
}

fn parse_store_output(success: bool, code: Option<i32>) -> Result<(), KeychainError> {
    if success {
        Ok(())
    } else {
        // Interactive security(1) can echo its input on failure.
        Err(KeychainError::Backend(format_command_failure(code, &[])))
    }
}

fn parse_load_output(
    success: bool,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Option<String>, KeychainError> {
    if success {
        return Ok(Some(String::from_utf8_lossy(stdout).trim().to_string()));
    }
    if code == Some(ITEM_NOT_FOUND_EXIT_CODE) {
        return Ok(None);
    }
    Err(KeychainError::Backend(format_command_failure(code, stderr)))
}

fn parse_delete_output(
    success: bool,
    code: Option<i32>,
    stderr: &[u8],
) -> Result<(), KeychainError> {
    if success || code == Some(ITEM_NOT_FOUND_EXIT_CODE) {
        Ok(())
    } else {
        Err(KeychainError::Backend(format_command_failure(code, stderr)))
    }
}

impl CredentialStore for PlatformKeychain {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        Self::store_in_keychain(None, SERVICE_NAME, account, secret)
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        Self::load_from_keychain(None, SERVICE_NAME, account)
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        Self::delete_from_keychain(None, SERVICE_NAME, account)
    }
}

#[derive(Default)]
pub struct InMemoryCredentialStore {
    inner: Mutex<HashMap<String, String>>,
}

impl std::fmt::Debug for InMemoryCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryCredentialStore")
            .finish_non_exhaustive()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_stdin_uses_hex_encoding_escapes_account_and_rejects_newlines() {
        let secret = "https://sub.example.com/api?token=s3cr3t&x=1";
        let cmd = format_security_add_stdin("app.meowoo", r#"acct "1" \ test"#, secret, None)
            .expect("format stdin command");

        assert!(cmd.starts_with("add-generic-password -U -s \"app.meowoo\" "));
        assert!(cmd.contains(r#"-a "acct \"1\" \\ test""#));
        assert!(cmd.contains(&format!("-X \"{}\"", hex::encode(secret.as_bytes()))));
        assert!(!cmd.contains(" -w "));
        assert!(!cmd.contains(secret));
        assert!(cmd.ends_with('\n'));
        assert_eq!(cmd.lines().count(), 1);

        assert!(format_security_add_stdin("app.meowoo", "bad\nline", secret, None).is_err());
        assert!(format_security_add_stdin("app.meowoo", "bad\rline", secret, None).is_err());
        assert!(format_security_add_stdin("app.meowoo", "bad\0nul", secret, None).is_err());
        assert!(format_security_add_stdin("bad\nservice", "acct", secret, None).is_err());
    }

    #[test]
    fn credential_diagnostics_omit_values() {
        let store = InMemoryCredentialStore::default();
        store.store("account", "private-test-value").unwrap();
        assert!(!format!("{store:?}").contains("private-test-value"));
        assert_eq!(
            parse_store_output(false, Some(1)).unwrap_err().to_string(),
            "keychain command failed: security exited with status 1"
        );
    }

    #[test]
    fn parse_load_output_returns_none_only_for_item_not_found_and_errors_for_locked_or_denied() {
        assert_eq!(
            parse_load_output(true, Some(0), b"https://example.com/sub\n", b"").unwrap(),
            Some("https://example.com/sub".to_string())
        );

        assert_eq!(
            parse_load_output(
                false,
                Some(ITEM_NOT_FOUND_EXIT_CODE),
                b"",
                b"security: SecKeychainSearchCopyNext: The specified item could not be found"
            )
            .unwrap(),
            None
        );

        let locked_code = -25308i32 & 0xff;
        assert!(
            parse_load_output(
                false,
                Some(locked_code),
                b"",
                b"User interaction is not allowed."
            )
            .is_err()
        );

        let denied_code = -128i32 & 0xff;
        assert!(
            parse_load_output(
                false,
                Some(denied_code),
                b"",
                b"User canceled the operation."
            )
            .is_err()
        );

        assert!(parse_load_output(false, None, b"", b"").is_err());
        assert!(parse_load_output(false, Some(1), b"", b"").is_err());
    }

    #[tokio::test]
    async fn async_wrappers_round_trip_credentials_via_spawn_blocking() {
        let store = Arc::new(InMemoryCredentialStore::default());
        store_async(Arc::clone(&store), "sub-1", "https://example.com/a")
            .await
            .unwrap();
        assert_eq!(
            load_async(Arc::clone(&store), "sub-1").await.unwrap(),
            Some("https://example.com/a".to_string())
        );
        delete_async(Arc::clone(&store), "sub-1").await.unwrap();
        assert_eq!(load_async(store, "sub-1").await.unwrap(), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_security_stdin_round_trips_in_isolated_temp_keychain() {
        struct TempKeychainGuard(std::path::PathBuf);
        impl Drop for TempKeychainGuard {
            fn drop(&mut self) {
                let _ = Command::new(SECURITY_BIN)
                    .arg("delete-keychain")
                    .arg(&self.0)
                    .output();
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let kc_path = tmp.path().join("isolated-test.keychain-db");
        let _guard = TempKeychainGuard(kc_path.clone());

        let created = run_command_with_timeout(
            Command::new(SECURITY_BIN)
                .args(["create-keychain", "-p", "ephemeral-test-pw"])
                .arg(&kc_path),
            None,
            KEYCHAIN_COMMAND_TIMEOUT,
        )
        .unwrap();
        assert!(
            created.status.success(),
            "create-keychain failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );

        let unlocked = run_command_with_timeout(
            Command::new(SECURITY_BIN)
                .args(["unlock-keychain", "-p", "ephemeral-test-pw"])
                .arg(&kc_path),
            None,
            KEYCHAIN_COMMAND_TIMEOUT,
        )
        .unwrap();
        assert!(unlocked.status.success());

        let service = "app.meowoo.unit-test";
        let account = r#"sub "quoted" \ 1"#;
        let secret_v1 = r#"https://sub.example.com/feed?token=a&b="c"\d"#;
        let secret_v2 = "https://sub.example.com/feed?token=updated";

        PlatformKeychain::store_in_keychain(Some(&kc_path), service, account, secret_v1).unwrap();
        assert_eq!(
            PlatformKeychain::load_from_keychain(Some(&kc_path), service, account).unwrap(),
            Some(secret_v1.to_string())
        );

        PlatformKeychain::store_in_keychain(Some(&kc_path), service, account, secret_v2).unwrap();
        assert_eq!(
            PlatformKeychain::load_from_keychain(Some(&kc_path), service, account).unwrap(),
            Some(secret_v2.to_string())
        );

        assert_eq!(
            PlatformKeychain::load_from_keychain(Some(&kc_path), service, "no-such-account")
                .unwrap(),
            None
        );

        let locked_out = run_command_with_timeout(
            Command::new("/bin/sh")
                .args(["-c", "echo 'User interaction is not allowed.' >&2; exit 36"]),
            None,
            KEYCHAIN_COMMAND_TIMEOUT,
        )
        .unwrap();
        assert!(
            parse_load_output(
                locked_out.status.success(),
                locked_out.status.code(),
                &locked_out.stdout,
                &locked_out.stderr,
            )
            .is_err()
        );

        PlatformKeychain::delete_from_keychain(Some(&kc_path), service, account).unwrap();
        PlatformKeychain::delete_from_keychain(Some(&kc_path), service, account).unwrap();
        assert_eq!(
            PlatformKeychain::load_from_keychain(Some(&kc_path), service, account).unwrap(),
            None
        );
    }
}
