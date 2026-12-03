use std::ffi::c_void;
use std::io;
use std::os::fd::RawFd;
use std::ptr;

use nix::{errno::Errno, libc};

#[cfg(test)]
use std::path::Path;

type AclPtr = *mut c_void;
type AclEntry = *mut c_void;
type AclPermset = *mut c_void;
type AclFlagset = *mut c_void;

const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
const ACL_FIRST_ENTRY: libc::c_int = 0;
const ACL_NEXT_ENTRY: libc::c_int = -1;
const ACL_EXTENDED_ALLOW: libc::c_int = 1;
const ACL_WRITE_DATA: libc::c_int = 1 << 2;
const ACL_ADD_FILE: libc::c_int = 1 << 2;
const ACL_DELETE: libc::c_int = 1 << 4;
const ACL_APPEND_DATA: libc::c_int = 1 << 5;
const ACL_ADD_SUBDIRECTORY: libc::c_int = 1 << 5;
const ACL_DELETE_CHILD: libc::c_int = 1 << 6;
const ACL_WRITE_ATTRIBUTES: libc::c_int = 1 << 8;
const ACL_WRITE_EXTATTRIBUTES: libc::c_int = 1 << 10;
const ACL_WRITE_SECURITY: libc::c_int = 1 << 12;
const ACL_CHANGE_OWNER: libc::c_int = 1 << 13;
const ACL_ENTRY_FILE_INHERIT: libc::c_int = 1 << 5;
const ACL_ENTRY_ONLY_INHERIT: libc::c_int = 1 << 8;
const ID_TYPE_UID: libc::c_int = 0;

const DIRECTORY_WRITE_PERMISSIONS: [libc::c_int; 5] = [
    ACL_ADD_FILE,
    ACL_ADD_SUBDIRECTORY,
    ACL_DELETE_CHILD,
    ACL_WRITE_SECURITY,
    ACL_CHANGE_OWNER,
];

// Writing a resource fork through an extended attribute changes the
// modification time, so that right counts as well.
const FILE_WRITE_PERMISSIONS: [libc::c_int; 7] = [
    ACL_WRITE_DATA,
    ACL_APPEND_DATA,
    ACL_DELETE,
    ACL_WRITE_ATTRIBUTES,
    ACL_WRITE_EXTATTRIBUTES,
    ACL_WRITE_SECURITY,
    ACL_CHANGE_OWNER,
];

unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> AclPtr;
    fn acl_set_fd_np(fd: libc::c_int, acl: AclPtr, acl_type: libc::c_int) -> libc::c_int;
    fn acl_get_entry(acl: AclPtr, entry_id: libc::c_int, entry: *mut AclEntry) -> libc::c_int;
    fn acl_get_tag_type(entry: AclEntry, tag_type: *mut libc::c_int) -> libc::c_int;
    fn acl_get_permset(entry: AclEntry, permset: *mut AclPermset) -> libc::c_int;
    fn acl_get_perm_np(permset: AclPermset, permission: libc::c_int) -> libc::c_int;
    fn acl_get_flagset_np(entry: AclEntry, flagset: *mut AclFlagset) -> libc::c_int;
    fn acl_get_flag_np(flagset: AclFlagset, flag: libc::c_int) -> libc::c_int;
    fn acl_get_qualifier(entry: AclEntry) -> *mut c_void;
    fn acl_delete_entry(acl: AclPtr, entry: AclEntry) -> libc::c_int;
    fn acl_free(object: *mut c_void) -> libc::c_int;
    fn mbr_uuid_to_id(
        uuid: *const u8,
        id: *mut libc::id_t,
        id_type: *mut libc::c_int,
    ) -> libc::c_int;
}

struct Acl(AclPtr);

impl Acl {
    fn read(fd: RawFd) -> io::Result<Option<Self>> {
        Errno::clear();
        // SAFETY: `fd` is an open descriptor and the requested ACL type is valid on macOS.
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if !acl.is_null() {
            return Ok(Some(Self(acl)));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    fn entry(&self, entry_id: libc::c_int) -> io::Result<Option<AclEntry>> {
        let mut entry = ptr::null_mut();
        Errno::clear();
        // SAFETY: `self.0` is a live ACL and `entry` points to storage for one entry handle.
        if unsafe { acl_get_entry(self.0, entry_id, &mut entry) } == 0 {
            return Ok(Some(entry));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINVAL) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    fn delete(&mut self, entry: AclEntry) -> io::Result<()> {
        // SAFETY: `entry` belongs to this live ACL. Deleting it only mutates the in-memory ACL.
        if unsafe { acl_delete_entry(self.0, entry) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn set_on_fd(&self, fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is open and `self.0` is a live extended ACL.
        if unsafe { acl_set_fd_np(fd, self.0, ACL_TYPE_EXTENDED) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Acl {
    fn drop(&mut self) {
        // SAFETY: this value uniquely owns the ACL returned by `acl_get_fd_np`.
        unsafe {
            acl_free(self.0);
        }
    }
}

struct Qualifier(*mut c_void);

impl Drop for Qualifier {
    fn drop(&mut self) {
        // SAFETY: this value uniquely owns the qualifier returned by `acl_get_qualifier`.
        unsafe {
            acl_free(self.0);
        }
    }
}

fn entry_tag(entry: AclEntry) -> io::Result<libc::c_int> {
    let mut tag = 0;
    // SAFETY: `entry` is a live entry and `tag` points to storage for its tag type.
    if unsafe { acl_get_tag_type(entry, &mut tag) } == 0 {
        Ok(tag)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn entry_has_any_permission(entry: AclEntry, permissions: &[libc::c_int]) -> io::Result<bool> {
    let mut permset = ptr::null_mut();
    // SAFETY: `entry` is live and `permset` points to storage for its permission-set handle.
    if unsafe { acl_get_permset(entry, &mut permset) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &permission in permissions {
        // SAFETY: `permset` belongs to the live entry and `permission` is a macOS ACL constant.
        match unsafe { acl_get_perm_np(permset, permission) } {
            1 => return Ok(true),
            0 => {}
            _ => return Err(io::Error::last_os_error()),
        }
    }
    Ok(false)
}

fn entry_has_flag(entry: AclEntry, flag: libc::c_int) -> io::Result<bool> {
    let mut flagset = ptr::null_mut();
    // SAFETY: `entry` is live and `flagset` points to storage for its flag-set handle.
    if unsafe { acl_get_flagset_np(entry, &mut flagset) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `flagset` belongs to the live entry and `flag` is a macOS ACL constant.
    match unsafe { acl_get_flag_np(flagset, flag) } {
        1 => Ok(true),
        0 => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn entry_is_owner(entry: AclEntry, owner: libc::uid_t) -> bool {
    // SAFETY: `entry` is live. A non-null result is separately owned and freed below.
    let qualifier = unsafe { acl_get_qualifier(entry) };
    if qualifier.is_null() {
        return false;
    }
    let qualifier = Qualifier(qualifier);
    let mut id: libc::id_t = 0;
    let mut id_type = -1;
    // SAFETY: an extended ACL qualifier points to a 16-byte UUID; the output pointers are valid.
    unsafe {
        mbr_uuid_to_id(qualifier.0.cast::<u8>(), &mut id, &mut id_type) == 0
            && id_type == ID_TYPE_UID
            && id == owner
    }
}

pub(super) fn remove_allow_entries(fd: RawFd) -> io::Result<()> {
    let Some(mut acl) = Acl::read(fd)? else {
        return Ok(());
    };
    let mut removed = false;
    loop {
        let mut entry_id = ACL_FIRST_ENTRY;
        let allow = loop {
            let Some(entry) = acl.entry(entry_id)? else {
                break None;
            };
            if entry_tag(entry)? == ACL_EXTENDED_ALLOW {
                break Some(entry);
            }
            entry_id = ACL_NEXT_ENTRY;
        };
        let Some(allow) = allow else {
            break;
        };
        acl.delete(allow)?;
        removed = true;
    }
    if removed {
        acl.set_on_fd(fd)?;
    }
    Ok(())
}

pub(super) fn allows_directory_write_by_other_principal(
    fd: RawFd,
    owner: libc::uid_t,
) -> io::Result<bool> {
    let Some(acl) = Acl::read(fd)? else {
        return Ok(false);
    };
    let mut entry_id = ACL_FIRST_ENTRY;
    while let Some(entry) = acl.entry(entry_id)? {
        if entry_tag(entry)? == ACL_EXTENDED_ALLOW && !entry_is_owner(entry, owner) {
            let writes_directory = !entry_has_flag(entry, ACL_ENTRY_ONLY_INHERIT)?
                && entry_has_any_permission(entry, &DIRECTORY_WRITE_PERMISSIONS)?;
            let writes_inherited_file = entry_has_flag(entry, ACL_ENTRY_FILE_INHERIT)?
                && entry_has_any_permission(entry, &FILE_WRITE_PERMISSIONS)?;
            if writes_directory || writes_inherited_file {
                return Ok(true);
            }
        }
        entry_id = ACL_NEXT_ENTRY;
    }
    Ok(false)
}

#[cfg(test)]
pub(super) fn remove_acl_for_test(path: &Path) {
    let output = std::process::Command::new("/bin/chmod")
        .arg("-N")
        .arg(path)
        .output()
        .expect("/bin/chmod -N runs");
    assert!(
        output.status.success(),
        "/bin/chmod -N failed for {}: stdout={:?}, stderr={:?}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(test)]
pub(super) fn add_entry_for_test(path: &Path, entry: &str) {
    let output = std::process::Command::new("/bin/chmod")
        .arg("+a")
        .arg(entry)
        .arg(path)
        .output()
        .expect("/bin/chmod +a runs");
    assert!(
        output.status.success(),
        "/bin/chmod +a {entry:?} failed for {}: stdout={:?}, stderr={:?}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(test)]
pub(super) fn listing_for_test(path: &Path) -> String {
    let output = std::process::Command::new("/bin/ls")
        .arg("-lde")
        .arg(path)
        .output()
        .expect("/bin/ls -lde runs");
    assert!(
        output.status.success(),
        "/bin/ls -lde failed for {}: stdout={:?}, stderr={:?}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("ACL listing is UTF-8")
}
