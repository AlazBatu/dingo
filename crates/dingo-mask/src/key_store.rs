//! The key store of the system, used the way `dingo-core` uses it for API keys: the Keychain on
//! macOS, the Credential Manager on Windows, and a file that only the user can read elsewhere.
//!
//! No message from here contains a key, and no key is an argument of a process.

use std::path::Path;

use crate::{Error, Result};

const SERVICE: &str = "dingo-mask-vault";

#[cfg(any(target_os = "macos", windows))]
const MISSING: &str = "the system's key store has none for this vault";

/// The name of the key store, as shown to the user.
pub fn name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS Keychain"
    } else if cfg!(windows) {
        "Windows Credential Manager"
    } else {
        "a private file in ~/.config/dingo-mask/keys"
    }
}

pub fn read(id: &str) -> Result<String> {
    store::read(id)
}

pub fn write(id: &str, key: &str, vault: &Path) -> Result<()> {
    store::write(id, key, vault)
}

pub fn delete(id: &str) -> Result<()> {
    store::delete(id)
}

#[cfg(target_os = "macos")]
mod store {
    use std::io::{Read as _, Write as _};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{Error, Result, MISSING, SERVICE};

    const TIMEOUT: Duration = Duration::from_secs(60);

    pub fn read(id: &str) -> Result<String> {
        security(
            &["find-generic-password", "-s", SERVICE, "-a", id, "-w"],
            "",
        )
    }

    pub fn delete(id: &str) -> Result<()> {
        security(&["delete-generic-password", "-s", SERVICE, "-a", id], "").map(drop)
    }

    /// `security -i` reads its commands from stdin, which keeps the key out of the list of
    /// processes.
    pub fn write(id: &str, key: &str, _vault: &Path) -> Result<()> {
        let line = format!("add-generic-password -U -s {SERVICE} -a {id} -w {key}\n");
        security(&["-i"], &line)?;
        // `security -i` reports success for some commands that failed.
        if read(id)? == key {
            Ok(())
        } else {
            Err(Error::Key("the Keychain did not store it"))
        }
    }

    /// What `security` prints is dropped on failure: it can repeat its input.
    fn security(args: &[&str], input: &str) -> Result<String> {
        let mut child = Command::new("/usr/bin/security")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes())?;
        }
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Key("the Keychain did not answer in time"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut output = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            stdout.read_to_string(&mut output)?;
        }
        if status.success() {
            Ok(output.trim().to_owned())
        } else {
            Err(Error::Key(MISSING))
        }
    }
}

#[cfg(windows)]
mod store {
    use std::path::Path;

    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    use super::{Error, Result, MISSING, SERVICE};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn target(id: &str) -> Vec<u16> {
        wide(&format!("{SERVICE}/{id}"))
    }

    pub fn read(id: &str) -> Result<String> {
        let target = target(id);
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `target` ends with a zero and lives through the call. On success `found`
        // points to a credential that is valid until `CredFree`.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
                return Err(Error::Key(MISSING));
            }
            let (blob, len) = ((*found).CredentialBlob, (*found).CredentialBlobSize);
            let key = if blob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(blob, len as usize).to_vec()
            };
            CredFree(found.cast());
            String::from_utf8(key).map_err(|_| Error::Key("the stored one is not readable"))
        }
    }

    pub fn write(id: &str, key: &str, _vault: &Path) -> Result<()> {
        let mut target = target(id);
        let mut user = wide(id);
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
            return Err(Error::Key("the Credential Manager did not store it"));
        }
        Ok(())
    }

    pub fn delete(id: &str) -> Result<()> {
        let target = target(id);
        // SAFETY: `target` ends with a zero and lives through the call.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            return Err(Error::Key(MISSING));
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod store {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{Error, Result, SERVICE};

    fn dir() -> Result<PathBuf> {
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| set("HOME").map(|home| Path::new(&home).join(".config")))
            .map(|config| config.join("dingo-mask").join("keys"))
            .ok_or(Error::Key("there is no home folder to look in"))
    }

    fn path(id: &str) -> Result<PathBuf> {
        Ok(dir()?.join(format!("{SERVICE}-{id}")))
    }

    pub fn read(id: &str) -> Result<String> {
        fs::read_to_string(path(id)?).map_err(|_| Error::Key("there is no key file for this vault"))
    }

    pub fn write(id: &str, key: &str, vault: &Path) -> Result<()> {
        let path = path(id)?;
        let dir = dir()?;
        crate::files::create_private_dir(&dir)?;
        let vault_dir = vault.parent().and_then(|dir| fs::canonicalize(dir).ok());
        if vault_dir.is_some() && vault_dir == fs::canonicalize(&dir).ok() {
            return Err(Error::Key("the vault may not be in the folder of the keys"));
        }
        crate::files::replace(&path, key.as_bytes())
    }

    pub fn delete(id: &str) -> Result<()> {
        Ok(fs::remove_file(path(id)?)?)
    }
}
