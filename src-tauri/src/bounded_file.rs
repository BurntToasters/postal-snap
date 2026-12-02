//! Bounded reads of regular files behind untrusted local paths.
//!
//! Attachment staging, compose-image previews, and MIME construction all
//! read files the user picked or that managed storage resolved. The size on
//! disk is checked before any buffer is allocated, and the stream itself is
//! capped at `limit + 1` bytes so a file that grows after admission is still
//! refused instead of being read without bound. Errors stay generic: paths
//! and operating-system details are never exposed.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use tokio::io::{AsyncRead, AsyncReadExt};

/// Why a bounded file read was refused. Neither variant carries the path
/// nor the underlying operating-system error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedFileError {
    /// The file is known to exceed the limit, or more than `limit` bytes
    /// arrived on the stream.
    TooLarge,
    /// The path is missing, not a regular file, a symlink, or unreadable.
    Unavailable,
}

impl fmt::Display for BoundedFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "That file is too large."),
            Self::Unavailable => write!(f, "That file is unavailable."),
        }
    }
}

impl std::error::Error for BoundedFileError {}

/// Permissions applied before an atomic single-file replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtomicFilePolicy {
    /// Keep existing permissions; new Unix files are owner-only.
    PreserveExisting,
    /// On Unix, keep owner access no broader than before and remove group/other access.
    Private,
}

/// Write a sibling stage and replace the chosen destination only after write,
/// flush, permission, and sync steps succeed.
#[cfg(test)]
pub(crate) fn atomic_replace_file<F>(
    destination: &Path,
    policy: AtomicFilePolicy,
    write: F,
) -> io::Result<()>
where
    F: FnOnce(&mut std::fs::File) -> io::Result<()>,
{
    let snapshot = snapshot_destination(destination)?;
    atomic_replace_file_with_snapshot(destination, snapshot, policy, write)
}

/// Capture the file selected by the user. The open handle anchors an existing
/// destination; `None` anchors an absent destination until commit.
pub(crate) fn snapshot_destination(path: &Path) -> io::Result<AtomicFileSnapshot> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination must be a regular file",
            ))
        }
        Ok(_) => {
            #[cfg(windows)]
            let file = open_file_identity_sync(path)?;
            #[cfg(not(windows))]
            let (file, _) = open_regular_file_sync(path).map_err(bounded_file_io_error)?;
            if !same_open_file(path, &file)? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination changed while opening",
                ));
            }
            Ok(AtomicFileSnapshot { file: Some(file) })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(AtomicFileSnapshot { file: None })
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn open_file_identity_sync(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    let mut options = std::fs::OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);
    let file = options.open(path)?;
    windows_identity_matches_sync(path, &file).map_err(bounded_file_io_error)?;
    let metadata = file.metadata()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination must be a regular file",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowsFileIdentity {
    volume: u32,
    index: u64,
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_identity(file: &std::fs::File) -> io::Result<WindowsFileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
    }
    Ok(WindowsFileIdentity {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

#[cfg(windows)]
fn path_matches_windows_identity(path: &Path, identity: WindowsFileIdentity) -> io::Result<bool> {
    let file = open_file_identity_sync(path)?;
    Ok(windows_identity(&file)? == identity)
}

/// The selected destination identity held open until replacement.
pub(crate) struct AtomicFileSnapshot {
    file: Option<std::fs::File>,
}

/// A private sibling stage whose original handle stays open through commit.
pub(crate) struct AtomicFileStage {
    path: PathBuf,
    file: Option<std::fs::File>,
    #[cfg(windows)]
    identity: WindowsFileIdentity,
}

impl AtomicFileStage {
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn writer_file(&self) -> io::Result<std::fs::File> {
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::other("stage is closed"))?
            .try_clone()
    }

    fn file(&self) -> &std::fs::File {
        self.file.as_ref().expect("stage handle remains open")
    }

    fn file_mut(&mut self) -> &mut std::fs::File {
        self.file.as_mut().expect("stage handle remains open")
    }
}

impl Drop for AtomicFileStage {
    fn drop(&mut self) {
        let same = match self.file.as_ref() {
            Some(file) => verify_stage_unchanged(&self.path, file).is_ok(),
            None => {
                #[cfg(windows)]
                {
                    path_matches_windows_identity(&self.path, self.identity).unwrap_or(false)
                }
                #[cfg(not(windows))]
                {
                    false
                }
            }
        };
        self.file.take();
        if same {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Create and secure a sibling stage before returning it to any writer.
pub(crate) fn create_private_stage(destination: &Path) -> io::Result<AtomicFileStage> {
    let parent = parent_or_dot(destination);
    #[cfg(windows)]
    let security = windows_stage_security::PrivateDescriptor::new()?;
    if destination.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no name",
        ));
    }
    for _ in 0..16 {
        let path = parent.join(format!(".postal-snap-{}.partial", uuid::Uuid::new_v4()));
        #[cfg(not(windows))]
        let opened = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).read(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            options.open(&path)
        };
        #[cfg(windows)]
        let opened = windows_stage_security::create(&path, &security);
        match opened {
            Ok(file) => {
                if let Err(error) = prepare_stage_before_write(&file) {
                    if verify_stage_unchanged(&path, &file).is_ok() {
                        let _ = std::fs::remove_file(&path);
                    }
                    drop(file);
                    return Err(error);
                }
                #[cfg(windows)]
                let identity = match windows_identity(&file) {
                    Ok(identity) => identity,
                    Err(error) => {
                        if verify_stage_unchanged(&path, &file).is_ok() {
                            let _ = std::fs::remove_file(&path);
                        }
                        drop(file);
                        return Err(error);
                    }
                };
                return Ok(AtomicFileStage {
                    path,
                    file: Some(file),
                    #[cfg(windows)]
                    identity,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a private sibling stage",
    ))
}

/// Replace only the destination selected earlier, using the stage handle that
/// was opened before any contents were written.
pub(crate) fn atomic_commit_stage(
    mut stage: AtomicFileStage,
    destination: &Path,
    snapshot: AtomicFileSnapshot,
    policy: AtomicFilePolicy,
) -> io::Result<()> {
    commit_stage(&mut stage, destination, policy, snapshot)
}

/// Write using a destination snapshot captured at selection time.
pub(crate) fn atomic_replace_file_with_snapshot<F>(
    destination: &Path,
    snapshot: AtomicFileSnapshot,
    policy: AtomicFilePolicy,
    write: F,
) -> io::Result<()>
where
    F: FnOnce(&mut std::fs::File) -> io::Result<()>,
{
    let mut stage = create_private_stage(destination)?;
    write(stage.file_mut())?;
    io::Write::flush(stage.file_mut())?;
    stage.file().sync_all()?;
    atomic_commit_stage(stage, destination, snapshot, policy)
}

fn prepare_stage_before_write(stage: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        linux_file_metadata::write_access_acl(stage, None)?;
        stage.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        macos_file_metadata::remove_extended_acl_if_present(stage)?;
        stage.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = stage;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify inherited ACLs on this platform",
        ));
    }
    #[cfg(windows)]
    let _ = stage;
    Ok(())
}

fn commit_stage(
    stage: &mut AtomicFileStage,
    destination: &Path,
    policy: AtomicFilePolicy,
    snapshot: AtomicFileSnapshot,
) -> io::Result<()> {
    if stage.path == destination || parent_or_dot(&stage.path) != parent_or_dot(destination) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic replacement requires a sibling stage",
        ));
    }
    {
        let stage_file = stage.file();
        verify_stage_unchanged(&stage.path, stage_file)?;
        apply_atomic_permissions(stage_file, snapshot.file.as_ref(), policy)?;
        stage_file.sync_all()?;
    }
    verify_destination_unchanged(destination, &snapshot)?;
    #[cfg(windows)]
    {
        // ReplaceFileW opens its replacement for write access. Keep the
        // original writer handle until a verified read-only handle anchors
        // the same file, then release the writer before replacement.
        let (read_handle, _) =
            open_regular_file_sync(&stage.path).map_err(bounded_file_io_error)?;
        if !same_file_handles(stage.file(), &read_handle)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "stage changed before replacement",
            ));
        }
        stage.file.take();
        stage.file = Some(read_handle);
    }
    verify_stage_unchanged(&stage.path, stage.file())?;
    let existing = snapshot.file.is_some();
    #[cfg(windows)]
    {
        // Win32 requires the replacement stage to be closed before it can be
        // opened for the write and security rights used by ReplaceFileW.
        drop(stage.file.take());
    }
    let result = atomic_rename(&stage.path, destination, existing);
    #[cfg(unix)]
    if !existing
        && result.as_ref().is_err_and(|error| {
            error.kind() == io::ErrorKind::Unsupported || error.raw_os_error() == Some(libc::ENOSYS)
        })
    {
        return commit_new_file_without_rename(stage, destination);
    }
    result
}

/// Non-atomic fallback only for new files on volumes without exclusive rename.
#[cfg(unix)]
fn commit_new_file_without_rename(stage: &AtomicFileStage, destination: &Path) -> io::Result<()> {
    use std::{
        io::{Seek, SeekFrom, Write},
        os::unix::fs::OpenOptionsExt,
    };
    let mut source = stage.file().try_clone()?;
    source.seek(SeekFrom::Start(0))?;
    let mut created = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(destination)?;
    let result = (|| {
        io::copy(&mut source, &mut created)?;
        created.flush()?;
        created.sync_all()?;
        if !same_open_file(destination, &created)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination changed during save",
            ));
        }
        Ok(())
    })();
    if result.is_err() && same_open_file(destination, &created).unwrap_or(false) {
        let _ = std::fs::remove_file(destination);
    }
    result
}

fn verify_stage_unchanged(path: &Path, stage_file: &std::fs::File) -> io::Result<()> {
    let (current, _) = open_regular_file_sync(path).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "stage changed before replacement",
        )
    })?;
    if same_file_handles(stage_file, &current)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "stage changed before replacement",
        ))
    }
}

fn verify_destination_unchanged(path: &Path, snapshot: &AtomicFileSnapshot) -> io::Result<()> {
    match snapshot.file.as_ref() {
        Some(original) => {
            let (current, _) = open_regular_file_sync(path).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination changed before replacement",
                )
            })?;
            if same_file_handles(original, &current)? {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination changed before replacement",
                ))
            }
        }
        None => match std::fs::symlink_metadata(path) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination appeared before replacement",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn parent_or_dot(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn bounded_file_io_error(error: BoundedFileError) -> io::Error {
    let kind = match error {
        BoundedFileError::TooLarge => io::ErrorKind::InvalidData,
        BoundedFileError::Unavailable => io::ErrorKind::PermissionDenied,
    };
    io::Error::new(kind, error)
}

fn apply_atomic_permissions(
    stage: &std::fs::File,
    existing: Option<&std::fs::File>,
    policy: AtomicFilePolicy,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let old_metadata = existing.map(std::fs::File::metadata).transpose()?;
        let mode = match (policy, old_metadata.as_ref()) {
            (AtomicFilePolicy::PreserveExisting, Some(metadata)) => metadata.mode() & 0o777,
            (AtomicFilePolicy::Private, Some(metadata)) => metadata.mode() & 0o600,
            (_, None) => 0o600,
        };
        if policy == AtomicFilePolicy::Private {
            // Restrict the stage before any inherited ACL can be applied.
            stage.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        if let (Some(original), Some(metadata)) = (existing, old_metadata.as_ref()) {
            linux_file_metadata::copy_owner_group(original, stage, metadata)?;
            let acl = linux_file_metadata::read_access_acl(original)?;
            let restricted_acl = if policy == AtomicFilePolicy::Private {
                acl.as_deref()
                    .map(linux_file_metadata::restrict_access_acl)
                    .transpose()?
            } else {
                acl
            };
            linux_file_metadata::write_access_acl(stage, restricted_acl.as_deref())?;
        } else {
            // A default directory ACL may have been inherited by the stage.
            linux_file_metadata::write_access_acl(stage, None)?;
        }
        stage.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let old_metadata = existing.map(std::fs::File::metadata).transpose()?;
        if let (Some(original), Some(metadata)) = (existing, old_metadata.as_ref()) {
            macos_file_metadata::copy_owner_group(original, stage, metadata)?;
            let has_acl = macos_file_metadata::copy_extended_acl(original, stage, policy)?;
            if policy == AtomicFilePolicy::Private && has_acl {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot tighten an existing extended ACL safely",
                ));
            }
        } else {
            macos_file_metadata::remove_extended_acl_if_present(stage)?;
        }
        let mode = match (policy, old_metadata.as_ref()) {
            (AtomicFilePolicy::PreserveExisting, Some(metadata)) => metadata.mode() & 0o777,
            (AtomicFilePolicy::Private, Some(metadata)) => metadata.mode() & 0o600,
            (_, None) => 0o600,
        };
        stage.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = (stage, existing, policy);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify owner, group, and ACL preservation on this platform",
        ));
    }
    #[cfg(windows)]
    let _ = (stage, existing, policy);
    #[cfg(not(any(unix, windows)))]
    if let (AtomicFilePolicy::PreserveExisting, Some(original)) = (policy, existing) {
        stage.set_permissions(original.metadata()?.permissions())?;
    }
    Ok(())
}

fn same_open_file(path: &Path, file: &std::fs::File) -> io::Result<bool> {
    let (current, _) = open_regular_file_sync(path).map_err(bounded_file_io_error)?;
    same_file_handles(file, &current)
}

#[cfg(unix)]
fn same_file_handles(left: &std::fs::File, right: &std::fs::File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let left = left.metadata()?;
    let right = right.metadata()?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(windows)]
fn same_file_handles(left: &std::fs::File, right: &std::fs::File) -> io::Result<bool> {
    let left = same_file::Handle::from_file(left.try_clone()?)?;
    let right = same_file::Handle::from_file(right.try_clone()?)?;
    Ok(left == right)
}

#[cfg(not(any(unix, windows)))]
fn same_file_handles(left: &std::fs::File, right: &std::fs::File) -> io::Result<bool> {
    let left = left.metadata()?;
    let right = right.metadata()?;
    Ok(left.len() == right.len() && left.modified()? == right.modified()?)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux_file_metadata {
    use std::{ffi::CString, fs::File, io, os::fd::AsRawFd, os::unix::fs::MetadataExt};

    pub(super) fn copy_owner_group(
        _original: &File,
        stage: &File,
        metadata: &std::fs::Metadata,
    ) -> io::Result<()> {
        let current = stage.metadata()?;
        if current.uid() != metadata.uid() || current.gid() != metadata.gid() {
            let result = unsafe { libc::fchown(stage.as_raw_fd(), metadata.uid(), metadata.gid()) };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(super) fn read_access_acl(file: &File) -> io::Result<Option<Vec<u8>>> {
        let name = CString::new("system.posix_acl_access").expect("static xattr name");
        let fd = file.as_raw_fd();
        let size = unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::ENODATA) | Some(libc::ENOTSUP)
            ) {
                return Ok(None);
            }
            return Err(error);
        }
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty access ACL cannot be copied safely",
            ));
        }
        let mut value = vec![0_u8; size as usize];
        let read =
            unsafe { libc::fgetxattr(fd, name.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
        if read < 0 {
            return Err(io::Error::last_os_error());
        }
        if read as usize != value.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACL changed while being copied",
            ));
        }
        Ok(Some(value))
    }

    pub(super) fn restrict_access_acl(acl: &[u8]) -> io::Result<Vec<u8>> {
        const VERSION: u32 = 0x0002;
        const ACL_GROUP_OBJ: u16 = 0x0004;
        const ACL_MASK: u16 = 0x0010;
        if acl.len() < 4 || !(acl.len() - 4).is_multiple_of(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "access ACL has an unsupported shape",
            ));
        }
        if u32::from_ne_bytes(acl[..4].try_into().unwrap()) != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "access ACL has an unsupported version",
            ));
        }
        let mut restricted = acl.to_vec();
        for entry in restricted[4..].as_chunks_mut::<8>().0 {
            let tag = u16::from_ne_bytes(entry[..2].try_into().unwrap());
            if tag == ACL_GROUP_OBJ || tag == ACL_MASK {
                entry[2..4].copy_from_slice(&0_u16.to_ne_bytes());
            }
        }
        Ok(restricted)
    }

    pub(super) fn write_access_acl(file: &File, acl: Option<&[u8]>) -> io::Result<()> {
        let name = CString::new("system.posix_acl_access").expect("static xattr name");
        let fd = file.as_raw_fd();
        match acl {
            Some(value) => {
                let result = unsafe {
                    libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
                };
                if result != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            None => {
                let result = unsafe { libc::fremovexattr(fd, name.as_ptr()) };
                if result != 0 {
                    let error = io::Error::last_os_error();
                    if !matches!(
                        error.raw_os_error(),
                        Some(libc::ENODATA) | Some(libc::ENOTSUP)
                    ) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_file_metadata {
    use std::{ffi::c_void, fs::File, io, os::fd::AsRawFd, os::unix::fs::MetadataExt};

    const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

    const FILESEC_ACL: libc::c_int = 5;
    const ACL_REMOVE_SENTINEL: *const c_void = std::ptr::without_provenance(1);

    #[link(name = "System")]
    extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: libc::c_int, acl: *mut c_void, kind: libc::c_int) -> libc::c_int;
        fn acl_free(acl: *mut c_void) -> libc::c_int;
        fn __error() -> *mut libc::c_int;
        fn filesec_init() -> *mut c_void;
        fn filesec_free(filesec: *mut c_void);
        fn filesec_set_property(
            filesec: *mut c_void,
            property: libc::c_int,
            value: *const c_void,
        ) -> libc::c_int;
        fn fchmodx_np(fd: libc::c_int, filesec: *mut c_void) -> libc::c_int;
    }

    struct Acl(*mut c_void);

    impl Drop for Acl {
        fn drop(&mut self) {
            unsafe {
                acl_free(self.0);
            }
        }
    }

    pub(super) fn copy_owner_group(
        _original: &File,
        stage: &File,
        metadata: &std::fs::Metadata,
    ) -> io::Result<()> {
        let current = stage.metadata()?;
        if current.uid() != metadata.uid() || current.gid() != metadata.gid() {
            let result = unsafe { libc::fchown(stage.as_raw_fd(), metadata.uid(), metadata.gid()) };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(super) fn copy_extended_acl(
        original: &File,
        stage: &File,
        policy: super::AtomicFilePolicy,
    ) -> io::Result<bool> {
        unsafe {
            *__error() = 0;
        }
        let raw_acl = unsafe { acl_get_fd_np(original.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if raw_acl.is_null() {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(0) | Some(libc::ENOENT) | Some(libc::ENOTSUP)
            ) {
                remove_extended_acl_if_present(stage)?;
                return Ok(false);
            }
            return Err(error);
        }
        let acl = Acl(raw_acl);
        if policy == super::AtomicFilePolicy::Private {
            return Ok(true);
        }
        let result = unsafe { acl_set_fd_np(stage.as_raw_fd(), acl.0, ACL_TYPE_EXTENDED) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }

    pub(super) fn remove_extended_acl_if_present(stage: &File) -> io::Result<()> {
        if !has_extended_acl(stage)? {
            return Ok(());
        }
        // Apple documents FILESEC_ACL with the remove sentinel as the supported
        // way to clear an ACL. acl_delete_fd_np always returns ENOTSUP there.
        let filesec = unsafe { filesec_init() };
        if filesec.is_null() {
            return Err(io::Error::last_os_error());
        }
        struct Filesec(*mut c_void);
        impl Drop for Filesec {
            fn drop(&mut self) {
                unsafe {
                    filesec_free(self.0);
                }
            }
        }
        let filesec = Filesec(filesec);
        if unsafe { filesec_set_property(filesec.0, FILESEC_ACL, ACL_REMOVE_SENTINEL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { fchmodx_np(stage.as_raw_fd(), filesec.0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if has_extended_acl(stage)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "could not remove inherited extended ACL",
            ));
        }
        Ok(())
    }

    pub(super) fn has_extended_acl(file: &File) -> io::Result<bool> {
        unsafe {
            *__error() = 0;
        }
        let raw_acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if raw_acl.is_null() {
            let error = io::Error::last_os_error();
            return if matches!(
                error.raw_os_error(),
                Some(0) | Some(libc::ENOENT) | Some(libc::ENOTSUP)
            ) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        unsafe {
            acl_free(raw_acl);
        }
        Ok(true)
    }
}

#[cfg(windows)]
fn atomic_rename(stage: &Path, destination: &Path, existing: bool) -> io::Result<()> {
    windows_atomic_replace::replace(stage, destination, existing)
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn atomic_rename(stage: &Path, destination: &Path, existing: bool) -> io::Result<()> {
    if existing {
        std::fs::rename(stage, destination)
    } else {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(stage.as_os_str().as_bytes())?;
        let target = CString::new(destination.as_os_str().as_bytes())?;
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "exclusive rename is unavailable",
        ));
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_stage_security {
    use std::{
        fs::File,
        io,
        os::windows::{ffi::OsStrExt, io::FromRawHandle},
        path::Path,
    };
    use windows::{
        core::{w, PCWSTR},
        Win32::{
            Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{
                CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            },
        },
    };

    pub(super) struct PrivateDescriptor {
        attributes: SECURITY_ATTRIBUTES,
    }

    impl PrivateDescriptor {
        pub(super) fn new() -> io::Result<Self> {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            // Protected DACL: owner and SYSTEM only, even in a shared directory.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    w!("D:P(A;;FA;;;OW)(A;;FA;;;SY)"),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )?;
            }
            Ok(Self {
                attributes: SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor.0,
                    bInheritHandle: false.into(),
                },
            })
        }
    }

    impl Drop for PrivateDescriptor {
        fn drop(&mut self) {
            unsafe {
                LocalFree(Some(HLOCAL(self.attributes.lpSecurityDescriptor)));
            }
        }
    }

    pub(super) fn create(path: &Path, descriptor: &PrivateDescriptor) -> io::Result<File> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // Set security at creation, before another process can open the stage.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                Some(&descriptor.attributes),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }?;
        Ok(unsafe { File::from_raw_handle(handle.0) })
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_rename(stage: &Path, destination: &Path, existing: bool) -> io::Result<()> {
    if existing {
        std::fs::rename(stage, destination)
    } else {
        std::fs::hard_link(stage, destination)?;
        std::fs::remove_file(stage)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_atomic_replace {
    use std::{io, os::windows::ffi::OsStrExt, path::Path};

    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{MoveFileW, ReplaceFileW, REPLACE_FILE_FLAGS},
    };

    // ReplaceFileW retains the destination security descriptor and fails if
    // the destination is a link or cannot be replaced with its ACL intact.
    pub(super) fn replace(stage: &Path, destination: &Path, existing: bool) -> io::Result<()> {
        let stage_wide: Vec<u16> = stage.as_os_str().encode_wide().chain(Some(0)).collect();
        let destination_wide: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let result = unsafe {
            if existing {
                ReplaceFileW(
                    PCWSTR(destination_wide.as_ptr()),
                    PCWSTR(stage_wide.as_ptr()),
                    PCWSTR::null(),
                    REPLACE_FILE_FLAGS(0),
                    None,
                    None,
                )
            } else {
                MoveFileW(
                    PCWSTR(stage_wide.as_ptr()),
                    PCWSTR(destination_wide.as_ptr()),
                )
            }
        };
        result.map_err(|error| {
            let code = error.code().0 as u32 & 0xffff;
            let kind = match code {
                2 | 3 => io::ErrorKind::NotFound,
                5 | 32 => io::ErrorKind::PermissionDenied,
                80 | 183 => io::ErrorKind::AlreadyExists,
                _ => return io::Error::from(error),
            };
            io::Error::new(kind, "atomic replacement failed")
        })
    }
}

/// Read at most `limit` bytes from an admitted stream. `admitted_len` is the
/// size the metadata reported; anything over `limit` is refused without
/// polling the reader, and the read itself stops after `limit + 1` bytes so
/// growth past admission is still caught. No partial bytes are returned.
pub(crate) async fn read_bounded<R>(
    reader: &mut R,
    admitted_len: u64,
    limit: usize,
) -> Result<Vec<u8>, BoundedFileError>
where
    R: AsyncRead + Unpin,
{
    if admitted_len > limit as u64 {
        return Err(BoundedFileError::TooLarge);
    }
    let cap = limit.checked_add(1).ok_or(BoundedFileError::TooLarge)?;
    let mut bytes = Vec::with_capacity(admitted_len.min(cap as u64) as usize);
    reader
        .take(cap as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| BoundedFileError::Unavailable)?;
    if bytes.len() > limit {
        return Err(BoundedFileError::TooLarge);
    }
    Ok(bytes)
}

/// Open one regular file without following its final path component, then
/// validate the opened descriptor before allocating a bounded buffer.
pub(crate) async fn read_regular_file(
    path: &Path,
    limit: usize,
) -> Result<Vec<u8>, BoundedFileError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options
        .open(path)
        .await
        .map_err(|_| BoundedFileError::Unavailable)?;
    #[cfg(windows)]
    {
        windows_identity_matches(path, &file).await?;
    }
    let metadata = file
        .metadata()
        .await
        .map_err(|_| BoundedFileError::Unavailable)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(BoundedFileError::Unavailable);
    }
    let admitted_len = metadata.len();
    if admitted_len > limit as u64 {
        return Err(BoundedFileError::TooLarge);
    }
    read_bounded(&mut file, admitted_len, limit).await
}

/// Open a regular file synchronously without following symlinks/reparse points
/// or blocking on non-regular files, returning the descriptor and byte length.
pub(crate) fn open_regular_file_sync(
    path: &Path,
) -> Result<(std::fs::File, u64), BoundedFileError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);
    }
    let file = options
        .open(path)
        .map_err(|_| BoundedFileError::Unavailable)?;
    #[cfg(windows)]
    {
        windows_identity_matches_sync(path, &file)?;
    }
    let opened = file.metadata().map_err(|_| BoundedFileError::Unavailable)?;
    if opened.file_type().is_symlink() || !opened.is_file() {
        return Err(BoundedFileError::Unavailable);
    }
    Ok((file, opened.len()))
}

/// Open a regular file for streaming. Symlinks and special files are refused,
/// and the file size is validated after opening the verified handle.
pub(crate) fn open_regular_for_stream(
    path: &Path,
    limit: u64,
) -> Result<std::fs::File, BoundedFileError> {
    let (file, len) = open_regular_file_sync(path)?;
    if len > limit {
        return Err(BoundedFileError::TooLarge);
    }
    Ok(file)
}

#[cfg(windows)]
fn windows_identity_matches_sync(
    path: &Path,
    content: &std::fs::File,
) -> Result<(), BoundedFileError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let mut attr_opts = std::fs::OpenOptions::new();
    attr_opts.access_mode(FILE_READ_ATTRIBUTES.0);
    attr_opts.share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);
    attr_opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let attr = attr_opts
        .open(path)
        .map_err(|_| BoundedFileError::Unavailable)?;
    let content_std = content
        .try_clone()
        .map_err(|_| BoundedFileError::Unavailable)?;
    let content_id =
        same_file::Handle::from_file(content_std).map_err(|_| BoundedFileError::Unavailable)?;
    let attr_id = same_file::Handle::from_file(attr).map_err(|_| BoundedFileError::Unavailable)?;
    if content_id != attr_id {
        return Err(BoundedFileError::Unavailable);
    }
    Ok(())
}

#[cfg(windows)]
async fn windows_identity_matches(
    path: &Path,
    content: &tokio::fs::File,
) -> Result<(), BoundedFileError> {
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let mut attr_opts = tokio::fs::OpenOptions::new();
    attr_opts.access_mode(FILE_READ_ATTRIBUTES.0);
    attr_opts.share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);
    attr_opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let attr = attr_opts
        .open(path)
        .await
        .map_err(|_| BoundedFileError::Unavailable)?;

    let content_std = content
        .try_clone()
        .await
        .map_err(|_| BoundedFileError::Unavailable)?
        .into_std()
        .await;
    let attr_std = attr
        .try_clone()
        .await
        .map_err(|_| BoundedFileError::Unavailable)?
        .into_std()
        .await;
    let content_id =
        same_file::Handle::from_file(content_std).map_err(|_| BoundedFileError::Unavailable)?;
    let attr_id =
        same_file::Handle::from_file(attr_std).map_err(|_| BoundedFileError::Unavailable)?;
    if content_id != attr_id {
        return Err(BoundedFileError::Unavailable);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::{AsyncRead, ReadBuf};

    use super::{
        atomic_commit_stage, atomic_rename, atomic_replace_file, create_private_stage,
        read_bounded, read_regular_file, snapshot_destination, AtomicFilePolicy, BoundedFileError,
    };

    #[test]
    fn atomic_install_refuses_a_destination_that_appeared_after_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".archive.partial");
        let destination = dir.path().join("archive.mbox");
        std::fs::write(&stage, b"complete stage").unwrap();
        std::fs::write(&destination, b"concurrent file").unwrap();

        let error = atomic_rename(&stage, &destination, false).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"concurrent file");
        assert_eq!(std::fs::read(&stage).unwrap(), b"complete stage");
    }

    #[test]
    fn selected_absent_destination_cannot_be_replaced_by_a_later_file() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.mbox");
        let snapshot = snapshot_destination(&destination).unwrap();
        let stage = create_private_stage(&destination).unwrap();
        stage
            .writer_file()
            .unwrap()
            .write_all(b"staged archive")
            .unwrap();
        std::fs::write(&destination, b"later file").unwrap();

        let error = atomic_commit_stage(stage, &destination, snapshot, AtomicFilePolicy::Private)
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"later file");
    }

    #[test]
    fn selected_existing_destination_swap_is_preserved() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.mbox");
        let replacement = dir.path().join("replacement.mbox");
        std::fs::write(&destination, b"selected file").unwrap();
        let snapshot = snapshot_destination(&destination).unwrap();
        let stage = create_private_stage(&destination).unwrap();
        stage
            .writer_file()
            .unwrap()
            .write_all(b"staged archive")
            .unwrap();
        std::fs::write(&replacement, b"concurrent replacement").unwrap();
        std::fs::remove_file(&destination).unwrap();
        std::fs::rename(&replacement, &destination).unwrap();

        let error = atomic_commit_stage(
            stage,
            &destination,
            snapshot,
            AtomicFilePolicy::PreserveExisting,
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"concurrent replacement"
        );
    }

    #[test]
    fn stage_path_swap_after_writing_does_not_commit_or_delete_the_racer() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.mbox");
        let snapshot = snapshot_destination(&destination).unwrap();
        let stage = create_private_stage(&destination).unwrap();
        let stage_path = stage.path().to_path_buf();
        stage
            .writer_file()
            .unwrap()
            .write_all(b"staged archive")
            .unwrap();
        std::fs::remove_file(&stage_path).unwrap();
        std::fs::write(&stage_path, b"replacement stage").unwrap();

        let error = atomic_commit_stage(stage, &destination, snapshot, AtomicFilePolicy::Private)
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&stage_path).unwrap(), b"replacement stage");
    }

    #[cfg(unix)]
    #[test]
    fn stage_is_owner_only_and_acl_checked_before_writer_access() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("private.mbox");
        let stage = create_private_stage(&destination).unwrap();
        let file = stage.file();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        #[cfg(target_os = "linux")]
        assert_eq!(
            super::linux_file_metadata::read_access_acl(file).unwrap(),
            None
        );
        #[cfg(target_os = "macos")]
        assert!(!super::macos_file_metadata::has_extended_acl(file).unwrap());
    }

    #[test]
    fn failed_atomic_writer_keeps_the_existing_destination_byte_for_byte() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.eml");
        std::fs::write(&destination, b"original message bytes").unwrap();
        let result =
            atomic_replace_file(&destination, AtomicFilePolicy::PreserveExisting, |stage| {
                stage.write_all(b"partial replacement")?;
                Err(io::Error::other("simulated flush failure"))
            });

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"original message bytes"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "the abandoned sibling stage is removed"
        );
    }

    #[test]
    fn atomic_commit_replaces_only_after_the_stage_is_complete() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("archive.mbox");
        std::fs::write(&destination, b"previous archive").unwrap();
        let snapshot = snapshot_destination(&destination).unwrap();
        let stage = create_private_stage(&destination).unwrap();
        let stage_path = stage.path().to_path_buf();
        let mut writer = stage.writer_file().unwrap();
        writer.write_all(b"complete archive").unwrap();
        writer.flush().unwrap();
        drop(writer);

        atomic_commit_stage(stage, &destination, snapshot, AtomicFilePolicy::Private).unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"complete archive");
        assert!(!stage_path.exists());
    }

    // Failure modes: absent-file commit depends on hard links; a destination
    // appearing during the write gets overwritten.
    #[test]
    fn audit_new_file_commit_preserves_racing_destinations() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.eml");
        atomic_replace_file(&path, AtomicFilePolicy::PreserveExisting, |file| {
            file.write_all(b"mail")
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"mail");
        let next = dir.path().join("racing.eml");
        let result = atomic_replace_file(&next, AtomicFilePolicy::PreserveExisting, |file| {
            file.write_all(b"mail")?;
            std::fs::write(&next, b"other")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(next).unwrap(), b"other");
        #[cfg(unix)]
        {
            // Unsupported filesystems reserve with create_new, never overwrite.
            let mut stage = create_private_stage(&dir.path().join("fallback.eml")).unwrap();
            stage.file_mut().write_all(b"complete fallback").unwrap();
            let fallback = dir.path().join("fallback.eml");
            super::commit_new_file_without_rename(&stage, &fallback).unwrap();
            assert_eq!(std::fs::read(&fallback).unwrap(), b"complete fallback");
            assert!(super::commit_new_file_without_rename(&stage, &fallback).is_err());
            assert_eq!(std::fs::read(fallback).unwrap(), b"complete fallback");
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires a writable exFAT volume in POSTAL_SNAP_EXFAT_TEST_DIR"]
    fn audit_exfat_new_file_save_without_hard_links() {
        use std::io::Write as _;
        let root = std::env::var("POSTAL_SNAP_EXFAT_TEST_DIR").unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, b"probe").unwrap();
        assert!(std::fs::hard_link(&source, dir.path().join("link")).is_err());
        let path = dir.path().join("mail.eml");
        atomic_replace_file(&path, AtomicFilePolicy::PreserveExisting, |file| {
            file.write_all(b"mail")
        })
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"mail");
    }

    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)]
    fn audit_windows_stage_dacl_is_private_before_any_mail_is_written() {
        use std::os::windows::io::AsRawHandle;
        use windows::core::PWSTR;
        use windows::Win32::{
            Foundation::{LocalFree, HANDLE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo,
                    SDDL_REVISION_1, SE_FILE_OBJECT,
                },
                DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            },
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.mbox");
        let stage = create_private_stage(&path).unwrap();
        unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            GetSecurityInfo(
                HANDLE(stage.file().as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
            .ok()
            .unwrap();
            let mut text = PWSTR::null();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
            .unwrap();
            let sddl = text.to_string().unwrap();
            LocalFree(Some(HLOCAL(text.0.cast())));
            LocalFree(Some(HLOCAL(descriptor.0)));
            assert!(sddl.starts_with("D:P"), "DACL must be protected");
            assert!(sddl.contains(";;;OW)"), "owner access required");
            assert!(
                !sddl.contains(";;;WD)") && !sddl.contains(";;;BU)") && !sddl.contains(";;;AU)"),
                "no broad read access"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomic_private_replacement_cannot_widen_existing_access() {
        use std::io::Write as _;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("private.mbox");
        std::fs::write(&destination, b"old").unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o400)).unwrap();
        atomic_replace_file(&destination, AtomicFilePolicy::Private, |stage| {
            stage.write_all(b"new")
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o777,
            0o400,
            "owner restrictions survive replacement"
        );

        let new_archive = dir.path().join("new.mbox");
        atomic_replace_file(&new_archive, AtomicFilePolicy::Private, |stage| {
            stage.write_all(b"new")
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&new_archive).unwrap().mode() & 0o777,
            0o600,
            "new archives are private from creation"
        );
    }

    struct CountingReader {
        bytes: Vec<u8>,
        offset: usize,
        delivered: usize,
        fail: bool,
    }

    impl CountingReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                offset: 0,
                delivered: 0,
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                bytes: Vec::new(),
                offset: 0,
                delivered: 0,
                fail: true,
            }
        }
    }

    impl AsyncRead for CountingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.fail {
                return Poll::Ready(Err(io::Error::other("private/path/marker")));
            }
            let remaining = &self.bytes[self.offset..];
            let count = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..count]);
            self.offset += count;
            self.delivered += count;
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn regular_empty_and_exact_limit_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.bin");
        let exact = dir.path().join("exact.bin");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&exact, b"1234").unwrap();

        assert_eq!(read_regular_file(&empty, 4).await.unwrap(), b"");
        assert_eq!(read_regular_file(&exact, 4).await.unwrap(), b"1234");
    }

    #[cfg(unix)]
    #[test]
    fn a_final_component_replaced_with_a_symlink_is_not_followed() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let chosen = dir.path().join("chosen.bin");
        let replacement = dir.path().join("replacement.bin");
        std::fs::write(&chosen, b"public fixture").unwrap();
        std::fs::write(&replacement, b"PRIVATE FIXTURE").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            started_rx.recv().unwrap();

            let mut read = Box::pin(read_regular_file(&chosen, 128));
            let first_poll = std::future::poll_fn(|cx| {
                Poll::Ready(std::future::Future::poll(read.as_mut(), cx))
            })
            .await;
            assert!(first_poll.is_pending());

            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            // The first file operation is ahead of this barrier in the single
            // blocking queue, placing replacement between admission and open
            // in the old implementation.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            std::fs::remove_file(&chosen).unwrap();
            std::os::unix::fs::symlink(&replacement, &chosen).unwrap();

            let result = read.await;
            assert!(
                result == Err(BoundedFileError::Unavailable)
                    || result == Ok(b"public fixture".to_vec()),
                "replacement symlink was followed: {result:?}"
            );
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_rejected_without_waiting_for_a_writer() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.bin");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(1), read_regular_file(&fifo, 128))
            .await
            .expect("a nonregular FIFO must not hang");
        assert_eq!(result.unwrap_err(), BoundedFileError::Unavailable);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_open_rejects_fifo_and_symlinks_without_blocking() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.mbox");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        let fifo_path = fifo.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::task::spawn_blocking(move || super::open_regular_for_stream(&fifo_path, 128)),
        )
        .await
        .expect("a FIFO stream open must not hang")
        .unwrap();
        assert_eq!(result.unwrap_err(), BoundedFileError::Unavailable);

        let target = dir.path().join("target.mbox");
        let link = dir.path().join("link.mbox");
        std::fs::write(&target, b"From a@b").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            super::open_regular_for_stream(&link, 128).unwrap_err(),
            BoundedFileError::Unavailable
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readonly_regular_files_remain_readable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readonly.bin");
        std::fs::write(&path, b"read only").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        assert_eq!(read_regular_file(&path, 16).await.unwrap(), b"read only");
    }

    #[tokio::test]
    async fn oversized_metadata_is_rejected_without_polling_or_path_disclosure() {
        let mut reader = CountingReader::new(b"12345".to_vec());
        let error = read_bounded(&mut reader, 5, 4).await.unwrap_err();
        assert_eq!(error, BoundedFileError::TooLarge);
        assert_eq!(reader.delivered, 0);
        assert!(!error.to_string().contains("private/path/marker"));
    }

    #[tokio::test]
    async fn a_stream_that_grows_after_admission_stops_at_limit_plus_one() {
        let mut reader = CountingReader::new(vec![b'x'; 100]);
        let error = read_bounded(&mut reader, 1, 8).await.unwrap_err();
        assert_eq!(error, BoundedFileError::TooLarge);
        assert_eq!(reader.delivered, 9);
    }

    #[tokio::test]
    async fn oversized_regular_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(
            read_regular_file(&path, 4).await.unwrap_err(),
            BoundedFileError::TooLarge
        );
    }

    #[tokio::test]
    async fn directories_are_rejected_without_path_disclosure() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_regular_file(dir.path(), 4).await.unwrap_err();
        assert_eq!(error, BoundedFileError::Unavailable);
        assert!(!error.to_string().contains(dir.path().to_str().unwrap()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.bin");
        let link = dir.path().join("link.bin");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            read_regular_file(&link, 20).await.unwrap_err(),
            BoundedFileError::Unavailable
        );
    }

    #[tokio::test]
    async fn missing_files_are_rejected_without_path_disclosure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.bin");
        let error = read_regular_file(&path, 4).await.unwrap_err();
        assert_eq!(error, BoundedFileError::Unavailable);
        assert!(!error.to_string().contains("missing.bin"));
    }

    #[tokio::test]
    async fn read_errors_are_redacted_and_partial_bytes_are_not_returned() {
        let mut reader = CountingReader::failing();
        let error = read_bounded(&mut reader, 0, 4).await.unwrap_err();
        assert_eq!(error, BoundedFileError::Unavailable);
        assert!(!error.to_string().contains("private/path/marker"));
    }

    #[tokio::test]
    async fn limit_plus_one_overflow_is_rejected_before_polling() {
        let mut reader = CountingReader::new(vec![b'x']);
        let error = read_bounded(&mut reader, 0, usize::MAX).await.unwrap_err();
        assert_eq!(error, BoundedFileError::TooLarge);
        assert_eq!(reader.delivered, 0);
    }
}
