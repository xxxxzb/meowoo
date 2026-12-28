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

async fn blocking<T: Send + 'static>(
    store: impl CredentialStore + 'static,
    account: impl Into<String>,
    task: impl FnOnce(&dyn CredentialStore, &str) -> Result<T, KeychainError> + Send + 'static,
) -> Result<T, KeychainError> {
    let account = account.into();
    tokio::task::spawn_blocking(move || task(&store, &account))
        .await
        .map_err(|err| KeychainError::Backend(format!("keychain task failed: {err}")))?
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
    let secret = secret.into();
    blocking(store, account, move |store, account| {
        store.store(account, &secret)
    })
    .await
}

/// Runs [`CredentialStore::load`] on Tokio's blocking pool so async workers never stall on Keychain I/O.
///
/// # Errors
/// Returns [`KeychainError::Backend`] if the credential store fails or the blocking task is cancelled.
pub async fn load_async<K: CredentialStore + 'static>(
    store: Arc<K>,
    account: impl Into<String>,
) -> Result<Option<String>, KeychainError> {
    blocking(store, account, move |store, account| store.load(account)).await
}

/// Runs [`CredentialStore::delete`] on Tokio's blocking pool so async workers never stall on Keychain I/O.
///
/// # Errors
/// Returns [`KeychainError::Backend`] if the credential store fails or the blocking task is cancelled.
pub async fn delete_async<K: CredentialStore + 'static>(
    store: Arc<K>,
    account: impl Into<String>,
) -> Result<(), KeychainError> {
    blocking(store, account, move |store, account| store.delete(account)).await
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
        let secret = secret.into();
        blocking(*self, account, move |store, account| {
            store.store(account, &secret)
        })
        .await
    }

    /// Loads a credential on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns [`KeychainError::Backend`] if loading fails (e.g. locked keychain, denial, timeout).
    pub async fn load_async(
        &self,
        account: impl Into<String>,
    ) -> Result<Option<String>, KeychainError> {
        blocking(*self, account, move |store, account| store.load(account)).await
    }

    /// Deletes a credential on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns [`KeychainError::Backend`] if deleting fails or the blocking task fails.
    pub async fn delete_async(&self, account: impl Into<String>) -> Result<(), KeychainError> {
        blocking(*self, account, move |store, account| store.delete(account)).await
    }
}

enum Operation<'a> {
    Store(&'a str),
    Load,
    Delete,
}

fn security(
    keychain: Option<&Path>,
    service: &str,
    account: &str,
    operation: Operation<'_>,
) -> Result<Option<String>, KeychainError> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let run = |cmd: &mut Command, stdin: Option<&[u8]>| {
        run_command_with_timeout(cmd, stdin, KEYCHAIN_COMMAND_TIMEOUT)
            .map_err(|e| KeychainError::Backend(e.to_string()))
    };
    let mut cmd = Command::new(SECURITY_BIN);
    let args = ["-s", service, "-a", account];
    match operation {
        Operation::Store(secret) => {
            let line = format_security_add_stdin(service, account, secret, keychain)?;
            let out = run(cmd.arg("-i"), Some(line.as_bytes()))?;
            parse_store_output(out.status.success(), out.status.code()).map(|()| None)
        }
        Operation::Load | Operation::Delete => {
            let load = matches!(operation, Operation::Load);
            if load {
                cmd.arg("find-generic-password").args(args).arg("-w");
            } else {
                cmd.arg("delete-generic-password").args(args);
            }
            let out = run(cmd.args(keychain), None)?;
            let stdout = if load { out.stdout.as_slice() } else { &[] };
            parse_load_output(out.status.success(), out.status.code(), stdout, &out.stderr)
        }
    }
}

fn quote_security_arg(value: &str) -> Result<String, KeychainError> {
    if value.contains(['\0', '\r', '\n']) {
        return Err(KeychainError::Backend(
            "keychain argument contains disallowed control character".into(),
        ));
    }
    Ok(crate::util::double_quoted(value))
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

impl CredentialStore for PlatformKeychain {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        security(None, SERVICE_NAME, account, Operation::Store(secret)).map(drop)
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        security(None, SERVICE_NAME, account, Operation::Load)
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        security(None, SERVICE_NAME, account, Operation::Delete).map(drop)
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

impl InMemoryCredentialStore {
    fn entries(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, String>>, KeychainError> {
        self.inner
            .lock()
            .map_err(|_| KeychainError::Backend("lock poisoned".into()))
    }
}

impl CredentialStore for InMemoryCredentialStore {
    fn store(&self, account: &str, secret: &str) -> Result<(), KeychainError> {
        self.entries()?
            .insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn load(&self, account: &str) -> Result<Option<String>, KeychainError> {
        Ok(self.entries()?.get(account).cloned())
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        self.entries()?.remove(account);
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

        security(
            Some(&kc_path),
            service,
            account,
            Operation::Store(secret_v1),
        )
        .unwrap();
        assert_eq!(
            security(Some(&kc_path), service, account, Operation::Load).unwrap(),
            Some(secret_v1.to_string())
        );

        security(
            Some(&kc_path),
            service,
            account,
            Operation::Store(secret_v2),
        )
        .unwrap();
        assert_eq!(
            security(Some(&kc_path), service, account, Operation::Load).unwrap(),
            Some(secret_v2.to_string())
        );

        assert_eq!(
            security(Some(&kc_path), service, "no-such-account", Operation::Load).unwrap(),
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

        security(Some(&kc_path), service, account, Operation::Delete).unwrap();
        security(Some(&kc_path), service, account, Operation::Delete).unwrap();
        assert_eq!(
            security(Some(&kc_path), service, account, Operation::Load).unwrap(),
            None
        );
    }
}
