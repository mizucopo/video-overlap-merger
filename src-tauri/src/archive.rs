use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
#[cfg(unix)]
use std::{fs::Metadata, os::unix::fs::MetadataExt};

pub(crate) const QUARANTINE_DIRECTORY: &str = ".video-overlap-merger-quarantine";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FileIdentity {
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    inode: [u8; 16],
    size: u64,
    modified: FileTimestamp,
    created: Option<FileTimestamp>,
    changed: (i64, i64),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct FileTimestamp {
    secs_since_epoch: u64,
    nanos_since_epoch: u32,
    // Keep the original persisted shape for timestamps on or after the epoch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    before_epoch: bool,
}

impl From<SystemTime> for FileTimestamp {
    fn from(time: SystemTime) -> Self {
        let (duration, before_epoch) = match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => (duration, false),
            Err(error) => (error.duration(), true),
        };
        Self {
            secs_since_epoch: duration.as_secs(),
            nanos_since_epoch: duration.subsec_nanos(),
            before_epoch,
        }
    }
}

#[cfg(test)]
#[test]
fn file_timestamps_load_the_old_shape_and_support_times_before_epoch() {
    use std::time::Duration;

    let epoch = SystemTime::UNIX_EPOCH;
    let delta = Duration::new(10, 152);
    let old_representation = serde_json::to_string(&(epoch + delta)).unwrap();
    let legacy: FileTimestamp = serde_json::from_str(&old_representation).unwrap();
    assert_eq!(legacy, FileTimestamp::from(epoch + delta));
    assert_eq!(serde_json::to_string(&legacy).unwrap(), old_representation);

    let before = FileTimestamp::from(epoch - delta);
    let serialized = serde_json::to_string(&before).unwrap();
    assert_eq!(
        serde_json::from_str::<FileTimestamp>(&serialized).unwrap(),
        before
    );
    assert_ne!(before, legacy);
}

#[test]
fn file_identity_survives_storage_and_rejects_same_size_replacement() {
    let folder = tempfile::tempdir().unwrap();
    let clip = folder.path().join("元動画.mp4");
    fs::write(&clip, b"first").unwrap();
    let identity = FileIdentity::read(&clip).unwrap();
    let stored = serde_json::to_string(&identity).unwrap();
    let restored: FileIdentity = serde_json::from_str(&stored).unwrap();
    restored.verify(&clip).unwrap();
    let moved = folder.path().join("moved.mp4");
    fs::rename(&clip, &moved).unwrap();
    assert!(restored.same_file_after_move(&FileIdentity::read(&moved).unwrap()));
    fs::write(&clip, b"other").unwrap();
    let replacement = FileIdentity::read(&clip).unwrap();
    assert_ne!(restored.inode, replacement.inode);
    assert!(restored.verify(&clip).is_err());
}

impl FileIdentity {
    #[cfg(windows)]
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        use std::os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileBasicInfo, FileIdInfo,
            GetFileInformationByHandleEx,
        };

        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("通常のファイルを確認できません。"));
        }

        let mut id = FILE_ID_INFO::default();
        let mut basic = FILE_BASIC_INFO::default();
        // Query the full file ID and change time on the same handle as the metadata.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&raw mut basic).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                ) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            device: id.VolumeSerialNumber,
            inode: id.FileId.Identifier,
            size: metadata.len(),
            modified: metadata.modified()?.into(),
            created: metadata.created().ok().map(Into::into),
            changed: (basic.ChangeTime, 0),
        })
    }

    #[cfg(unix)]
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(&fs::symlink_metadata(path)?)
    }

    #[cfg(unix)]
    fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(io::Error::other("通常のファイルを確認できません。"));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: metadata.modified()?.into(),
            created: metadata.created().ok().map(Into::into),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    pub(crate) fn verify(&self, path: &Path) -> io::Result<()> {
        if Self::read(path)? != *self {
            return Err(io::Error::other("ファイルが変更または置換されています。"));
        }
        Ok(())
    }

    pub(crate) fn same_file_after_move(&self, other: &Self) -> bool {
        // A rename or link/unlink can update the inode's change timestamp.
        self.device == other.device
            && self.inode == other.inode
            && self.size == other.size
            && self.modified == other.modified
            && self.created == other.created
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuarantinedItem {
    pub(crate) id: String,
    pub(crate) original: PathBuf,
    pub(crate) retained: PathBuf,
    pub(crate) available: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum Organization {
    Trashed,
    Quarantined { item: QuarantinedItem },
    QuarantineAvailable { reason: String },
}

#[cfg(target_os = "macos")]
pub(crate) use macos::network_mount;

#[cfg(not(target_os = "macos"))]
pub(crate) fn network_mount(_path: &Path) -> io::Result<Option<String>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{delete, list, organize, restore};

#[cfg(not(target_os = "macos"))]
pub(crate) use unsupported::{delete, list, organize, restore};

#[cfg(not(target_os = "macos"))]
mod unsupported {
    use super::*;

    const UNSUPPORTED: &str = "元動画の整理はmacOSで利用できます。";

    pub(crate) fn organize(
        _root: &Path,
        _path: &Path,
        _identity: &FileIdentity,
        _allow_nas_quarantine: bool,
    ) -> Result<Organization, String> {
        Err(UNSUPPORTED.into())
    }

    pub(crate) fn list(_root: &Path) -> Result<Vec<QuarantinedItem>, String> {
        Ok(Vec::new())
    }

    pub(crate) fn restore(_root: &Path, _id: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub(crate) fn delete(_root: &Path, _id: &str, _confirmation: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSFileManager, NSURL};
    use std::ffi::{CString, OsStr};
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::io::{BufReader, Write};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::Component;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::UNIX_EPOCH;

    const RETAINED_NAME: &str = "video";
    const RECEIPTS: &str = "quarantine-receipts";
    const DELETE_CONFIRMATION: &str = "完全削除";
    static OPERATIONS: Mutex<()> = Mutex::new(());
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
    struct Volume {
        network: bool,
        mount: Vec<u8>,
        source: Vec<u8>,
        kind: Vec<u8>,
    }

    impl Volume {
        fn read(file: &File) -> io::Result<Self> {
            let mut status = MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: fstatfs initializes status on success and only borrows this open file descriptor.
            if unsafe { libc::fstatfs(file.as_raw_fd(), status.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatfs returned success.
            let status = unsafe { status.assume_init() };
            fn bytes(field: &[libc::c_char]) -> Vec<u8> {
                field
                    .iter()
                    .take_while(|&&byte| byte != 0)
                    .map(|&byte| byte as u8)
                    .collect()
            }
            Ok(Self {
                network: status.f_flags & libc::MNT_LOCAL as u32 == 0,
                mount: bytes(&status.f_mntonname),
                source: bytes(&status.f_mntfromname),
                kind: bytes(&status.f_fstypename),
            })
        }

        fn verify(&self, file: &File) -> io::Result<()> {
            if Self::read(file)? != *self {
                return Err(io::Error::other("元の共有がマウントされていません。"));
            }
            Ok(())
        }
    }

    pub(crate) fn network_mount(path: &Path) -> io::Result<Option<String>> {
        let directory = File::open(path)?;
        if !directory.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "フォルダを読み取れません。",
            ));
        }
        let volume = Volume::read(&directory)?;
        // An unmounted share can leave a directory on the underlying system volume.
        if !volume.network
            && path.starts_with("/Volumes")
            && path != Path::new("/Volumes")
            && !Path::new(OsStr::from_bytes(&volume.mount)).starts_with("/Volumes")
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "ボリュームがマウントされていません。",
            ));
        }
        if volume.network {
            use sha2::{Digest, Sha256};
            let description = serde_json::to_vec(&volume).map_err(io::Error::other)?;
            let signature = Sha256::digest(description);
            return serde_json::to_string(signature.as_slice())
                .map(Some)
                .map_err(io::Error::other);
        }
        Ok(None)
    }

    #[derive(Deserialize, Serialize)]
    struct Receipt {
        original: PathBuf,
        identity: FileIdentity,
        volume: Volume,
        directory_inode: u64,
        transfer: Transfer,
    }

    #[derive(Deserialize, Serialize)]
    enum Transfer {
        Rename,
        Copying,
        Copied(FileIdentity),
    }

    impl Receipt {
        fn retained_path(&self, id: &str) -> PathBuf {
            self.original
                .with_file_name(QUARANTINE_DIRECTORY)
                .join(id)
                .join(RETAINED_NAME)
        }

        fn open_directories(&self, id: &str) -> io::Result<(File, File)> {
            let original = open_directory(parent(&self.original)?)?;
            let quarantine = open_relative_directory(&original, OsStr::new(QUARANTINE_DIRECTORY))?;
            let retained = open_relative_directory(&quarantine, OsStr::new(id))?;
            self.volume.verify(&original)?;
            self.volume.verify(&retained)?;
            if retained.metadata()?.ino() != self.directory_inode {
                return Err(io::Error::other("退避フォルダが置換されています。"));
            }
            Ok((original, retained))
        }

        fn verify_retained(&self, retained: &File) -> io::Result<FileIdentity> {
            let file = relative_identity(retained, OsStr::new(RETAINED_NAME))?;
            // Some NAS servers assign a new inode when a file changes names. For atomic
            // renames, the recorded share, uniquely created folder, and times must match.
            let matches = match &self.transfer {
                Transfer::Rename => {
                    file.size == self.identity.size
                        && file.modified == self.identity.modified
                        && file.created == self.identity.created
                }
                Transfer::Copying => false,
                Transfer::Copied(expected) => {
                    file.inode == expected.inode
                        && file.size == expected.size
                        && file.modified == expected.modified
                        && file.created == expected.created
                        && file.changed == expected.changed
                }
            };
            if !matches {
                return Err(io::Error::other(
                    "退避ファイルが変更または置換されています。",
                ));
            }
            Ok(file)
        }

        fn item(&self, id: String, available: bool) -> QuarantinedItem {
            QuarantinedItem {
                retained: self.retained_path(&id),
                id,
                original: self.original.clone(),
                available,
            }
        }
    }

    fn parent(path: &Path) -> io::Result<&Path> {
        path.parent()
            .ok_or_else(|| io::Error::other("元のフォルダを確認できません。"))
    }

    fn filename(path: &Path) -> io::Result<&OsStr> {
        path.file_name()
            .ok_or_else(|| io::Error::other("ファイル名を確認できません。"))
    }

    fn c_string(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(io::Error::other)
    }

    fn open_directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    }

    fn open_relative(directory: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
        let name = c_string(name)?;
        // SAFETY: name is null-terminated and the directory stays open. The last argument is
        // the mode used on exclusive creation; otherwise openat ignores it.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_relative_directory(directory: &File, name: &OsStr) -> io::Result<File> {
        open_relative(directory, name, libc::O_DIRECTORY)
    }

    fn make_relative_directory(directory: &File, name: &OsStr) -> io::Result<()> {
        let name = c_string(name)?;
        // SAFETY: name is null-terminated and directory stays open throughout the syscall.
        let result = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn rename_relative(
        from: &File,
        name: &OsStr,
        to: &File,
        new_name: &OsStr,
        flags: u32,
    ) -> io::Result<()> {
        let name = c_string(name)?;
        let new_name = c_string(new_name)?;
        // SAFETY: both file descriptors stay open and both names are null-terminated.
        let result = unsafe {
            libc::renameatx_np(
                from.as_raw_fd(),
                name.as_ptr(),
                to.as_raw_fd(),
                new_name.as_ptr(),
                flags,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlink_file(directory: &File, name: &OsStr) -> io::Result<()> {
        let name = c_string(name)?;
        // SAFETY: the file descriptor stays open and the name is null-terminated.
        if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn trash(path: &Path) -> Result<(), String> {
        autoreleasepool(|_| {
            let url = NSURL::from_file_path(path).ok_or("パスをゴミ箱へ渡せません。")?;
            NSFileManager::defaultManager()
                .trashItemAtURL_resultingItemURL_error(&url, None)
                .map_err(|error| error.to_string())
        })
    }

    fn relative_identity(directory: &File, name: &OsStr) -> io::Result<FileIdentity> {
        let file = open_relative(directory, name, libc::O_NONBLOCK)?;
        FileIdentity::from_metadata(&file.metadata()?)
    }

    fn verify_identity(directory: &File, name: &OsStr, identity: &FileIdentity) -> io::Result<()> {
        if relative_identity(directory, name)? != *identity {
            return Err(io::Error::other("動画が変更または置換されています。"));
        }
        Ok(())
    }

    fn exclusive_unsupported(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP))
    }

    fn copy_exclusive(
        from: &File,
        name: &OsStr,
        expected: &FileIdentity,
        to: &File,
        new_name: &OsStr,
    ) -> io::Result<FileIdentity> {
        let source = open_relative(from, name, libc::O_NONBLOCK)?;
        if FileIdentity::from_metadata(&source.metadata()?)? != *expected {
            return Err(io::Error::other(
                "コピー元の動画が変更または置換されています。",
            ));
        }
        let destination = open_relative(to, new_name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)?;
        let created = destination.metadata()?;
        let result = (|| {
            let flags = libc::COPYFILE_DATA | libc::COPYFILE_METADATA;
            // SAFETY: both descriptors are open and a null state requests default behavior.
            if unsafe {
                libc::fcopyfile(
                    source.as_raw_fd(),
                    destination.as_raw_fd(),
                    std::ptr::null_mut(),
                    flags,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            destination.sync_all()?;
            let complete = FileIdentity::from_metadata(&destination.metadata()?)?;
            if complete.size != expected.size {
                return Err(io::Error::other("コピーした動画のサイズが一致しません。"));
            }
            verify_identity(from, name, expected)?;
            verify_identity(to, new_name, &complete)?;
            Ok(complete)
        })();
        if result.is_err()
            && relative_identity(to, new_name)
                .is_ok_and(|file| file.device == created.dev() && file.inode == created.ino())
        {
            let _ = unlink_file(to, new_name);
        }
        result
    }

    fn next_id() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!(
            "{nanos:x}-{:x}-{:x}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn validate_id(id: &str) -> io::Result<()> {
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
        {
            return Err(io::Error::other("退避IDが無効です。"));
        }
        Ok(())
    }

    fn write_receipt(root: &Path, id: &str, receipt: &Receipt, replace: bool) -> io::Result<()> {
        fs::create_dir_all(root)?;
        let directory = root.join(RECEIPTS);
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => File::open(root)?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let directory_handle = open_directory(&directory)?;
        let temp_name = format!(".{id}.tmp");
        let temporary = directory.join(&temp_name);
        let mut file = OpenOptions::new()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| {
            serde_json::to_writer(&mut file, receipt)?;
            file.flush()?;
            file.sync_all()?;
            rename_relative(
                &directory_handle,
                OsStr::new(&temp_name),
                &directory_handle,
                OsStr::new(&format!("{id}.json")),
                if replace { 0 } else { libc::RENAME_EXCL },
            )?;
            directory_handle.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    fn read_receipt(root: &Path, id: &str) -> io::Result<Receipt> {
        validate_id(id)?;
        let directory = open_directory(&root.join(RECEIPTS))?;
        let file = open_relative(
            &directory,
            OsStr::new(&format!("{id}.json")),
            libc::O_NONBLOCK,
        )?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("退避記録ファイルを確認できません。"));
        }
        let receipt: Receipt = serde_json::from_reader(BufReader::new(file))?;
        let path = &receipt.original;
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
            || path
                .components()
                .any(|part| part.as_os_str() == QUARANTINE_DIRECTORY)
        {
            return Err(io::Error::other("退避記録の元のパスが無効です。"));
        }
        Ok(receipt)
    }

    fn quarantine(
        root: &Path,
        path: &Path,
        identity: &FileIdentity,
        original: &File,
        volume: Volume,
    ) -> io::Result<QuarantinedItem> {
        let name = filename(path)?;
        let quarantine_name = OsStr::new(QUARANTINE_DIRECTORY);
        match make_relative_directory(original, quarantine_name) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let quarantine = open_relative_directory(original, quarantine_name)?;
        volume.verify(&quarantine)?;
        let id = next_id();
        let id_name = OsStr::new(&id);
        make_relative_directory(&quarantine, id_name)?;
        let retained = open_relative_directory(&quarantine, id_name)?;
        volume.verify(&retained)?;
        let mut receipt = Receipt {
            original: path.to_path_buf(),
            identity: identity.clone(),
            volume,
            directory_inode: retained.metadata()?.ino(),
            transfer: Transfer::Rename,
        };
        // Publish the recovery record before moving anything. Keep it if the server returns an
        // error because a disconnected client may not know whether a rename reached the server.
        write_receipt(root, &id, &receipt, false)?;
        verify_identity(original, name, identity)?;
        let new_name = OsStr::new(RETAINED_NAME);
        match rename_relative(original, name, &retained, new_name, libc::RENAME_EXCL) {
            Ok(()) => {}
            Err(error) if exclusive_unsupported(&error) => {
                quarantine_by_copy(root, &id, &mut receipt, original, &retained)?;
            }
            Err(error) => return Err(error),
        }
        Ok(receipt.item(id, true))
    }

    fn quarantine_by_copy(
        root: &Path,
        id: &str,
        receipt: &mut Receipt,
        original: &File,
        retained: &File,
    ) -> io::Result<()> {
        receipt.transfer = Transfer::Copying;
        write_receipt(root, id, receipt, true)?;
        let name = filename(&receipt.original)?;
        let new_name = OsStr::new(RETAINED_NAME);
        let copied = copy_exclusive(original, name, &receipt.identity, retained, new_name)?;
        receipt.transfer = Transfer::Copied(copied.clone());
        write_receipt(root, id, receipt, true)?;
        verify_identity(original, name, &receipt.identity)?;
        verify_identity(retained, new_name, &copied)?;
        unlink_file(original, name)
    }

    pub(crate) fn organize(
        root: &Path,
        path: &Path,
        identity: &FileIdentity,
        allow_nas_quarantine: bool,
    ) -> Result<Organization, String> {
        let _operation = OPERATIONS.lock().map_err(|error| error.to_string())?;
        identity
            .verify(path)
            .map_err(|error| format!("元動画を確認できません。{error}"))?;
        let path = fs::canonicalize(path).map_err(|error| error.to_string())?;
        if path.to_str().is_none()
            || path
                .components()
                .any(|part| part.as_os_str() == QUARANTINE_DIRECTORY)
        {
            return Err("元動画のパスを整理に使用できません。".into());
        }
        let original = parent(&path)
            .and_then(open_directory)
            .map_err(|error| error.to_string())?;
        let volume = Volume::read(&original).map_err(|error| error.to_string())?;
        filename(&path)
            .and_then(|name| verify_identity(&original, name, identity))
            .map_err(|error| error.to_string())?;
        let reason = match trash(&path) {
            Ok(()) => return Ok(Organization::Trashed),
            Err(reason) => reason,
        };
        if !volume.network {
            return Err(format!("ゴミ箱へ移せませんでした。{reason}"));
        }
        identity
            .verify(&path)
            .map_err(|error| format!("元動画を再確認できません。{error}"))?;
        volume
            .verify(&original)
            .map_err(|error| error.to_string())?;
        if !allow_nas_quarantine {
            return Ok(Organization::QuarantineAvailable { reason });
        }
        quarantine(root, &path, identity, &original, volume)
            .map(|item| Organization::Quarantined { item })
            .map_err(|error| format!("同じ共有内に退避できませんでした。{error}"))
    }

    pub(crate) fn list(root: &Path) -> Result<Vec<QuarantinedItem>, String> {
        let _operation = OPERATIONS.lock().map_err(|error| error.to_string())?;
        let entries = match fs::read_dir(root.join(RECEIPTS)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        let mut items = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            let receipt =
                read_receipt(root, id).map_err(|error| format!("退避記録を読めません。{error}"))?;
            let available = receipt
                .open_directories(id)
                .and_then(|(_, retained)| receipt.verify_retained(&retained))
                .is_ok();
            items.push(receipt.item(id.to_string(), available));
        }
        items.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(items)
    }

    fn remove_receipt(root: &Path, id: &str) {
        // If local cleanup fails, listing still shows this receipt as unavailable. The file move
        // or deletion already succeeded, so never retry that remote operation automatically.
        let _ = fs::remove_file(root.join(RECEIPTS).join(format!("{id}.json")));
    }

    pub(crate) fn restore(root: &Path, id: &str) -> Result<(), String> {
        let _operation = OPERATIONS.lock().map_err(|error| error.to_string())?;
        let result = (|| {
            let receipt = read_receipt(root, id)?;
            let (original, retained) = receipt.open_directories(id)?;
            let source = receipt.verify_retained(&retained)?;
            let retained_name = OsStr::new(RETAINED_NAME);
            let name = filename(&receipt.original)?;
            match rename_relative(&retained, retained_name, &original, name, libc::RENAME_EXCL) {
                Ok(()) => {}
                Err(error) if exclusive_unsupported(&error) => {
                    let copy = copy_exclusive(&retained, retained_name, &source, &original, name)?;
                    verify_identity(&original, name, &copy)?;
                    verify_identity(&retained, retained_name, &source)?;
                    unlink_file(&retained, retained_name)?;
                }
                Err(error) => return Err(error),
            }
            remove_receipt(root, id);
            Ok::<_, io::Error>(())
        })();
        result.map_err(|error| format!("元の場所へ復元できませんでした。{error}"))
    }

    pub(crate) fn delete(root: &Path, id: &str, confirmation: &str) -> Result<(), String> {
        if confirmation != DELETE_CONFIRMATION {
            return Err("確認欄に「完全削除」と入力してください。".into());
        }
        let _operation = OPERATIONS.lock().map_err(|error| error.to_string())?;
        let result = (|| {
            let receipt = read_receipt(root, id)?;
            let (_, retained) = receipt.open_directories(id)?;
            receipt.verify_retained(&retained)?;
            unlink_file(&retained, OsStr::new(RETAINED_NAME))?;
            remove_receipt(root, id);
            Ok::<_, io::Error>(())
        })();
        result.map_err(|error| format!("退避ファイルを完全削除できませんでした。{error}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;

        fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, FileIdentity) {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("app-data");
            let source = temp.path().join("share").join("元の動画.mkv");
            fs::create_dir(source.parent().unwrap()).unwrap();
            fs::write(&source, b"original video").unwrap();
            let identity = FileIdentity::read(&source).unwrap();
            (temp, root, source, identity)
        }

        fn put(root: &Path, source: &Path, identity: &FileIdentity) -> QuarantinedItem {
            let folder = open_directory(source.parent().unwrap()).unwrap();
            quarantine(
                root,
                source,
                identity,
                &folder,
                Volume::read(&folder).unwrap(),
            )
            .unwrap()
        }

        #[test]
        fn durable_receipt_restores_without_overwriting() {
            let (_temp, root, source, identity) = fixture();
            let item = put(&root, &source, &identity);
            assert!(!source.exists());
            assert_eq!(fs::read(&item.retained).unwrap(), b"original video");
            let records = list(&root).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, item.id);
            assert!(records[0].available);

            fs::write(&source, b"another video").unwrap();
            assert!(restore(&root, &item.id).is_err());
            assert_eq!(fs::read(&source).unwrap(), b"another video");
            assert_eq!(fs::read(&item.retained).unwrap(), b"original video");

            fs::remove_file(&source).unwrap();
            restore(&root, &item.id).unwrap();
            assert_eq!(fs::read(&source).unwrap(), b"original video");
            assert!(list(&root).unwrap().is_empty());
        }

        #[test]
        fn explicit_deletion_waits_for_the_original_share() {
            let (temp, root, source, identity) = fixture();
            let item = put(&root, &source, &identity);
            assert!(delete(&root, &item.id, "").is_err());

            let share = source.parent().unwrap();
            let disconnected = temp.path().join("disconnected");
            fs::rename(share, &disconnected).unwrap();
            assert!(!list(&root).unwrap()[0].available);
            assert!(delete(&root, &item.id, DELETE_CONFIRMATION).is_err());
            fs::rename(&disconnected, share).unwrap();

            assert_eq!(fs::read(&item.retained).unwrap(), b"original video");
            delete(&root, &item.id, DELETE_CONFIRMATION).unwrap();
            assert!(!item.retained.exists());
            assert!(list(&root).unwrap().is_empty());
        }

        #[test]
        fn replacements_and_symbolic_quarantine_folders_are_rejected() {
            let (temp, root, source, identity) = fixture();
            let alternate = temp.path().join("alternate");
            fs::create_dir(&alternate).unwrap();
            let quarantine = source.with_file_name(QUARANTINE_DIRECTORY);
            symlink(&alternate, &quarantine).unwrap();
            let folder = open_directory(source.parent().unwrap()).unwrap();
            let volume = Volume::read(&folder).unwrap();
            assert!(super::quarantine(&root, &source, &identity, &folder, volume).is_err());
            assert_eq!(fs::read(&source).unwrap(), b"original video");
            assert!(fs::read_dir(alternate).unwrap().next().is_none());

            fs::remove_file(&quarantine).unwrap();
            let item = put(&root, &source, &identity);
            fs::write(&item.retained, b"a different retained video").unwrap();
            assert!(delete(&root, &item.id, DELETE_CONFIRMATION).is_err());
            assert_eq!(
                fs::read(&item.retained).unwrap(),
                b"a different retained video"
            );
        }

        #[test]
        fn replaced_source_never_reaches_system_trash() {
            let (_temp, root, source, identity) = fixture();
            fs::write(&source, b"replacement").unwrap();
            assert!(organize(&root, &source, &identity, true).is_err());
            assert_eq!(fs::read(&source).unwrap(), b"replacement");
        }

        #[test]
        fn a_verified_copy_is_durable_before_the_original_is_removed() {
            let (_temp, root, source, identity) = fixture();
            let folder = open_directory(source.parent().unwrap()).unwrap();
            let id = "abc-1";
            let retained_path = source.with_file_name(QUARANTINE_DIRECTORY).join(id);
            fs::create_dir_all(&retained_path).unwrap();
            let retained = open_directory(&retained_path).unwrap();
            let mut receipt = Receipt {
                original: source.clone(),
                identity,
                volume: Volume::read(&folder).unwrap(),
                directory_inode: retained.metadata().unwrap().ino(),
                transfer: Transfer::Copying,
            };
            write_receipt(&root, id, &receipt, false).unwrap();
            fs::write(retained_path.join(RETAINED_NAME), b"incomplete").unwrap();
            assert!(!list(&root).unwrap()[0].available);
            assert!(delete(&root, id, DELETE_CONFIRMATION).is_err());
            assert!(quarantine_by_copy(&root, id, &mut receipt, &folder, &retained).is_err());
            assert_eq!(fs::read(&source).unwrap(), b"original video");
            assert_eq!(
                fs::read(retained_path.join(RETAINED_NAME)).unwrap(),
                b"incomplete"
            );

            fs::remove_file(retained_path.join(RETAINED_NAME)).unwrap();
            quarantine_by_copy(&root, id, &mut receipt, &folder, &retained).unwrap();
            assert!(!source.exists());
            assert!(list(&root).unwrap()[0].available);
            restore(&root, id).unwrap();
            assert_eq!(fs::read(&source).unwrap(), b"original video");
        }
    }
}
