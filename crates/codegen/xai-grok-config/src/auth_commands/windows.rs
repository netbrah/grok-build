use ::windows::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree};
use ::windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use ::windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use ::windows::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use ::windows::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use ::windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;

struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocates this descriptor with LocalAlloc.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn owned_and_private(file: &File) -> ::windows::core::Result<bool> {
    let writes = GENERIC_ALL.0
        | GENERIC_WRITE.0
        | DELETE.0
        | WRITE_OWNER.0
        | WRITE_DAC.0
        | FILE_WRITE_DATA.0
        | FILE_APPEND_DATA.0
        | FILE_WRITE_ATTRIBUTES.0
        | FILE_WRITE_EA.0
        | FILE_DELETE_CHILD.0;
    // SAFETY: token and security descriptor remain live through all borrowed
    // SID/ACL reads. GetAce bounds-checks each index in the returned DACL.
    unsafe {
        let mut handle = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle)?;
        let _token = OwnedHandle::from_raw_handle(handle.0);
        let mut size = 0;
        let _ = GetTokenInformation(handle, TokenUser, None, 0, &mut size);
        let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            handle,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let user = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut owner = PSID::default();
        let mut acl = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut acl),
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let _descriptor = Descriptor(descriptor);
        if owner.0.is_null() || acl.is_null() || EqualSid(owner, user).is_err() {
            return Ok(false);
        }
        for i in 0..(*acl).AceCount {
            let mut ace = std::ptr::null_mut();
            GetAce(acl, u32::from(i), &mut ace)?;
            match u32::from((*ace.cast::<ACE_HEADER>()).AceType) {
                ACCESS_DENIED_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {
                    let grant = &*ace.cast::<ACCESS_ALLOWED_ACE>();
                    let sid = PSID(std::ptr::addr_of!(grant.SidStart).cast_mut().cast());
                    if grant.Mask & writes != 0
                        && EqualSid(sid, user).is_err()
                        && !IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
                        && !IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
                    {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

fn open_component(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub(super) fn open(home: &Path) -> io::Result<(File, bool)> {
    // No FILE_SHARE_DELETE: pin each ancestor until its child has been opened.
    let ancestors = home
        .ancestors()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(open_component)
        .collect::<io::Result<Vec<_>>>()?;
    let dir = ancestors.last().ok_or(io::ErrorKind::InvalidInput)?;
    let file = open_component(&home.join(crate::USER_CONFIG_FILENAME))?;
    let trusted =
        owned_and_private(dir).unwrap_or(false) && owned_and_private(&file).unwrap_or(false);
    Ok((file, trusted))
}
