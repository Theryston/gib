use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::windows_directory::PinnedDirectory;

pub(super) struct BoundRoot {
    base: PinnedDirectory,
    remaining: PathBuf,
    root: OnceLock<PinnedDirectory>,
}

impl BoundRoot {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let (mut base, relative) = PinnedDirectory::volume(path)?;
        let mut parts = relative.components();
        loop {
            let remaining = parts.as_path();
            match parts.next() {
                Some(Component::Normal(name)) => match base.child(name) {
                    Ok(child) => base = child,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Self {
                            base,
                            remaining: remaining.to_owned(),
                            root: OnceLock::new(),
                        });
                    }
                    Err(error) => return Err(error),
                },
                Some(_) => return Err(invalid_component()),
                None => {
                    return Ok(Self {
                        base,
                        remaining: PathBuf::new(),
                        root: OnceLock::new(),
                    });
                }
            }
        }
    }

    pub(super) fn directory(&self, key: &Path, create: bool) -> io::Result<PinnedDirectory> {
        let root = match self.root.get() {
            Some(root) => root,
            None => {
                let root = descend(self.base.clone(), &self.remaining, create)?;
                self.root.get_or_init(|| root)
            }
        };
        descend(root.clone(), key, create)
    }

    pub(super) fn parent(&self, key: &Path, create: bool) -> io::Result<PinnedDirectory> {
        let parent = key.parent().ok_or_else(invalid_component)?;
        self.directory(parent, create)
    }
}

fn descend(
    mut directory: PinnedDirectory,
    path: &Path,
    create: bool,
) -> io::Result<PinnedDirectory> {
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_component());
        };
        directory = match directory.child(name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                match fs::create_dir(directory.path().join(name)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                directory.child(name)?
            }
            child => child?,
        };
    }
    Ok(directory)
}

fn invalid_component() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid Local storage path component",
    )
}

pub(super) fn open_file(path: &Path, flags: &mut OpenOptions) -> io::Result<File> {
    let file = flags
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular file",
        ));
    }
    Ok(file)
}
