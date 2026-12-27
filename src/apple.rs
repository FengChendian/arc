//! The Swift shim is linked only on macOS. Both processes use the signed
//! bundle's App Group and data-protection Keychain access group.
use std::{
    ffi::{CString, c_char},
    io,
    path::PathBuf,
};
use uuid::Uuid;

unsafe extern "C" {
    fn arc_container(out: *mut u8, capacity: usize) -> isize;
    fn arc_keychain(op: i32, id: *const c_char, bytes: *mut u8, len: usize) -> isize;
    fn arc_domain(id: *const c_char, name: *const c_char, remove: bool) -> i32;
}

pub fn container() -> io::Result<PathBuf> {
    let mut buf = [0; 4096];
    let n = unsafe { arc_container(buf.as_mut_ptr(), buf.len()) };
    if n <= 0 || n as usize > buf.len() {
        return Err(io::Error::other(
            "无法打开 Arc 共享容器，请检查应用签名与 App Group",
        ));
    }
    let path = std::str::from_utf8(&buf[..n as usize]).map_err(io::Error::other)?;
    PathBuf::from(path).canonicalize()
}

pub fn workspace() -> io::Result<PathBuf> {
    Ok(container()?
        .join("ArcSync")
        .join(if cfg!(feature = "demo") {
            "demo.json"
        } else {
            "workspace.json"
        }))
}

pub fn domain(id: Uuid, name: &str, remove: bool) -> Result<(), &'static str> {
    let id = CString::new(id.to_string()).unwrap();
    let name = CString::new(name).map_err(|_| "同步盘名称无效")?;
    match unsafe { arc_domain(id.as_ptr(), name.as_ptr(), remove) } {
        0 => Ok(()),
        2 => Err("请在系统设置中启用 Arc 文件提供程序扩展"),
        _ => Err("无法更新 Finder 同步盘，请检查扩展、签名和共享容器权限"),
    }
}

pub mod credentials {
    use super::*;
    use zeroize::Zeroizing;
    const LIMIT: usize = 32 * 1024;

    fn call(op: i32, id: Uuid, buf: &mut [u8]) -> Result<usize, &'static str> {
        let account = CString::new(format!(
            "{}/{id}",
            if cfg!(feature = "demo") { "demo" } else { "s3" }
        ))
        .unwrap();
        let n = unsafe { arc_keychain(op, account.as_ptr(), buf.as_mut_ptr(), buf.len()) };
        if n < 0 || n as usize > buf.len() {
            return Err("无法访问 Arc 钥匙串，请检查登录状态和签名权限");
        }
        Ok(n as usize)
    }
    pub fn write(id: Uuid, blob: &mut [u8]) -> Result<(), &'static str> {
        if blob.len() > LIMIT {
            return Err("凭据过长");
        }
        call(1, id, blob).map(|_| ())
    }
    pub fn read(id: Uuid) -> Result<Zeroizing<Vec<u8>>, &'static str> {
        let mut bytes = Zeroizing::new(vec![0; LIMIT]);
        let n = call(2, id, &mut bytes)?;
        bytes.truncate(n);
        Ok(bytes)
    }
    pub fn delete(id: Uuid) -> Result<(), &'static str> {
        call(3, id, &mut []).map(|_| ())
    }
}
