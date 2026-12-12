use std::fmt;
use std::str::FromStr;

use super::codec::Encoder;
use crate::storage::{TRANSFER_BUFFER, TRANSFER_RESERVATION};

/// A positive byte quantity as whole bytes or an integer with an SI/IEC unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupSize(usize);

impl BackupSize {
    pub fn bytes(self) -> usize {
        self.0
    }
}

impl FromStr for BackupSize {
    type Err = BackupTuningError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || BackupTuningError("expected a supported positive whole-byte size".into());
        let value = value.trim();
        let (number, suffix) = value.split_at(value.bytes().take_while(u8::is_ascii_digit).count());
        let number = number
            .parse::<u64>()
            .ok()
            .filter(|&number| number > 0)
            .ok_or_else(invalid)?;
        let suffix = suffix.trim().to_ascii_uppercase();
        let (base, exponent): (u64, _) = match suffix.as_str() {
            "" | "B" => (1, 0),
            "KB" => (1000, 1),
            "MB" => (1000, 2),
            "GB" => (1000, 3),
            "TB" => (1000, 4),
            "PB" => (1000, 5),
            "EB" => (1000, 6),
            "KIB" => (1024, 1),
            "MIB" => (1024, 2),
            "GIB" => (1024, 3),
            "TIB" => (1024, 4),
            "PIB" => (1024, 5),
            "EIB" => (1024, 6),
            _ => return Err(invalid()),
        };
        number
            .checked_mul(base.pow(exponent))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .map(Self)
            .ok_or_else(invalid)
    }
}

/// Effective backup settings. Limits apply to source and processing buffers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupTuning {
    pub compress: i32,
    pub chunk_size: usize,
    pub concurrency: usize,
    pub memory_budget: usize,
}

impl Default for BackupTuning {
    fn default() -> Self {
        Self {
            compress: 3,
            chunk_size: 256 * 1024,
            concurrency: 4,
            memory_budget: 128 * 1024 * 1024,
        }
    }
}

impl BackupTuning {
    pub(crate) const MAX_CHUNK_TARGET: usize = 8 * 1024 * 1024;
    // A 512-byte minimum boundary keeps the serialized digest list below
    // one seventh of the input, even when every chunk ends at that boundary.
    const MIN_EFFECTIVE_CHUNK_TARGET: usize = 1024;

    pub(super) fn limits(self, encrypted: bool) -> Result<Limits, BackupTuningError> {
        if !(0..=22).contains(&self.compress) {
            return Err(BackupTuningError(
                "--compress (backup.compress) must be from 0 through 22".into(),
            ));
        }
        if !(1..=Self::MAX_CHUNK_TARGET).contains(&self.chunk_size) {
            return Err(BackupTuningError(
                "--chunk-size (backup.chunk_size) must be from 1 byte through 8 MiB".into(),
            ));
        }
        if self.concurrency == 0 {
            return Err(BackupTuningError(
                "--concurrency (backup.concurrency) must be positive".into(),
            ));
        }
        let effective_target = self.chunk_size.max(Self::MIN_EFFECTIVE_CHUNK_TARGET);
        let max_chunk = effective_target * 2;
        let encoder = (self.compress > 0)
            .then(|| Encoder::new(self.compress, max_chunk))
            .transpose()
            .map_err(|error| BackupTuningError(format!("--compress: {error}")))?;
        let frame = if encrypted {
            crate::encryption::FRAME_SIZE
        } else {
            0
        };
        let transform =
            max_chunk + frame + encoder.map_or(0, |encoder| encoder.extra_bytes(max_chunk));
        let minimum = (max_chunk + TRANSFER_BUFFER + frame)
            .max(transform)
            .max(TRANSFER_RESERVATION);
        if self.memory_budget < minimum {
            return Err(BackupTuningError(format!(
                "--memory-budget (backup.memory_budget) is {} bytes. The minimum for a {}-byte chunk target ({effective_target} effective bytes) at compression level {} is {minimum} bytes",
                self.memory_budget, self.chunk_size, self.compress,
            )));
        }
        let staging =
            super::pack::MemoryStaging::for_budget(max_chunk, frame, self.memory_budget, minimum);
        let available = self.memory_budget - staging.map_or(0, |staging| staging.reservation);
        Ok(Limits {
            min_chunk: effective_target / 2,
            max_chunk,
            chunk_mask: (effective_target.next_power_of_two() - 1) as u64,
            encoder,
            workers: self.concurrency.min(available / transform).min(64),
            transform,
            staging,
        })
    }
}

/// Processing occurs in separate scan, compression and transfer phases. Only
/// buffers within each phase coexist. A transformation batch reserves its
/// worst-case input, codec workspace and output before starting any worker.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub min_chunk: usize,
    pub max_chunk: usize,
    pub chunk_mask: u64,
    pub encoder: Option<Encoder>,
    pub workers: usize,
    pub transform: usize,
    pub staging: Option<super::pack::MemoryStaging>,
}

/// Optional invocation or project values before applying backup defaults.
#[derive(Clone, Copy, Debug, Default)]
pub struct BackupTuningOverrides {
    pub compress: Option<i32>,
    pub chunk_size: Option<usize>,
    pub concurrency: Option<usize>,
    pub memory_budget: Option<usize>,
}

impl BackupTuningOverrides {
    pub(crate) fn resolve(self, project: Self) -> BackupTuning {
        let defaults = BackupTuning::default();
        BackupTuning {
            compress: self
                .compress
                .or(project.compress)
                .unwrap_or(defaults.compress),
            chunk_size: self
                .chunk_size
                .or(project.chunk_size)
                .unwrap_or(defaults.chunk_size),
            concurrency: self
                .concurrency
                .or(project.concurrency)
                .unwrap_or(defaults.concurrency),
            memory_budget: self
                .memory_budget
                .or(project.memory_budget)
                .unwrap_or(defaults.memory_budget),
        }
    }
}

/// Invalid settings for a backup operation.
#[derive(Debug)]
pub struct BackupTuningError(String);

impl fmt::Display for BackupTuningError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BackupTuningError {}
