use anyhow::{Result, ensure};
use std::{
    ffi::{CString, c_char, c_int, c_void},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
};

unsafe extern "C" {
    fn acl_get_file(path: *const c_char, kind: c_int) -> *mut c_void;
    fn acl_free(acl: *mut c_void) -> c_int;
    fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
    fn acl_get_permset_mask_np(entry: *mut c_void, mask: *mut u64) -> c_int;
}

struct Acl(*mut c_void);
impl Drop for Acl {
    fn drop(&mut self) {
        unsafe {
            acl_free(self.0);
        }
    }
}

pub(in crate::domain::client_update) fn reject_write_grants(path: &Path) -> Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let raw = unsafe {
        acl_get_file(name.as_ptr(), 0x100 /* ACL_TYPE_EXTENDED */)
    };
    if raw.is_null() {
        // Darwin returns ENOENT for an existing object without an extended ACL.
        ensure!(
            io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
                && std::fs::symlink_metadata(path).is_ok(),
            "update ACL unavailable"
        );
        return Ok(());
    }
    let acl = Acl(raw);
    let mut entry = ptr::null_mut();
    let mut index = 0;
    loop {
        if unsafe { acl_get_entry(acl.0, index, &mut entry) } != 0 {
            ensure!(
                io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL),
                "update ACL unavailable"
            );
            return Ok(());
        }
        let mut tag = 0;
        let mut mask = 0;
        ensure!(
            unsafe { acl_get_tag_type(entry, &mut tag) } == 0
                && unsafe { acl_get_permset_mask_np(entry, &mut mask) } == 0,
            "update ACL unavailable"
        );
        // Only read, execute, list/read attributes, read security, and synchronize.
        const READ_ONLY: u64 = (1 << 1) | (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11) | (1 << 20);
        ensure!(
            tag == 2 || (tag == 1 && mask & !READ_ONLY == 0),
            "writable update ACL"
        );
        index = -1;
    }
}
