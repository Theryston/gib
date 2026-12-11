use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::fs::Identity;
use crate::encryption::Encryption;

const MEMORY_JOBS: usize = 64;
const MAX_RECORD_BYTES: usize = 256;

#[derive(Deserialize, Serialize)]
pub(super) struct DirectoryJob {
    pub index: usize,
    pub identity: Option<Identity>,
}

pub(super) struct DirectoryQueue {
    ready: VecDeque<DirectoryJob>,
    spill: Option<Spill>,
    encryption: Option<Arc<Encryption>>,
}

impl DirectoryQueue {
    pub fn new(encryption: Option<Arc<Encryption>>) -> Self {
        Self {
            ready: VecDeque::new(),
            spill: None,
            encryption,
        }
    }

    pub fn scratch_path(&self) -> Option<&Path> {
        self.spill.as_ref().map(|spill| spill.path.as_path())
    }

    pub fn push(&mut self, job: DirectoryJob) -> io::Result<()> {
        if self.ready.len() < MEMORY_JOBS && self.spill.as_ref().is_none_or(Spill::empty) {
            self.ready.push_back(job);
            return Ok(());
        }
        if self.spill.is_none() {
            self.spill = Some(Spill::new()?);
        }
        self.spill
            .as_mut()
            .expect("directory queue spill is initialized")
            .append(job, self.encryption.as_deref())
    }

    pub fn pop(&mut self) -> io::Result<Option<DirectoryJob>> {
        if let Some(job) = self.ready.pop_front() {
            return Ok(Some(job));
        }
        match &mut self.spill {
            Some(spill) if !spill.empty() => spill.next(self.encryption.as_deref()).map(Some),
            _ => Ok(None),
        }
    }
}

// The scratch file contains inventory indices and the identities observed at
// discovery. No directory handle is held while a job waits to be traversed.
struct Spill {
    file: NamedTempFile,
    path: PathBuf,
    start: u64,
    end: u64,
}

impl Spill {
    fn new() -> io::Result<Self> {
        let file = NamedTempFile::new()?;
        let path = file.path().canonicalize()?;
        Ok(Self {
            file,
            path,
            start: 0,
            end: 0,
        })
    }

    fn empty(&self) -> bool {
        self.start == self.end
    }

    fn append(&mut self, job: DirectoryJob, encryption: Option<&Encryption>) -> io::Result<()> {
        if self.empty() {
            self.start = 0;
            self.end = 0;
            self.file.as_file().set_len(0)?;
        }
        let bytes = serde_json::to_vec(&job)?;
        let bytes = match encryption {
            Some(encryption) => encryption.seal_metadata(&record_key(self.end), bytes)?,
            None => bytes,
        };
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(invalid_record());
        }
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&(bytes.len() as u16).to_le_bytes())?;
        self.file.write_all(&bytes)?;
        self.end += 2 + bytes.len() as u64;
        Ok(())
    }

    fn next(&mut self, encryption: Option<&Encryption>) -> io::Result<DirectoryJob> {
        self.file.seek(SeekFrom::Start(self.start))?;
        let mut length = [0; 2];
        self.file.read_exact(&mut length)?;
        let length = usize::from(u16::from_le_bytes(length));
        let next = self.start + 2 + length as u64;
        if length > MAX_RECORD_BYTES || next > self.end {
            return Err(invalid_record());
        }
        let mut bytes = [0; MAX_RECORD_BYTES];
        let bytes = &mut bytes[..length];
        self.file.read_exact(bytes)?;
        let bytes = match encryption {
            Some(encryption) => {
                encryption.open_metadata(&record_key(self.start), bytes, MAX_RECORD_BYTES)?
            }
            None => bytes,
        };
        let job = serde_json::from_slice(bytes)?;
        self.start = next;
        Ok(job)
    }
}

fn record_key(offset: u64) -> String {
    format!("scan-directory-queue/{offset}")
}

fn invalid_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid temporary directory queue record",
    )
}
