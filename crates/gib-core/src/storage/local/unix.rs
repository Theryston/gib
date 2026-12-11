use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use rustix::fs::{AtFlags, Dir, Mode, OFlags, linkat, mkdirat, open, openat, unlinkat};

use super::CreateOutcome;

pub(super) struct BoundRoot {
    path: PathBuf,
    base_path: PathBuf,
    base: File,
    root: OnceLock<File>,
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
            match open_directory(&base, name, false) {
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
        })
    }

    pub(super) fn directory(&self, key: &Path, create: bool) -> io::Result<File> {
        let root = self.root()?;
        match root {
            Some(root) => descend(root, key, create),
            None => {
                check_identity(&self.base, &self.base_path)?;
                let relative = self
                    .path
                    .strip_prefix(&self.base_path)
                    .map_err(io::Error::other)?;
                let root = descend(&self.base, relative, create)?;
                let root = self.root.get_or_init(|| root);
                check_identity(root, &self.path)?;
                descend(root, key, create)
            }
        }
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

fn descend(root: &File, path: &Path, create: bool) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_component());
        };
        directory = open_directory(&directory, name, create)?;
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

fn sync_directory(directory: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return File::from(open_for_io(directory)?).sync_all();
    #[cfg(not(target_os = "linux"))]
    directory.sync_all()
}

fn open_directory(parent: &File, name: &OsStr, create: bool) -> io::Result<File> {
    let open = || openat(parent, name, traversal_flags(), Mode::empty());
    let directory = match open() {
        Err(rustix::io::Errno::NOENT) if create => {
            match mkdirat(parent, name, Mode::from_raw_mode(0o777)) {
                Ok(()) => sync_directory(parent)?,
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            open()?
        }
        result => result?,
    };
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
    if matches!(result, Ok(CreateOutcome::Created)) {
        sync_directory(parent)?;
        sync_directory(&open_directory(parent, OsStr::new(".."), false)?)?;
    }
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
