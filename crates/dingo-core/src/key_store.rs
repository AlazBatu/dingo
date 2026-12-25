//! Where Dingo keeps the API keys the user gives it: the Keychain on macOS, the Credential
//! Manager on Windows, and files that only the user can read elsewhere.
//!
//! Linux has no store to rely on. The Secret Service needs a desktop session and a keyring that
//! is unlocked, its command line tool is not part of a default install, and a server has neither.
//! The vendor CLIs keep their logins in files with mode 0600 there too.
//!
//! No message from here contains a key, and no key is an argument of a process: every user of
//! the computer can list those.

use crate::credentials::ProviderError;

/// Service name of the user's API keys in the store of the operating system.
pub const API_KEY_KEYCHAIN_SERVICE: &str = "dingo-api-key";

/// Longest key that every store takes.
const MAX_KEY_BYTES: usize = 1500;

fn account_for(provider: &str) -> Result<String, ProviderError> {
    let account = provider.trim().to_ascii_lowercase();
    if account.is_empty() {
        return Err(refused("the provider must not be empty"));
    }
    if account.contains(['"', '\\']) || account.chars().any(char::is_control) {
        return Err(refused(
            "the provider name has characters that cannot be stored",
        ));
    }
    Ok(account)
}

fn refused(why: &str) -> ProviderError {
    ProviderError::Keychain(why.to_owned())
}

/// Where API keys are stored, as shown to the user: the name of the system's key store, or the
/// folder that holds the key files.
pub fn key_store_name() -> String {
    store::name()
}

/// Reads the stored API key of `provider`.
pub fn read_provider_api_key(provider: &str) -> Option<String> {
    let key = store::read(&account_for(provider).ok()?).ok()?;
    let key = key.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

/// Stores the API key of `provider` in place of an older one.
pub fn write_provider_api_key(provider: &str, api_key: &str) -> Result<(), ProviderError> {
    let account = account_for(provider)?;
    let key = api_key.trim();
    if key.is_empty() {
        return Err(refused("the API key must not be empty"));
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(refused("the API key is too long to be one"));
    }
    store::write(&account, key)
}

/// Removes the stored API key of `provider`.
pub fn delete_provider_api_key(provider: &str) -> Result<(), ProviderError> {
    store::delete(&account_for(provider)?)
}

/// Reads an entry that another program made in the macOS Keychain.
pub(crate) fn read_keychain(service: &str, account: Option<&str>) -> Result<String, ProviderError> {
    #[cfg(target_os = "macos")]
    {
        store::find(service, account)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(refused("there is no Keychain on this system"))
    }
}

#[cfg(target_os = "macos")]
mod store {
    use std::io::{Read as _, Write as _};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{refused, API_KEY_KEYCHAIN_SERVICE};
    use crate::credentials::ProviderError;
    use crate::process::{run_command_capture, ChildProcessGroupGuard, RunCommandOptions};

    const TIMEOUT: Duration = Duration::from_secs(10);

    pub fn name() -> String {
        "macOS Keychain".to_owned()
    }

    pub fn read(account: &str) -> Result<String, ProviderError> {
        find(API_KEY_KEYCHAIN_SERVICE, Some(account))
    }

    pub fn find(service: &str, account: Option<&str>) -> Result<String, ProviderError> {
        let mut args = vec!["find-generic-password", "-s", service, "-w"];
        if let Some(account) = account {
            args.extend(["-a", account]);
        }
        security(&args)
    }

    pub fn delete(account: &str) -> Result<(), ProviderError> {
        let service = API_KEY_KEYCHAIN_SERVICE;
        security(&["delete-generic-password", "-s", service, "-a", account]).map(drop)
    }

    fn security(args: &[&str]) -> Result<String, ProviderError> {
        let mut cmd = Command::new("security");
        cmd.args(args);
        let opts = RunCommandOptions {
            wall_timeout: Some(TIMEOUT),
            ..RunCommandOptions::default()
        };
        let output = run_command_capture(cmd, &opts, None)?;
        if output.timed_out {
            return Err(refused("the Keychain did not answer in time"));
        }
        if !output.success() {
            return Err(refused(output.stderr.trim()));
        }
        Ok(output.stdout.trim().to_owned())
    }

    /// `security -i` reads its commands from stdin, which keeps the key out of the list of
    /// processes. The key goes in as hex digits, so nothing in it needs quoting.
    pub fn write(account: &str, key: &str) -> Result<(), ProviderError> {
        let hex: String = key.bytes().map(|byte| format!("{byte:02x}")).collect();
        let line = format!(
            "add-generic-password -U -s {API_KEY_KEYCHAIN_SERVICE} -a \"{account}\" -X {hex}\n"
        );
        // `security` cuts longer lines, stores half a key and prints the other half.
        if line.len() > 4000 {
            return Err(refused("the provider name and the API key are too long"));
        }
        let mut cmd = Command::new("security");
        cmd.arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        crate::process::configure_process_group(&mut cmd);
        let mut child = ChildProcessGroupGuard::try_new(cmd.spawn()?)?;
        if let Some(mut stdin) = child.child_mut().and_then(|child| child.stdin.take()) {
            stdin.write_all(line.as_bytes())?;
        }
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                return Err(refused("the Keychain did not answer in time"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if status.success() {
            return Ok(());
        }
        let mut message = String::new();
        if let Some(mut stderr) = child.child_mut().and_then(|child| child.stderr.take()) {
            let _ = stderr.read_to_string(&mut message);
        }
        Err(refused(message.replace(&hex, "[key]").trim()))
    }
}

#[cfg(windows)]
mod store {
    use std::io;

    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    use super::{refused, API_KEY_KEYCHAIN_SERVICE};
    use crate::credentials::ProviderError;

    pub fn name() -> String {
        "Windows Credential Manager".to_owned()
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn target(account: &str) -> Vec<u16> {
        wide(&format!("{API_KEY_KEYCHAIN_SERVICE}/{account}"))
    }

    fn last_error() -> ProviderError {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return refused("no API key is stored for this provider");
        }
        refused(&err.to_string())
    }

    pub fn read(account: &str) -> Result<String, ProviderError> {
        let target = target(account);
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `target` ends with a zero and lives through the call. On success `found`
        // points to a credential that is valid until `CredFree`.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
                return Err(last_error());
            }
            let (blob, len) = (
                (*found).CredentialBlob,
                (*found).CredentialBlobSize as usize,
            );
            let key = if blob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(blob, len).to_vec()
            };
            CredFree(found.cast());
            String::from_utf8(key).map_err(|_| refused("the stored API key is not readable"))
        }
    }

    pub fn write(account: &str, key: &str) -> Result<(), ProviderError> {
        let mut target = target(account);
        let mut user = wide(account);
        let mut blob = key.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: user.as_mut_ptr(),
            ..CREDENTIALW::default()
        };
        // SAFETY: every pointer in `credential` is to a buffer that outlives the call, which
        // only reads them.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    pub fn delete(account: &str) -> Result<(), ProviderError> {
        let target = target(account);
        // SAFETY: `target` ends with a zero and lives through the call.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod store {
    use std::path::PathBuf;

    use super::{files, refused};
    use crate::credentials::ProviderError;

    fn dir() -> Result<PathBuf, ProviderError> {
        let data = crate::config::resolve_data_dir().map_err(|err| refused(&err.to_string()))?;
        Ok(data.join(files::FOLDER))
    }

    pub fn name() -> String {
        match dir() {
            Ok(dir) => dir.display().to_string(),
            Err(_) => "Dingo's data folder".to_owned(),
        }
    }

    pub fn read(account: &str) -> Result<String, ProviderError> {
        files::read(&dir()?, account)
    }

    pub fn write(account: &str, key: &str) -> Result<(), ProviderError> {
        files::write(&dir()?, account, key)
    }

    pub fn delete(account: &str) -> Result<(), ProviderError> {
        files::delete(&dir()?, account)
    }
}

/// One file per key, so that two processes that store keys at once cannot lose one.
#[cfg(any(test, not(any(target_os = "macos", windows))))]
mod files {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::refused;
    use crate::credentials::{write_secret_file_atomic, ProviderError};

    pub const FOLDER: &str = "api-keys";

    /// The names of custom providers contain an address.
    fn path(dir: &Path, account: &str) -> PathBuf {
        let mut name = String::new();
        for byte in account.bytes() {
            match byte {
                b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => name.push(byte.into()),
                other => name.push_str(&format!("%{other:02x}")),
            }
        }
        dir.join(name)
    }

    fn explain(err: io::Error) -> ProviderError {
        match err.kind() {
            io::ErrorKind::NotFound => refused("no API key is stored for this provider"),
            _ => err.into(),
        }
    }

    pub fn read(dir: &Path, account: &str) -> Result<String, ProviderError> {
        fs::read_to_string(path(dir, account)).map_err(explain)
    }

    pub fn write(dir: &Path, account: &str, key: &str) -> Result<(), ProviderError> {
        Ok(write_secret_file_atomic(&path(dir, account), key)?)
    }

    pub fn delete(dir: &Path, account: &str) -> Result<(), ProviderError> {
        fs::remove_file(path(dir, account)).map_err(explain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUSTOM: &str = "profile:studio:https://api.example.com/v1";

    #[test]
    fn key_files_are_private_and_separate() {
        let data = std::env::temp_dir().join(format!("dingo-keys-{}", uuid::Uuid::new_v4()));
        let dir = data.join(files::FOLDER);
        assert!(files::read(&dir, "openai").is_err());
        files::write(&dir, "openai", "first").unwrap();
        files::write(&dir, "openai", "second").unwrap();
        files::write(&dir, CUSTOM, "custom").unwrap();
        assert_eq!(files::read(&dir, "openai").unwrap(), "second");
        assert_eq!(files::read(&dir, CUSTOM).unwrap(), "custom");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| {
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777
            };
            assert_eq!(mode(&dir), 0o700);
            for file in std::fs::read_dir(&dir).unwrap() {
                assert_eq!(mode(&file.unwrap().path()), 0o600);
            }
        }
        files::delete(&dir, "openai").unwrap();
        assert!(files::read(&dir, "openai").is_err());
        assert!(files::delete(&dir, "openai").is_err());
        assert_eq!(files::read(&dir, CUSTOM).unwrap(), "custom");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn refuses_what_cannot_be_stored_without_repeating_it() {
        let long = "k".repeat(MAX_KEY_BYTES + 1);
        for (provider, key) in [("", "key"), ("a\"b", "key"), ("a\nb", "key"), ("x", " ")] {
            assert!(write_provider_api_key(provider, key).is_err());
        }
        let err = write_provider_api_key("x", &long).unwrap_err().to_string();
        assert!(!err.contains("kkk"), "{err}");
    }

    /// In a home of its own, with a keychain of its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn stores_keys_in_the_keychain_and_never_as_an_argument() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let name = "key_store::tests::stores_keys_in_the_keychain_and_never_as_an_argument";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        std::fs::create_dir_all(home.join("Library/Preferences")).unwrap();
        let keychain = home.join("test.keychain-db");
        let real = |args: &[&str]| {
            let mut cmd = Command::new("/usr/bin/security");
            let status = cmd.args(args).arg(&keychain).status().unwrap();
            assert!(status.success(), "security {args:?}");
        };
        real(&["create-keychain", "-p", "scratch"]);
        real(&["default-keychain", "-s"]);
        real(&["list-keychains", "-s"]);
        real(&["unlock-keychain", "-p", "scratch"]);

        let stub = home.join("bin/security");
        let log =
            "#!/bin/sh\necho \"$@\" >> \"$HOME/security.log\"\nexec /usr/bin/security \"$@\"\n";
        std::fs::write(&stub, log).unwrap();
        std::fs::set_permissions(&stub, PermissionsExt::from_mode(0o755)).unwrap();

        let key = "sk-te\"st $HOME\\n1";
        write_provider_api_key("openai", "older").unwrap();
        write_provider_api_key("OpenAI ", key).unwrap();
        write_provider_api_key(CUSTOM, &"k".repeat(MAX_KEY_BYTES)).unwrap();
        assert_eq!(read_provider_api_key("openai").as_deref(), Some(key));
        assert_eq!(read_provider_api_key(CUSTOM).unwrap().len(), MAX_KEY_BYTES);
        // An entry that an older version made.
        let (service, account) = (API_KEY_KEYCHAIN_SERVICE, "deepseek");
        real(&[
            "add-generic-password",
            "-s",
            service,
            "-a",
            account,
            "-w",
            "old",
        ]);
        assert_eq!(read_provider_api_key("deepseek").as_deref(), Some("old"));
        write_provider_api_key("deepseek", "new").unwrap();
        assert_eq!(read_provider_api_key("deepseek").as_deref(), Some("new"));
        delete_provider_api_key("openai").unwrap();
        assert_eq!(read_provider_api_key("openai"), None);

        let log = std::fs::read_to_string(home.join("security.log")).unwrap();
        assert!(log.lines().any(|line| line == "-i"), "{log}");
        assert!(
            !log.contains("sk-te") && !log.contains("6f6c646572"),
            "{log}"
        );
    }

    /// GitHub runs this on Windows, in the store of the runner's account.
    #[cfg(windows)]
    #[test]
    fn stores_keys_in_the_credential_manager() {
        let provider = format!("dingo-test-{}", uuid::Uuid::new_v4());
        assert_eq!(read_provider_api_key(&provider), None);
        write_provider_api_key(&provider, "first").unwrap();
        let long = "k".repeat(MAX_KEY_BYTES);
        write_provider_api_key(&provider, &long).unwrap();
        assert_eq!(read_provider_api_key(&provider), Some(long));
        delete_provider_api_key(&provider).unwrap();
        assert_eq!(read_provider_api_key(&provider), None);
        assert!(delete_provider_api_key(&provider).is_err());
    }
}
