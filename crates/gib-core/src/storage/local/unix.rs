use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, Dir, Mode, OFlags, linkat, mkdirat, open, openat, statat, unlinkat};

use super::CreateOutcome;

pub(super) struct BoundRoot {
    path: PathBuf,
    base_path: PathBuf,
    base: File,
    root: OnceLock<File>,
    root_entry_synced: AtomicBool,
}

#[derive(Clone, Copy)]
enum DirectoryAccess {
    Read,
    Create,
    Sync,
}

impl BoundRoot {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let mut base_path = PathBuf::from("/");
        let mut base = File::from(open(&base_path, traversal_flags(), Mode::empty())?);
        for component in path
            .strip_prefix("/")
            .map_err(io::Error::other)?
            .components()
        {
            let Component::Normal(name) = component else {
                return Err(invalid_component());
            };
            match open_directory(&base, name, DirectoryAccess::Read) {
                Ok(directory) => {
                    base = directory;
                    base_path.push(name);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            path: path.to_owned(),
            base_path,
            base,
            root: OnceLock::new(),
            root_entry_synced: AtomicBool::new(false),
        })
    }

    pub(super) fn directory(&self, key: &Path, create: bool) -> io::Result<File> {
        let access = if create {
            DirectoryAccess::Create
        } else {
            DirectoryAccess::Read
        };
        self.directory_with_access(key, access)
    }

    fn directory_with_access(&self, key: &Path, access: DirectoryAccess) -> io::Result<File> {
        let root = match self.root()? {
            Some(root) => root,
            None => {
                check_identity(&self.base, &self.base_path)?;
                let relative = self
                    .path
                    .strip_prefix(&self.base_path)
                    .map_err(io::Error::other)?;
                if !matches!(access, DirectoryAccess::Read) && !relative.as_os_str().is_empty() {
                    sync_base_entry(&self.base)?;
                }
                let root = descend(&self.base, relative, access)?;
                let root = self.root.get_or_init(|| root);
                check_identity(root, &self.path)?;
                root
            }
        };
        if !matches!(access, DirectoryAccess::Read)
            && !self.root_entry_synced.load(Ordering::Acquire)
        {
            sync_parent(root)?;
            self.root_entry_synced.store(true, Ordering::Release);
        }
        descend(root, key, access)
    }

    fn root(&self) -> io::Result<Option<&File>> {
        if let Some(root) = self.root.get() {
            check_identity(root, &self.path)?;
            Ok(Some(root))
        } else {
            Ok(None)
        }
    }

    pub(super) fn object(&self, key: &Path, create: bool) -> io::Result<(File, OsString)> {
        let parent = key.parent().ok_or_else(invalid_component)?;
        let name = key.file_name().ok_or_else(invalid_component)?;
        Ok((self.directory(parent, create)?, name.to_owned()))
    }

    pub(super) fn confirm_created(&self, key: &Path) -> io::Result<()> {
        let parent = key.parent().ok_or_else(invalid_component)?;
        let name = key.file_name().ok_or_else(invalid_component)?;
        let directory = self.directory_with_access(parent, DirectoryAccess::Sync)?;
        let _object = open_file(&directory, name, OFlags::RDONLY)?;
        sync_directory(&directory)
    }
}

fn check_identity(bound: &File, path: &Path) -> io::Result<()> {
    let saved = bound.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(named) if named.is_dir() && saved.dev() == named.dev() && saved.ino() == named.ino() => {
            Ok(())
        }
        Ok(_) => Err(io::Error::other("Local repository path changed")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(io::Error::other("Local repository path changed"))
        }
        Err(error) => Err(error),
    }
}

fn invalid_component() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid Local storage path component",
    )
}

fn descend(root: &File, path: &Path, access: DirectoryAccess) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_component());
        };
        directory = open_directory(&directory, name, access)?;
    }
    Ok(directory)
}

fn traversal_flags() -> OFlags {
    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let access = OFlags::RDONLY;
    access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(target_os = "linux")]
fn open_for_io(directory: &File) -> io::Result<std::os::fd::OwnedFd> {
    Ok(openat(
        directory,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

pub(super) fn sync_directory(directory: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return File::from(open_for_io(directory)?).sync_all();
    #[cfg(not(target_os = "linux"))]
    directory.sync_all()
}

fn sync_parent(directory: &File) -> io::Result<()> {
    sync_directory(&open_directory(
        directory,
        OsStr::new(".."),
        DirectoryAccess::Read,
    )?)
}

fn sync_base_entry(directory: &File) -> io::Result<()> {
    let parent = open_directory(directory, OsStr::new(".."), DirectoryAccess::Read)?;
    let result = sync_directory(&parent);
    #[cfg(target_os = "linux")]
    if let Err(error) = &result
        && error.kind() == io::ErrorKind::PermissionDenied
        && matches!(
            rustix::fs::accessat(&parent, ".", rustix::fs::Access::WRITE_OK, AtFlags::EACCESS),
            Err(rustix::io::Errno::ACCESS)
        )
    {
        // A read-only namespace above the configured writable location may
        // grant traversal only. It cannot contain a directory we just created.
        return Ok(());
    }
    result
}

fn open_directory(parent: &File, name: &OsStr, access: DirectoryAccess) -> io::Result<File> {
    let open = || openat(parent, name, traversal_flags(), Mode::empty());
    let directory = match open() {
        Err(rustix::io::Errno::NOENT) if matches!(access, DirectoryAccess::Create) => {
            match mkdirat(parent, name, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            open()?
        }
        result => result?,
    };
    if !matches!(access, DirectoryAccess::Read) {
        // `open` and a losing mkdir may both observe a name another writer
        // installed before finishing its own durability barrier.
        sync_directory(parent)?;
    }
    Ok(directory.into())
}

pub(super) fn names(directory: &File) -> io::Result<Vec<OsString>> {
    #[cfg(target_os = "linux")]
    let entries = Dir::new(open_for_io(directory)?)?;
    #[cfg(not(target_os = "linux"))]
    let entries = Dir::read_from(directory)?;
    entries
        .filter_map(|entry| match entry {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(Ok(OsString::from_vec(
                entry.file_name().to_bytes().to_vec(),
            ))),
            Err(error) => Some(Err(error.into())),
        })
        .collect()
}

pub(super) fn open_file(parent: &File, name: &OsStr, flags: OFlags) -> io::Result<File> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(parent, name, flags, Mode::from_raw_mode(0o666))?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular file",
        ));
    }
    Ok(file)
}

pub(super) fn remove_file(parent: &File, name: &OsStr) -> io::Result<()> {
    unlinkat(parent, name, AtFlags::empty())?;
    sync_directory(parent)
}

pub(super) fn create_file(
    parent: &File,
    name: &OsStr,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<CreateOutcome> {
    // A pack or content-addressed object may be reused after an interrupted
    // write. Sync its directory at the caller before adopting the name.
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Ok(CreateOutcome::AlreadyExists),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }

    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let temporary = format!(".gib-tmp-{}", hex::encode(random));
    let mut file = File::from(openat(
        parent,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        match publish(parent, &temporary, name) {
            Ok(()) => Ok(CreateOutcome::Created),
            Err(rustix::io::Errno::EXIST) => Ok(CreateOutcome::AlreadyExists),
            Err(error) => Err(error.into()),
        }
    })();
    let _ = unlinkat(parent, temporary.as_str(), AtFlags::empty());
    result
}

fn publish(parent: &File, temporary: &str, name: &OsStr) -> rustix::io::Result<()> {
    #[cfg(any(
        target_os = "android",
        target_os = "linux",
        target_vendor = "apple",
        target_os = "redox",
    ))]
    {
        use rustix::fs::{RenameFlags, renameat_with};

        match renameat_with(parent, temporary, parent, name, RenameFlags::NOREPLACE) {
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL) => {}
            result => return result,
        }
    }
    linkat(parent, temporary, parent, name, AtFlags::empty())
}
