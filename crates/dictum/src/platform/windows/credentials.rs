//! Dictum's entry in the Windows Credential Manager. Windows encrypts it for the user's account.

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW,
    CredFree, CredReadW, CredWriteW,
};

use super::wide;
use crate::api_key::{self, Store};

/// As listed under "Generic Credentials". The tests must not touch the real one.
const TARGET: &str = if cfg!(test) { "Dictum test: Anthropic API key" } else { "Dictum: Anthropic API key" };

pub struct KeyStore;

/// Stores `value` as it is.
pub(super) fn write(value: &[u8]) -> Result<()> {
    ensure!(value.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize, "it is too long for a key");
    let (mut target, mut user) = (wide(TARGET), wide("Dictum"));
    // Windows only reads it, though the struct says otherwise.
    let mut blob = value.to_vec();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        UserName: user.as_mut_ptr(),
        CredentialBlob: blob.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        // Kept on this computer, not copied to others with a roaming profile.
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        bail!("cannot store the credential (error {})", unsafe { GetLastError() });
    }
    Ok(())
}

impl Store for KeyStore {
    fn name(&self) -> &'static str {
        "Windows Credential Manager"
    }

    fn when_unread(&self) -> &'static str {
        "If polishing doesn't work, enter the key again in Settings → Polished prompts"
    }

    fn read(&self) -> Result<Option<String>> {
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        if unsafe { CredReadW(wide(TARGET).as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
            return match unsafe { GetLastError() } {
                ERROR_NOT_FOUND => Ok(None),
                error => bail!("cannot read the credential (error {error})"),
            };
        }
        let key = unsafe {
            let (blob, size) = ((*found).CredentialBlob, (*found).CredentialBlobSize as usize);
            let bytes = if size == 0 { Vec::new() } else { std::slice::from_raw_parts(blob, size).to_vec() };
            CredFree(found.cast());
            bytes
        };
        let key = api_key::decode(&key).context("the credential is not text")?;
        Ok((!key.is_empty()).then_some(key))
    }

    fn write(&self, key: &str) -> Result<()> {
        write(key.as_bytes())
    }

    fn delete(&self) -> Result<()> {
        if unsafe { CredDeleteW(wide(TARGET).as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = unsafe { GetLastError() };
            ensure!(error == ERROR_NOT_FOUND, "cannot delete the credential (error {error})");
        }
        Ok(())
    }
}
