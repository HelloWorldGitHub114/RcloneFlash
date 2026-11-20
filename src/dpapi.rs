#![cfg(windows)]

use std::ptr;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Encrypts raw bytes using the current Windows user's DPAPI credentials.
pub fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| "Data too large for DPAPI".to_string())?,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &mut in_blob,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };

    if ok == 0 {
        return Err(format!(
            "Windows DPAPI 加密失败 (错误码: {})",
            std::io::Error::last_os_error()
        ));
    }

    let result = unsafe {
        if out_blob.cbData == 0 || out_blob.pbData.is_null() {
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData as *mut _);
            }
            Vec::new()
        } else {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let vec = slice.to_vec();
            LocalFree(out_blob.pbData as *mut _);
            vec
        }
    };

    Ok(result)
}

/// Decrypts DPAPI-protected bytes back to plaintext for the current Windows user.
pub fn unprotect_bytes(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len())
            .map_err(|_| "Ciphertext too large for DPAPI".to_string())?,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &mut in_blob,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };

    if ok == 0 {
        return Err(format!(
            "Windows DPAPI 解密失败 (错误码: {})",
            std::io::Error::last_os_error()
        ));
    }

    let result = unsafe {
        if out_blob.cbData == 0 || out_blob.pbData.is_null() {
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData as *mut _);
            }
            Vec::new()
        } else {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let vec = slice.to_vec();
            LocalFree(out_blob.pbData as *mut _);
            vec
        }
    };

    Ok(result)
}
