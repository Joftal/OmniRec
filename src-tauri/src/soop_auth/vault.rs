//! Passwords never enter the settings database. Bind an opaque reference to the
//! running configuration so a copied database cannot silently use its secrets.
use super::{AppError, Result};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

static PROFILE: OnceLock<String> = OnceLock::new();
fn profile_id(path: &std::path::Path) -> Result<String> {
    let path = std::fs::canonicalize(path).map_err(|_| unavailable())?;
    if !path.is_dir() {
        return Err(unavailable());
    }
    Ok(Sha256::digest(path.as_os_str().as_encoded_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
pub fn init(path: &std::path::Path) {
    // 解析失败保持不可用。绝不改用未规范化的相对路径创建另一个凭据命名空间。
    if let Ok(profile) = profile_id(path) {
        let _ = PROFILE.set(profile);
    }
}
pub(super) fn service() -> Result<String> {
    let profile = PROFILE.get().ok_or_else(unavailable)?;
    Ok(format!(
        "com.omnirec.desktop.soop.{}.{}",
        if cfg!(debug_assertions) { "dev" } else { "app" },
        profile
    ))
}
fn unavailable() -> AppError {
    AppError::Platform {
        code: "soop_storage",
        message: "SOOP 安全存储不可用，请解锁系统凭据库或取消记住密码".into(),
    }
}
fn validate_reference(key: &str) -> Result<()> {
    uuid::Uuid::parse_str(key)
        .ok()
        .filter(|id| id.to_string() == key)
        .map(|_| ())
        .ok_or_else(unavailable)
}

#[cfg(any(windows, test))]
fn validate_windows_blob(size: usize) -> Result<()> {
    if size == 0 {
        return Err(unavailable());
    }
    if size > 2560 {
        return Err(AppError::Platform {
            code: "soop_storage_capacity",
            message: "SOOP 凭据超出系统单条容量，未保存".into(),
        });
    }
    Ok(())
}

pub fn put(key: &str, data: &[u8]) -> Result<()> {
    validate_reference(key)?;
    if data.is_empty() {
        return Err(unavailable());
    }
    let service = service()?;
    put_verified(
        data,
        || os::set(&service, key, data),
        || os::get(&service, key),
    )
}

// 此时引用还未写入账号或房间表。即使系统报告写入成功，无法原样取回也不能替换旧绑定。
fn put_verified(
    data: &[u8],
    store: impl FnOnce() -> Result<()>,
    read: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<()> {
    store()?;
    let stored = read()?;
    if stored.as_slice() != data {
        return Err(unavailable());
    }
    Ok(())
}
pub fn read(key: &str) -> Result<Vec<u8>> {
    validate_reference(key)?;
    os::get(&service()?, key)
}
pub fn delete(key: &str) -> Result<()> {
    validate_reference(key)?;
    os::remove(&service()?, key)
}
#[cfg(all(test, target_os = "macos"))]
pub(super) fn os_set_for_test(service: &str, key: &str, data: &[u8]) -> Result<()> {
    validate_reference(key)?;
    put_verified(
        data,
        || os::set(service, key, data),
        || os::get(service, key),
    )
}
#[cfg(all(test, target_os = "macos"))]
pub(super) fn os_get_for_test(service: &str, key: &str) -> Result<Vec<u8>> {
    validate_reference(key)?;
    os::get(service, key)
}
#[cfg(all(test, target_os = "macos"))]
pub(super) fn os_remove_for_test(service: &str, key: &str) -> Result<()> {
    validate_reference(key)?;
    os::remove(service, key)
}
#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use security_framework::passwords as keychain;
    fn options(service: &str, key: &str) -> keychain::PasswordOptions {
        let mut o = keychain::PasswordOptions::new_generic_password(service, key);
        o.set_access_synchronized(Some(false));
        o
    }
    pub fn get(service: &str, key: &str) -> Result<Vec<u8>> {
        keychain::generic_password(options(service, key)).map_err(|_| unavailable())
    }
    pub fn set(service: &str, key: &str, data: &[u8]) -> Result<()> {
        keychain::set_generic_password_options(data, options(service, key))
            .map_err(|_| unavailable())
    }
    pub fn remove(service: &str, key: &str) -> Result<()> {
        match keychain::delete_generic_password_options(options(service, key)) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == -25300 => Ok(()),
            Err(_) => Err(unavailable()),
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use windows_sys::Win32::Security::Credentials::*;
    fn target(service: &str, key: &str) -> Vec<u16> {
        format!("{service}/{key}")
            .encode_utf16()
            .chain([0])
            .collect()
    }
    pub fn get(service: &str, key: &str) -> Result<Vec<u8>> {
        let t = target(service, key);
        let mut ptr = std::ptr::null_mut();
        // SAFETY: the target is terminated, and the returned allocation is released after copying.
        unsafe {
            if CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 {
                return Err(unavailable());
            }
            let item = &*ptr;
            let data = if item.CredentialBlob.is_null()
                || validate_windows_blob(item.CredentialBlobSize as usize).is_err()
            {
                Err(unavailable())
            } else {
                Ok(std::slice::from_raw_parts(
                    item.CredentialBlob,
                    item.CredentialBlobSize as usize,
                )
                .to_vec())
            };
            CredFree(ptr.cast());
            data
        }
    }
    pub fn set(service: &str, key: &str, data: &[u8]) -> Result<()> {
        validate_windows_blob(data.len())?;
        let mut t = target(service, key);
        let mut bytes = data.to_vec();
        // SAFETY: no additional attributes. Target and blob live through CredWriteW.
        unsafe {
            let mut item: CREDENTIALW = std::mem::zeroed();
            item.Type = CRED_TYPE_GENERIC;
            item.TargetName = t.as_mut_ptr();
            item.Persist = CRED_PERSIST_LOCAL_MACHINE;
            item.CredentialBlobSize = bytes.len() as u32;
            item.CredentialBlob = bytes.as_mut_ptr();
            if CredWriteW(&item, 0) == 0 {
                return Err(unavailable());
            }
        }
        Ok(())
    }
    pub fn remove(service: &str, key: &str) -> Result<()> {
        let t = target(service, key);
        // SAFETY: no wildcard, only this UUID in the current profile.
        unsafe {
            if CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0) == 0
                && windows_sys::Win32::Foundation::GetLastError() != 1168
            {
                return Err(unavailable());
            }
        }
        Ok(())
    }
}
#[cfg(not(any(target_os = "macos", windows)))]
mod os {
    use super::*;
    pub fn get(_: &str, _: &str) -> Result<Vec<u8>> {
        Err(unavailable())
    }
    pub fn set(_: &str, _: &str, _: &[u8]) -> Result<()> {
        Err(unavailable())
    }
    pub fn remove(_: &str, _: &str) -> Result<()> {
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_vault_refuses_locked_missing_and_truncated_writes() {
        let sample = uuid::Uuid::new_v4();
        let bytes = sample.as_bytes();
        assert!(
            put_verified(bytes, || Err(unavailable()), || panic!("read after denial")).is_err()
        );
        assert!(put_verified(bytes, || Ok(()), || Err(unavailable())).is_err());
        assert!(put_verified(bytes, || Ok(()), || Ok(bytes[..8].to_vec())).is_err());
        assert!(put_verified(bytes, || Ok(()), || Ok(bytes.to_vec())).is_ok());
    }

    #[test]
    fn soop_vault_profiles_and_serialized_capacity_are_isolated() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("old");
        let second = root.path().join("moved");
        std::fs::create_dir(&first).unwrap();
        let original = profile_id(&first).unwrap();
        assert_eq!(original, profile_id(&first.join(".")).unwrap());
        std::fs::rename(&first, &second).unwrap();
        assert!(profile_id(&first).is_err());
        assert_ne!(original, profile_id(&second).unwrap());
        let id = uuid::Uuid::new_v4();
        assert!(validate_reference(&id.to_string()).is_ok());
        assert!(validate_reference(&id.simple().to_string()).is_err());
        assert!(validate_windows_blob(0).is_err());
        assert!(validate_windows_blob(2560).is_ok());
        assert_eq!(
            validate_windows_blob(2561).unwrap_err().code(),
            "soop_storage_capacity"
        );
        let serialized = serde_json::to_vec(&(id.to_string(), "測".repeat(850))).unwrap();
        assert!(validate_windows_blob(serialized.len()).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn soop_vault_macos_keychain_roundtrip_and_idempotent_delete() {
        struct Cleanup {
            service: String,
            key: String,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = os::remove(&self.service, &self.key);
            }
        }
        let service = format!("com.omnirec.desktop.soop.test.{}", uuid::Uuid::new_v4());
        let key = uuid::Uuid::new_v4().to_string();
        let payload = serde_json::to_vec(&("soop.room.test", "secret-roundtrip")).unwrap();
        let _guard = Cleanup {
            service: service.clone(),
            key: key.clone(),
        };
        put_verified(
            &payload,
            || os::set(&service, &key, &payload),
            || os::get(&service, &key),
        )
        .unwrap();
        assert_eq!(os::get(&service, &key).unwrap(), payload);
        os::remove(&service, &key).unwrap();
        assert!(os::get(&service, &key).is_err());
        // Deleting a non-existent macOS Keychain item (-25300) must be idempotent.
        os::remove(&service, &key).unwrap();
    }
}
