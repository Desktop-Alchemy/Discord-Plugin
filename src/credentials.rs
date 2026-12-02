use alchemy_discord_plugin::oauth::Tokens;
use anyhow::{ensure, Result};
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    },
};
use zeroize::Zeroizing;

fn target() -> Vec<u16> {
    "Desktop Alchemy/Discord/1577285088272453716"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

pub fn read() -> Result<Option<Tokens>> {
    let target = target();
    let mut record = ptr::null_mut();
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut record) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Ok(None)
        } else {
            Err(error.into())
        };
    }
    // CredReadW owns both the record and its blob until CredFree.
    let mut bytes = Zeroizing::new(Vec::new());
    unsafe {
        let credential = &*record;
        if credential.CredentialBlobSize != 0 && !credential.CredentialBlob.is_null() {
            bytes.extend_from_slice(std::slice::from_raw_parts(
                credential.CredentialBlob,
                credential.CredentialBlobSize as usize,
            ));
        }
        CredFree(record.cast());
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    let encoded = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid saved Discord credential"))?;
    if encoded.starts_with('{') {
        return serde_json::from_str(encoded)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("Invalid saved Discord credential"));
    }
    Ok(Some(Tokens {
        access_token: encoded.to_owned(),
        refresh_token: None,
        expires_at: None,
        revoke_pending: false,
        notification_read: false,
    }))
}

pub fn write(tokens: &Tokens) -> Result<()> {
    let mut blob = Zeroizing::new(serde_json::to_vec(tokens)?);
    ensure!(
        !tokens.access_token.is_empty() && blob.len() <= 2560,
        "Invalid Discord credential size"
    );
    let mut target = target();
    let record = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    if unsafe { CredWriteW(&record, 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn clear() -> Result<()> {
    let target = target();
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(error.into());
        }
    }
    Ok(())
}
