//! Sandbox directory canonicalization, disjointness validation, and Windows
//! ACL provisioning without administrator elevation.
//!
//! DSH's `windows-acl` restricted-token sandbox requires:
//! 1. The temp root directory MUST be strictly disjoint from the workspace root
//!    (neither equal nor ancestor/descendant of the other).
//! 2. The current user token MUST hold effective `WRITE_DAC` and `WRITE_OWNER`
//!    on both directories so `SetNamedSecurityInfoW` can apply capability-SID
//!    allow ACEs and the Low integrity mandatory label.
//!
//! On Windows non-system drives (e.g. `E:\`), default inherited NTFS ACLs grant
//! `Authenticated Users:(M)` (Modify only, no `WRITE_OWNER`). Because the
//! non-elevated creator owns newly created directories (implicit `WRITE_DAC`),
//! granting the current user SID explicit `(OI)(CI)F` on that managed directory
//! succeeds without elevation and unlocks `WRITE_OWNER` for DSH's sandbox.
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Canonicalize an existing directory path and strip Windows `\\?\` verbatim
/// prefixes so Node.js, PowerShell, and game engines see identical Win32 paths.
pub fn normalize_dir_path(path: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize directory {}", path.display()))?;
    Ok(strip_verbatim_prefix(canonical))
}

pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Normalize a path for case-insensitive containment comparison on Windows.
fn comparison_key(path: &Path) -> String {
    let stripped = strip_verbatim_prefix(path.to_path_buf());
    let mut s = stripped.to_string_lossy().replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    #[cfg(windows)]
    {
        s.make_ascii_lowercase();
    }
    s
}

/// Returns true if `ancestor` is equal to or strictly contains `candidate`.
pub fn path_contains(ancestor: &Path, candidate: &Path) -> bool {
    let a = comparison_key(ancestor);
    let b = comparison_key(candidate);
    if a == b {
        return true;
    }
    if a.ends_with('\\') {
        b.starts_with(&a)
    } else {
        b.starts_with(&format!("{a}\\"))
    }
}

/// Verify that workspace and temp directories are strictly disjoint in both
/// directions so neither inherits the other's Windows ACL capability grant.
pub fn ensure_disjoint_dirs(workspace: &Path, temp_root: &Path) -> Result<()> {
    ensure!(
        !path_contains(workspace, temp_root) && !path_contains(temp_root, workspace),
        "Windows 沙箱要求临时根目录与工作区严格分离（不能重合或互相包含）：workspace={}, temp={}",
        workspace.display(),
        temp_root.display()
    );
    Ok(())
}

/// Create `path` if missing, canonicalize it, and on Windows verify/prepare
/// `WRITE_DAC | WRITE_OWNER` permissions for the current user without elevation.
pub fn prepare_sandbox_dir(path: &Path, label: &str) -> Result<PathBuf> {
    fs::create_dir_all(path).with_context(|| format!("无法创建{label}目录 {}", path.display()))?;
    let normalized = normalize_dir_path(path)?;
    #[cfg(windows)]
    {
        win::ensure_acl_provisionable(&normalized, label)?;
    }
    #[cfg(not(windows))]
    {
        let _ = label;
    }
    Ok(normalized)
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::ptr::null_mut;

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetLastError() -> u32;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: Handle,
            desired_access: u32,
            token_handle: *mut Handle,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: Handle,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    }

    fn to_wide_null(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Ask the Windows kernel directly whether the current token has both
    /// `WRITE_DAC` and `WRITE_OWNER` on `dir` (the exact rights required by
    /// `SetNamedSecurityInfoW(..., DACL | LABEL)`).
    fn check_write_dac_and_owner(dir: &Path) -> std::result::Result<(), u32> {
        let wide = to_wide_null(dir);
        unsafe {
            let handle = CreateFileW(
                wide.as_ptr(),
                WRITE_DAC | WRITE_OWNER,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                Err(GetLastError())
            } else {
                CloseHandle(handle);
                Ok(())
            }
        }
    }

    /// Return the current user's SID string (e.g. `S-1-5-21-...-1001`).
    pub fn current_user_sid() -> Result<String> {
        unsafe {
            let mut token: Handle = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!(
                    "无法查询当前 Windows 用户令牌（OpenProcessToken Win32 {}）",
                    GetLastError()
                );
            }
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TOKEN_USER_CLASS, null_mut(), 0, &mut needed);
            if needed == 0 {
                let err = GetLastError();
                CloseHandle(token);
                bail!("无法读取用户令牌大小（GetTokenInformation Win32 {err}）");
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                bail!(
                    "无法读取当前用户 SID（GetTokenInformation Win32 {}）",
                    GetLastError()
                );
            }
            let token_user = &*(buf.as_ptr().cast::<TokenUser>());
            let mut wide_ptr: *mut u16 = null_mut();
            if ConvertSidToStringSidW(token_user.user.sid, &mut wide_ptr) == 0 || wide_ptr.is_null()
            {
                bail!(
                    "无法转换当前用户 SID（ConvertSidToStringSidW Win32 {}）",
                    GetLastError()
                );
            }
            let mut len = 0usize;
            while *wide_ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(wide_ptr, len);
            let sid = String::from_utf16_lossy(slice);
            LocalFree(wide_ptr.cast::<c_void>());
            Ok(sid)
        }
    }

    /// Ensure the current user can provision DSH's Windows ACL sandbox on `dir`
    /// without administrator privileges or modifying any ancestor directory.
    pub fn ensure_acl_provisionable(dir: &Path, label: &str) -> Result<()> {
        if check_write_dac_and_owner(dir).is_ok() {
            return Ok(());
        }
        let sid = current_user_sid()?;
        let grant_arg = format!("*{sid}:(OI)(CI)F");
        let output = Command::new("icacls")
            .arg(dir)
            .arg("/grant")
            .arg(&grant_arg)
            .arg("/Q")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("执行 icacls 为{label}目录补充当前用户权限失败"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!(
                "Windows 沙箱{label}目录权限准备失败（{}）：icacls 返回 {}（{}）。\
                 请确认该目录位于 NTFS 分区、归当前普通用户所有且未被显式拒绝权限，或将工作区根目录迁移到当前用户有完全控制权的目录（无需管理员权限）。",
                dir.display(),
                output.status,
                detail
            );
        }
        if let Err(win32) = check_write_dac_and_owner(dir) {
            bail!(
                "Windows 沙箱{label}目录权限校验仍未通过（{}，Win32 错误 {win32}）：当前普通用户缺少 WRITE_DAC/WRITE_OWNER 权限。\
                 可能原因：目录位于非 NTFS 分区、存在显式拒绝规则或归属其他账户。请改用当前用户可完全控制的 NTFS 目录（无需管理员权限）。",
                dir.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_check_rejects_nested_or_identical_paths() {
        let ws = Path::new(r"E:\work\job1\w");
        assert!(ensure_disjoint_dirs(ws, Path::new(r"E:\work\job1\w\_tmp")).is_err());
        assert!(ensure_disjoint_dirs(ws, Path::new(r"E:\work\job1\w")).is_err());
        assert!(ensure_disjoint_dirs(ws, Path::new(r"E:\work\job1")).is_err());
        assert!(ensure_disjoint_dirs(ws, Path::new(r"E:\work\job1\t")).is_ok());
        assert!(ensure_disjoint_dirs(ws, Path::new(r"C:\Users\u\AppData\Local\Temp\t")).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn disjoint_check_is_case_insensitive_on_windows() {
        assert!(ensure_disjoint_dirs(
            Path::new(r"E:\Work\Job1\W"),
            Path::new(r"e:\work\job1\w\_tmp")
        )
        .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn prepare_sandbox_dir_provisions_current_user_rights() {
        let dir = std::env::temp_dir().join(format!(
            "ai-company-acl-prep-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let normalized = prepare_sandbox_dir(&dir, "测试工作区").unwrap();
        assert!(normalized.is_dir());
        assert!(!normalized.to_string_lossy().starts_with(r"\\?\"));
        let _ = fs::remove_dir_all(&dir);
    }
}
