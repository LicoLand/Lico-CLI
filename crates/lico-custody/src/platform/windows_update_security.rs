use anyhow::{Result, ensure};
use std::{
    ffi::c_void,
    io,
    os::windows::{
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{addr_of, null_mut},
};
use widestring::{U16CStr, U16CString};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
        *,
    },
    Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn sid_text(sid: PSID) -> Result<String> {
    let mut text = null_mut();
    ensure!(
        !sid.is_null() && unsafe { ConvertSidToStringSidW(sid, &mut text) } != 0,
        "Windows identity unavailable"
    );
    let _allocation = Local(text.cast());
    Ok(unsafe { U16CStr::from_ptr_str(text) }.to_string()?)
}

fn current_user() -> Result<String> {
    let mut raw = null_mut();
    ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } != 0,
        "Windows process token unavailable"
    );
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    // The token's single SID and SID_AND_ATTRIBUTES both fit this aligned buffer.
    let mut buf = [0usize; 64];
    let mut used = 0;
    ensure!(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut used,
            )
        } != 0,
        "Windows token user unavailable"
    );
    sid_text(unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid })
}

pub fn listener_options() -> io::Result<interprocess::local_socket::ListenerOptions<'static>> {
    use interprocess::{
        local_socket::ListenerOptions,
        os::windows::{local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor},
    };
    let sid = current_user().map_err(io::Error::other)?;
    let text = U16CString::from_str(format!("D:P(A;;GA;;;{sid})")).map_err(io::Error::other)?;
    Ok(ListenerOptions::new().security_descriptor(SecurityDescriptor::deserialize(&text)?))
}

pub(crate) fn trusted_path(path: &Path) -> Result<()> {
    let user = current_user()?;
    let trusted = |sid: PSID| -> Result<bool> {
        let sid = sid_text(sid)?;
        Ok(sid == user
            || matches!(
                sid.as_str(),
                "S-1-5-18" | "S-1-5-32-544"
            // The Windows Modules Installer owns protected system directories.
            | "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
            ))
    };
    for dir in path.ancestors() {
        let meta = std::fs::symlink_metadata(dir)?;
        ensure!(
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "untrusted update reparse point"
        );
        let name = U16CString::from_os_str(dir.as_os_str())?;
        let (mut owner, mut acl, mut desc) = (null_mut(), null_mut(), null_mut());
        ensure!(
            unsafe {
                GetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut owner,
                    null_mut(),
                    &mut acl,
                    null_mut(),
                    &mut desc,
                )
            } == 0,
            "update permissions unavailable"
        );
        let _allocation = Local(desc);
        ensure!(
            trusted(owner)? && !acl.is_null(),
            "untrusted update owner or DACL"
        );
        let mut read_only = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
        // On ancestors, creating a distinct child does not grant delete-child
        // or any access to this existing child. At the leaf, refuse creation rights.
        if dir != path && meta.is_dir() {
            read_only |= 0x2 | 0x4;
        }
        for i in 0..unsafe { (*acl).AceCount } {
            let mut ace = null_mut();
            ensure!(
                unsafe { GetAce(acl, i.into(), &mut ace) } != 0,
                "invalid update ACL"
            );
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            ensure!(
                u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE,
                "unsupported update ACL"
            );
            let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            if allowed.Mask & !read_only != 0 {
                let sid = addr_of!(allowed.SidStart).cast_mut().cast();
                ensure!(
                    trusted(sid)? || sid_text(sid)? == "S-1-3-4",
                    "writable update ancestor"
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    let sid = current_user()?;
    let text = U16CString::from_str(format!("D:P(A;OICI;FA;;;{sid})"))?;
    use interprocess::os::windows::security_descriptor::{
        AsSecurityDescriptor, SecurityDescriptor,
    };
    let sd = SecurityDescriptor::deserialize(&text)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_sd().cast_mut(),
        bInheritHandle: 0,
    };
    let name = U16CString::from_os_str(path.as_os_str())?;
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::CreateDirectoryW(name.as_ptr(), &attributes)
    } == 0
    {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
        trusted_path(path)?;
        let mut acl = null_mut();
        let (mut present, mut defaulted) = (0, 0);
        ensure!(
            unsafe {
                GetSecurityDescriptorDacl(
                    attributes.lpSecurityDescriptor,
                    &mut present,
                    &mut acl,
                    &mut defaulted,
                )
            } != 0
                && present != 0
                && !acl.is_null(),
            "private update DACL unavailable"
        );
        ensure!(
            unsafe {
                Authorization::SetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null_mut(),
                )
            } == 0,
            "could not secure update directory"
        );
    }
    Ok(())
}
