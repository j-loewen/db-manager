//! Secrets in Windows Credential Manager (generic credentials of the
//! signed-in user) or, on Linux, in the keyring of the desktop (GNOME Keyring,
//! KWallet, KeePassXC), so that passwords are in no file.
//! Without one, the password is asked for.

/// Whether this system has a place for secrets.
pub fn supported() -> bool {
    imp::supported()
}

/// Whether there is a secret that can be read only after `unlock`.
pub fn locked(target: &str) -> bool {
    imp::locked(target)
}

/// Lets the desktop ask for the password of the keyring, and waits for it.
pub fn unlock(target: &str) -> anyhow::Result<()> {
    imp::unlock(target)
}

/// The secret stored under `target`, if any.
pub fn read(target: &str) -> Option<String> {
    imp::read(target)
}

/// Stores `secret` under `target`; an empty secret deletes it.
pub fn write(target: &str, secret: &str) -> anyhow::Result<()> {
    if secret.is_empty() { imp::delete(target) } else { imp::write(target, secret) }
}

#[cfg(target_os = "linux")]
mod imp {
    use secret_service::blocking::SecretService;
    use secret_service::{EncryptionType, Error};
    use std::collections::HashMap;
    use std::sync::LazyLock;

    fn service() -> Result<SecretService<'static>, Error> {
        SecretService::connect(EncryptionType::Dh)
    }

    pub fn supported() -> bool {
        static FOUND: LazyLock<bool> =
            LazyLock::new(|| service().inspect_err(|e| tracing::warn!("no keyring: {e}")).is_ok());
        *FOUND
    }

    fn named(target: &str) -> HashMap<&str, &str> {
        HashMap::from([("application", "db-manager"), ("target", target)])
    }

    pub fn read(target: &str) -> Option<String> {
        if !supported() {
            return None;
        }
        let find = || -> Result<Option<Vec<u8>>, Error> {
            let service = service()?;
            let found = service.search_items(named(target))?;
            found.unlocked.first().map(|i| i.get_secret()).transpose()
        };
        let secret = find().inspect_err(|e| tracing::warn!("reading from the keyring: {e}")).ok()??;
        String::from_utf8(secret).ok()
    }

    pub fn locked(target: &str) -> bool {
        let find = || -> Result<bool, Error> {
            let service = service()?;
            let found = service.search_items(named(target))?;
            Ok(found.unlocked.is_empty() && !found.locked.is_empty())
        };
        supported() && find().unwrap_or(false)
    }

    pub fn unlock(target: &str) -> anyhow::Result<()> {
        let service = service()?;
        for item in service.search_items(named(target))?.locked {
            item.unlock()?;
        }
        Ok(())
    }

    pub fn write(target: &str, secret: &str) -> anyhow::Result<()> {
        let service = service()?;
        let keyring = service.get_default_collection().or_else(|_| service.create_collection("Login", "default"))?;
        if keyring.is_locked()? {
            keyring.unlock()?;
        }
        keyring.create_item(target, named(target), secret.as_bytes(), true, "text/plain")?;
        Ok(())
    }

    pub fn delete(target: &str) -> anyhow::Result<()> {
        if !supported() {
            return Ok(());
        }
        unlock(target)?;
        let service = service()?;
        for item in service.search_items(named(target))?.unlocked {
            item.delete()?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use anyhow::Context;
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    pub fn supported() -> bool {
        true
    }

    pub fn locked(_: &str) -> bool {
        false
    }

    pub fn unlock(_: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn read(target: &str) -> Option<String> {
        let target = wide(target);
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `target` is NUL-terminated; on success `cred` points to a
        // buffer owned by the system, released with CredFree below.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) == 0 {
                return None;
            }
            let c = &*cred;
            let blob = if c.CredentialBlob.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
            };
            let secret = String::from_utf8(blob.to_vec()).ok();
            CredFree(cred as *const _);
            secret
        }
    }

    pub fn write(target: &str, secret: &str) -> anyhow::Result<()> {
        let mut target_w = wide(target);
        let mut user = wide("DB Manager");
        let mut blob = secret.as_bytes().to_vec();
        // SAFETY: an all-zero CREDENTIALW is valid (null pointers, no
        // attributes); every pointer set below lives until CredWriteW returns.
        let mut cred: CREDENTIALW = unsafe { std::mem::zeroed() };
        cred.Type = CRED_TYPE_GENERIC;
        cred.TargetName = target_w.as_mut_ptr();
        cred.UserName = user.as_mut_ptr();
        cred.CredentialBlobSize = u32::try_from(blob.len()).context("the secret is too long")?;
        cred.CredentialBlob = blob.as_mut_ptr();
        cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
        // SAFETY: see above.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            anyhow::bail!("could not save it in Windows Credential Manager (error {})", unsafe { GetLastError() });
        }
        Ok(())
    }

    pub fn delete(target: &str) -> anyhow::Result<()> {
        let target = wide(target);
        // SAFETY: `target` is NUL-terminated.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = unsafe { GetLastError() };
            anyhow::ensure!(
                error == ERROR_NOT_FOUND,
                "could not remove it from Windows Credential Manager (error {error})"
            );
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    pub fn supported() -> bool {
        false
    }

    pub fn locked(_: &str) -> bool {
        false
    }

    pub fn unlock(_: &str) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn read(_target: &str) -> Option<String> {
        None
    }

    pub fn write(_target: &str, _secret: &str) -> anyhow::Result<()> {
        anyhow::bail!("no credential store on this system")
    }

    pub fn delete(_target: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_roundtrip() {
        // A machine that only builds has no keyring.
        if !supported() {
            return;
        }
        let target = format!("DB Manager/test-{}", std::process::id());
        assert_eq!(read(&target), None);
        write(&target, "secret").unwrap();
        assert_eq!(read(&target).as_deref(), Some("secret"));
        write(&target, "pässwörd").unwrap();
        assert_eq!(read(&target).as_deref(), Some("pässwörd"), "overwritten");
        write(&target, "").unwrap();
        assert_eq!(read(&target), None, "an empty secret deletes it");
        write(&target, "").unwrap();
    }
}
