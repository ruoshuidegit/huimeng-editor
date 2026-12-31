//! 跨平台本地凭据加密存储（零明文落盘，支持旧明文 JSON 自动迁移与覆写删除）。
//!
//! - Windows：调用 DPAPI (`CryptProtectData` / `CryptUnprotectData`) 绑定当前用户与主机 SID。
//! - macOS / Unix：基于设备硬件 UUID + UID + HKDF-SHA256 派生密钥，使用 ChaCha20-Poly1305
//!   落盘加密（权限 `0o600`），避免无付费证书模式下触发钥匙串授权弹窗。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Serialize;

use super::model::EditorError;

const MAX_SECURE_WIPE_BYTES: u64 = 1024 * 1024;
#[cfg(not(target_os = "windows"))]
const UNIX_MAGIC: &[u8] = b"HMV1U";
#[cfg(target_os = "windows")]
const WIN_MAGIC: &[u8] = b"HMV1W";

#[cfg(target_os = "windows")]
mod platform {
    use std::path::Path;
    use std::ptr;
    use std::sync::OnceLock;

    type Hkey = *mut core::ffi::c_void;
    const HKEY_LOCAL_MACHINE: Hkey = -2147483646i32 as isize as Hkey;
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WOW64_64KEY: u32 = 0x0000_0100;
    const ERROR_SUCCESS: i32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const MAX_REG_VALUE_BYTES: u32 = 4096;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *const u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            data_descr: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *mut core::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            data_descr: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *mut core::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    pub fn encrypt(namespace: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut entropy = format!("huimeng-vault-v1:{namespace}").into_bytes();
        let in_blob = DataBlob {
            cb_data: u32::try_from(plaintext.len()).map_err(|_| "凭据数据过大")?,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let entropy_blob = DataBlob {
            cb_data: u32::try_from(entropy.len()).map_err(|_| "命名空间过长")?,
            pb_data: entropy.as_mut_ptr(),
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return Err("系统凭据保护加密失败".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let mut out = Vec::with_capacity(super::WIN_MAGIC.len() + slice.len());
        out.extend_from_slice(super::WIN_MAGIC);
        out.extend_from_slice(slice);
        unsafe {
            let _ = LocalFree(out_blob.pb_data.cast());
        }
        Ok(out)
    }

    pub fn decrypt(namespace: &str, raw: &[u8]) -> Option<Vec<u8>> {
        let body = raw.strip_prefix(super::WIN_MAGIC)?;
        if body.is_empty() {
            return None;
        }
        let mut entropy = format!("huimeng-vault-v1:{namespace}").into_bytes();
        let in_blob = DataBlob {
            cb_data: u32::try_from(body.len()).ok()?,
            pb_data: body.as_ptr() as *mut u8,
        };
        let entropy_blob = DataBlob {
            cb_data: u32::try_from(entropy.len()).ok()?,
            pb_data: entropy.as_mut_ptr(),
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let plain = slice.to_vec();
        unsafe {
            let _ = LocalFree(out_blob.pb_data.cast());
        }
        Some(plain)
    }

    struct RegKeyGuard(Hkey);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn utf16_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_machine_guid_win32() -> Option<String> {
        let subkey = utf16_nul(r"SOFTWARE\Microsoft\Cryptography");
        let value_name = utf16_nul("MachineGuid");
        let mut hkey: Hkey = ptr::null_mut();
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut hkey,
            )
        };
        if open_rc != ERROR_SUCCESS || hkey.is_null() {
            return None;
        }
        let key_guard = RegKeyGuard(hkey);

        let mut value_type: u32 = 0;
        let mut cb_data: u32 = 0;
        let size_rc = unsafe {
            RegQueryValueExW(
                key_guard.0,
                value_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                ptr::null_mut(),
                &mut cb_data,
            )
        };
        if size_rc != ERROR_SUCCESS
            || !matches!(value_type, REG_SZ | REG_EXPAND_SZ)
            || !(2..=MAX_REG_VALUE_BYTES).contains(&cb_data)
        {
            return None;
        }

        let mut buf = vec![0u8; cb_data as usize];
        let read_rc = unsafe {
            RegQueryValueExW(
                key_guard.0,
                value_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                buf.as_mut_ptr(),
                &mut cb_data,
            )
        };
        if read_rc != ERROR_SUCCESS || !matches!(value_type, REG_SZ | REG_EXPAND_SZ) {
            return None;
        }
        let used = (cb_data as usize).min(buf.len());
        super::decode_win32_reg_sz_utf16(&buf[..used])
    }

    pub fn read_machine_anchor() -> String {
        static ANCHOR: OnceLock<String> = OnceLock::new();
        ANCHOR
            .get_or_init(|| {
                let comp = std::env::var("COMPUTERNAME").unwrap_or_default();
                let user = std::env::var("USERNAME").unwrap_or_default();
                if let Some(guid) = read_machine_guid_win32() {
                    return format!("win:{guid}:{user}");
                }
                if let Ok(res) = crate::editor_core::ffmpeg::make_command(Path::new("reg"))
                    .args([
                        "query",
                        r"HKLM\SOFTWARE\Microsoft\Cryptography",
                        "/v",
                        "MachineGuid",
                    ])
                    .output()
                {
                    let text = String::from_utf8_lossy(&res.stdout);
                    if let Some(guid) = super::parse_reg_query_machine_guid(&text) {
                        return format!("win:{guid}:{user}");
                    }
                }
                format!("win-fallback:{comp}:{user}")
            })
            .clone()
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use std::process::Command;
    use std::sync::OnceLock;

    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
    use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
    use ring::rand::{SecureRandom, SystemRandom};
    use zeroize::Zeroize;

    struct Key32;
    impl KeyType for Key32 {
        fn len(&self) -> usize {
            32
        }
    }

    pub fn read_machine_anchor() -> String {
        static ANCHOR: OnceLock<String> = OnceLock::new();
        ANCHOR
            .get_or_init(|| {
                #[cfg(target_os = "macos")]
                {
                    if let Ok(out) = Command::new("/usr/sbin/ioreg")
                        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
                        .output()
                    {
                        let text = String::from_utf8_lossy(&out.stdout);
                        for line in text.lines() {
                            if line.contains("IOPlatformUUID") {
                                if let Some((_, rhs)) = line.split_once('=') {
                                    let uuid = rhs.trim().trim_matches('"').trim();
                                    if !uuid.is_empty() {
                                        return format!("mac:{uuid}");
                                    }
                                }
                            }
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    for p in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
                        if let Ok(id) = std::fs::read_to_string(p) {
                            let clean = id.trim();
                            if !clean.is_empty() {
                                return format!("linux:{clean}");
                            }
                        }
                    }
                }
                let host = std::env::var("HOSTNAME").unwrap_or_default();
                let user = std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .unwrap_or_default();
                format!("fallback:{host}:{user}")
            })
            .clone()
    }

    fn read_user_anchor() -> String {
        static USER_ID: OnceLock<String> = OnceLock::new();
        USER_ID
            .get_or_init(|| {
                if let Ok(out) = Command::new("id").arg("-u").output() {
                    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !uid.is_empty() {
                        return uid;
                    }
                }
                std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .unwrap_or_else(|_| "unknown".to_string())
            })
            .clone()
    }

    fn derive_key(namespace: &str) -> Result<[u8; 32], String> {
        let mut ikm = format!(
            "hm-vault-v1|{}|{}|{}",
            read_machine_anchor(),
            read_user_anchor(),
            namespace
        )
        .into_bytes();
        let salt = Salt::new(HKDF_SHA256, b"huimeng-desktop-secure-store-v1");
        let prk = salt.extract(&ikm);
        ikm.zeroize();
        let info = [b"HMV1:".as_slice(), namespace.as_bytes()];
        let okm = prk
            .expand(&info, Key32)
            .map_err(|_| "派生凭据密钥失败".to_string())?;
        let mut key = [0u8; 32];
        okm.fill(&mut key)
            .map_err(|_| "填充凭据密钥失败".to_string())?;
        Ok(key)
    }

    fn aad_bytes(namespace: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(5 + namespace.len());
        aad.extend_from_slice(b"HMV1:");
        aad.extend_from_slice(namespace.as_bytes());
        aad
    }

    pub fn encrypt(namespace: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut key_bytes = derive_key(namespace)?;
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| "初始化凭据加密器失败".to_string())?;
        key_bytes.zeroize();
        let key = LessSafeKey::new(unbound);

        let rng = SystemRandom::new();
        let mut nonce_bytes = [0u8; 12];
        rng.fill(&mut nonce_bytes)
            .map_err(|_| "生成凭据随机数失败".to_string())?;

        let mut buf = plaintext.to_vec();
        let aad = aad_bytes(namespace);
        let res = key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_slice()),
            &mut buf,
        );
        if res.is_err() {
            buf.zeroize();
            return Err("加密凭据数据失败".to_string());
        }

        let mut out = Vec::with_capacity(super::UNIX_MAGIC.len() + 12 + buf.len());
        out.extend_from_slice(super::UNIX_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&buf);
        buf.zeroize();
        Ok(out)
    }

    pub fn decrypt(namespace: &str, raw: &[u8]) -> Option<Vec<u8>> {
        let rest = raw.strip_prefix(super::UNIX_MAGIC)?;
        if rest.len() < 12 + CHACHA20_POLY1305.tag_len() {
            return None;
        }
        let nonce_bytes: [u8; 12] = rest[..12].try_into().ok()?;
        let mut buf = rest[12..].to_vec();

        let mut key_bytes = derive_key(namespace).ok()?;
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).ok()?;
        key_bytes.zeroize();
        let key = LessSafeKey::new(unbound);
        let aad = aad_bytes(namespace);
        let plain = match key.open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_slice()),
            &mut buf,
        ) {
            Ok(slice) => slice.to_vec(),
            Err(_) => {
                buf.zeroize();
                return None;
            }
        };
        buf.zeroize();
        Some(plain)
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn decode_win32_reg_sz_utf16(bytes: &[u8]) -> Option<String> {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let code = u16::from_le_bytes([chunk[0], chunk[1]]);
        if code == 0 {
            break;
        }
        units.push(code);
    }
    let decoded = String::from_utf16_lossy(&units);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn parse_reg_query_machine_guid(output: &str) -> Option<&str> {
    for line in output.lines() {
        if line.contains("MachineGuid") {
            if let Some(val) = line.split_whitespace().last() {
                let trimmed = val.trim();
                if !trimmed.is_empty() && trimmed != "MachineGuid" && trimmed != "REG_SZ" {
                    return Some(trimmed);
                }
            }
        }
    }
    None
}

pub(crate) fn read_machine_anchor_pub() -> String {
    platform::read_machine_anchor()
}

pub fn secure_delete_file(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_file() && meta.len() > 0 && meta.len() <= MAX_SECURE_WIPE_BYTES {
            if let Ok(mut file) = OpenOptions::new().write(true).open(path) {
                let zeros = vec![0u8; 4096];
                let mut left = meta.len();
                while left > 0 {
                    let n = (left as usize).min(zeros.len());
                    if file.write_all(&zeros[..n]).is_err() {
                        break;
                    }
                    left -= n as u64;
                }
                let _ = file.sync_all();
            }
        }
    }
    let _ = fs::remove_file(path);
}

pub fn save_encrypted_json<T: Serialize>(
    enc_path: &Path,
    legacy_plain_path: Option<&Path>,
    namespace: &str,
    value: &T,
) -> Result<(), EditorError> {
    use zeroize::Zeroize;

    if let Some(parent) = enc_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建凭据目录失败: {e}")))?;
    }
    let mut plain = serde_json::to_vec(value)
        .map_err(|e| EditorError::io_error(format!("序列化凭据数据失败: {e}")))?;
    let sealed = platform::encrypt(namespace, &plain);
    plain.zeroize();
    let sealed = sealed.map_err(EditorError::io_error)?;

    let tmp_name = format!(
        ".{}-{}.tmp",
        enc_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("vault.enc"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = enc_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| EditorError::io_error(format!("创建临时凭据文件失败: {e}")))?;
    let write_res = file.write_all(&sealed).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(EditorError::io_error(format!("写入凭据文件失败: {e}")));
    }
    if let Err(e) = fs::rename(&tmp_path, enc_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(EditorError::io_error(format!("保存凭据文件失败: {e}")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(enc_path, fs::Permissions::from_mode(0o600));
    }

    if let Some(legacy) = legacy_plain_path {
        if legacy != enc_path && legacy.exists() {
            secure_delete_file(legacy);
        }
    }
    Ok(())
}

pub fn load_encrypted_or_migrate_json<T: DeserializeOwned + Serialize>(
    enc_path: &Path,
    legacy_plain_path: Option<&Path>,
    namespace: &str,
) -> Option<T> {
    use zeroize::Zeroize;

    if enc_path.is_file() {
        let raw = fs::read(enc_path).ok()?;
        let mut plain = platform::decrypt(namespace, &raw)?;
        let parsed = serde_json::from_slice::<T>(&plain).ok();
        plain.zeroize();
        return parsed;
    }

    let legacy = legacy_plain_path?;
    if !legacy.is_file() {
        return None;
    }
    let mut raw_legacy = fs::read(legacy).ok()?;
    let parsed = serde_json::from_slice::<T>(&raw_legacy).ok();
    raw_legacy.zeroize();
    let value = parsed?;
    if save_encrypted_json(enc_path, Some(legacy), namespace, &value).is_err() {
        return Some(value);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct DummySecret {
        token: String,
        api_key: String,
    }

    #[test]
    fn encrypts_without_plaintext_rejects_tamper_and_namespace_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let enc = dir.path().join("vault.enc");
        let secret = DummySecret {
            token: "super-secret-jwt-value".into(),
            api_key: "sk-plain-must-not-appear".into(),
        };

        save_encrypted_json(&enc, None, "cloud-session", &secret).unwrap();
        let raw = fs::read(&enc).unwrap();
        let raw_lossy = String::from_utf8_lossy(&raw);
        assert!(!raw_lossy.contains("super-secret-jwt-value"));
        assert!(!raw_lossy.contains("sk-plain-must-not-appear"));

        let loaded: DummySecret =
            load_encrypted_or_migrate_json(&enc, None, "cloud-session").unwrap();
        assert_eq!(loaded, secret);

        // Wrong namespace must fail decryption.
        assert!(load_encrypted_or_migrate_json::<DummySecret>(&enc, None, "scoring-config").is_none());

        // Tampering any byte in ciphertext must fail decryption.
        let mut tampered = raw.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x55;
        fs::write(&enc, tampered).unwrap();
        assert!(load_encrypted_or_migrate_json::<DummySecret>(&enc, None, "cloud-session").is_none());
    }

    #[test]
    fn migrates_legacy_plaintext_json_and_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let enc = dir.path().join("config.enc");
        let legacy = dir.path().join("config.json");
        let secret = DummySecret {
            token: "legacy-tok".into(),
            api_key: "legacy-ark-key".into(),
        };
        fs::write(&legacy, serde_json::to_vec(&secret).unwrap()).unwrap();

        let loaded: DummySecret =
            load_encrypted_or_migrate_json(&enc, Some(&legacy), "scoring-config").unwrap();
        assert_eq!(loaded, secret);
        assert!(enc.is_file());
        assert!(!legacy.exists());
        let enc_bytes = fs::read(&enc).unwrap();
        assert!(!String::from_utf8_lossy(&enc_bytes).contains("legacy-ark-key"));
    }

    #[test]
    fn decodes_win32_utf16_reg_sz_values() {
        let to_utf16_le = |s: &str| -> Vec<u8> {
            s.encode_utf16().flat_map(u16::to_le_bytes).collect()
        };
        let mut uuid_nul = to_utf16_le("12345678-1234-1234-1234-1234567890ab\0ignored");
        uuid_nul.push(0xAA); // odd trailing byte must be ignored
        assert_eq!(
            decode_win32_reg_sz_utf16(&uuid_nul).as_deref(),
            Some("12345678-1234-1234-1234-1234567890ab")
        );

        let padded = to_utf16_le("  abcd-ef01  \0\0");
        assert_eq!(decode_win32_reg_sz_utf16(&padded).as_deref(), Some("abcd-ef01"));

        assert_eq!(decode_win32_reg_sz_utf16(&[]), None);
        assert_eq!(decode_win32_reg_sz_utf16(&[0, 0]), None);
        assert_eq!(decode_win32_reg_sz_utf16(&to_utf16_le("   \0")), None);
    }

    #[test]
    fn parses_reg_query_machine_guid_output() {
        let sample = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Cryptography\r\n    MachineGuid    REG_SZ    12345678-aaaa-bbbb-cccc-000011112222\r\n";
        assert_eq!(
            parse_reg_query_machine_guid(sample),
            Some("12345678-aaaa-bbbb-cccc-000011112222")
        );
        assert_eq!(parse_reg_query_machine_guid("    MachineGuid    REG_SZ    \r\n"), None);
        assert_eq!(parse_reg_query_machine_guid("    OtherKey    REG_SZ    value\r\n"), None);
        assert_eq!(parse_reg_query_machine_guid(""), None);
    }
}
