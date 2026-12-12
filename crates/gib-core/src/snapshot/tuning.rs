use std::fmt;
use std::str::FromStr;

use super::codec::Encoder;
use super::pack::{
    LOCAL_INITIAL_PACK_TARGET, PACK_HEADER, PACK_TARGET, RECORD_BUFFER_OVERHEAD,
    WINDOW_BUFFER_OVERHEAD,
};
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
        let workspace = encoder.map_or(0, |encoder| encoder.extra_bytes(max_chunk));
        let payload = max_chunk + frame;
        let minimum = (payload + TRANSFER_BUFFER)
            .max(payload + workspace)
            .max(TRANSFER_RESERVATION);
        if self.memory_budget < minimum {
            return Err(BackupTuningError(format!(
                "--memory-budget (backup.memory_budget) is {} bytes. The minimum for a {}-byte chunk target ({effective_target} effective bytes) at compression level {} is {minimum} bytes",
                self.memory_budget, self.chunk_size, self.compress,
            )));
        }
        let record = payload + RECORD_BUFFER_OVERHEAD;
        let mut limits = Limits {
            min_chunk: effective_target / 2,
            max_chunk,
            chunk_mask: (effective_target.next_power_of_two() - 1) as u64,
            encoder,
            workers: 1,
            frame,
            handoff_bytes: 1,
            read_buffer: TRANSFER_BUFFER,
            pack_target: PACK_TARGET,
            retain_bytes: 0,
            overlap: false,
            parallel_file_hash: false,
            single_record_window: true,
            staging_slack: 0,
            reservation: minimum,
        };
        // At the lowest compression budgets, reading and encoding have
        // separate reservations. A single inline record crosses that boundary.
        if self.memory_budget
            < TRANSFER_BUFFER / 2 + PACK_HEADER + WINDOW_BUFFER_OVERHEAD + record + workspace
        {
            return Ok(limits);
        }
        // At the previous one-record minimum, spend part of the read buffer
        // on descriptors instead of increasing the required budget.
        let read_buffer = TRANSFER_BUFFER
            .min(self.memory_budget - PACK_HEADER - WINDOW_BUFFER_OVERHEAD - record - workspace);
        let fixed = read_buffer + PACK_HEADER + WINDOW_BUFFER_OVERHEAD;
        let available = self.memory_budget - fixed;
        let workers = self.concurrency.min(64).min(
            (available - record)
                .checked_div(workspace)
                .unwrap_or(usize::MAX),
        );
        let staging = available - workers * workspace;
        let target = PACK_TARGET as usize;
        let retain_bytes = if staging >= 2 * target + record {
            target
        } else {
            0
        };
        let window = (staging - retain_bytes).min(target + record - 1);
        let overlap =
            workers > 1 && staging - retain_bytes - window >= window + WINDOW_BUFFER_OVERHEAD;
        let staged_windows = window + usize::from(overlap) * (window + WINDOW_BUFFER_OVERHEAD);
        // A complete chunk may take the window across the handoff threshold.
        let handoff_bytes = window - record + 1;
        // The scanner can hash the next window while this one is being encoded.
        limits.workers = workers - usize::from(overlap);
        limits.handoff_bytes = handoff_bytes;
        limits.read_buffer = read_buffer;
        limits.retain_bytes = retain_bytes;
        limits.overlap = overlap;
        limits.single_record_window = false;
        limits.staging_slack = staging - staged_windows - retain_bytes;
        limits.reservation =
            (fixed + staged_windows + retain_bytes + workers * workspace).max(TRANSFER_RESERVATION);
        Ok(limits)
    }
}

/// Bounds a read window, a retained partial pack and the workspace for each
/// transform worker. Records transfer their buffers into packs without copies.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub min_chunk: usize,
    pub max_chunk: usize,
    pub chunk_mask: u64,
    pub encoder: Option<Encoder>,
    pub workers: usize,
    pub frame: usize,
    pub handoff_bytes: usize,
    pub read_buffer: usize,
    pub pack_target: u64,
    pub retain_bytes: usize,
    pub overlap: bool,
    pub parallel_file_hash: bool,
    pub single_record_window: bool,
    staging_slack: usize,
    pub reservation: usize,
}

impl Limits {
    pub(super) fn for_initial_local_backup(mut self) -> Self {
        // Raw chunks can retain spare capacity. Allow a larger pending pack
        // while leaving the existing source windows and workers fully budgeted.
        let retain_bytes = 2 * LOCAL_INITIAL_PACK_TARGET as usize;
        let extra = retain_bytes - self.retain_bytes;
        if self.staging_slack >= extra {
            self.pack_target = LOCAL_INITIAL_PACK_TARGET;
            self.retain_bytes = retain_bytes;
            self.staging_slack -= extra;
            self.reservation += extra;
        }
        // The scanner already owns a slot during overlap. Reserve one more
        // processing slot and one chunk for the whole-file hash.
        let hash_buffer =
            self.max_chunk + self.frame + RECORD_BUFFER_OVERHEAD + WINDOW_BUFFER_OVERHEAD;
        if self.overlap && self.workers >= 2 && self.staging_slack >= hash_buffer {
            self.workers -= 1;
            self.staging_slack -= hash_buffer;
            self.reservation += hash_buffer;
            self.parallel_file_hash = true;
        }
        self
    }

    pub(super) fn pack_batch_budget(self) -> usize {
        if cfg!(unix) && self.pack_target == LOCAL_INITIAL_PACK_TARGET {
            self.staging_slack
        } else {
            0
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_parallel_file_hash_only_when_workers_and_bytes_can_cover_it() {
        for concurrency in 1..=4 {
            let tuning = BackupTuning {
                concurrency,
                ..BackupTuning::default()
            };
            let ordinary = tuning.limits(false).unwrap();
            assert_eq!(ordinary.overlap, concurrency > 1);
            assert_eq!(
                ordinary.workers + usize::from(ordinary.overlap),
                concurrency
            );
            let limits = ordinary.for_initial_local_backup();
            assert_eq!(limits.parallel_file_hash, concurrency >= 3);
            assert_eq!(
                limits.workers
                    + usize::from(limits.overlap)
                    + usize::from(limits.parallel_file_hash),
                concurrency
            );
            assert!(limits.reservation + limits.pack_batch_budget() <= tuning.memory_budget);
        }
        let tight = BackupTuning {
            memory_budget: 4 * 1024 * 1024,
            ..BackupTuning::default()
        }
        .limits(false)
        .unwrap()
        .for_initial_local_backup();
        assert!(!tight.parallel_file_hash);
    }

    #[test]
    fn charges_descriptors_without_raising_the_one_record_minimum() {
        for encrypted in [false, true] {
            for compress in [0, 1, 3, 22] {
                let chunk_size = BackupTuning::MAX_CHUNK_TARGET;
                let max_chunk = 2 * chunk_size;
                let workspace = if compress == 0 {
                    0
                } else {
                    Encoder::new(compress, max_chunk)
                        .unwrap()
                        .extra_bytes(max_chunk)
                };
                let payload = max_chunk + usize::from(encrypted) * crate::encryption::FRAME_SIZE;
                let mut tuning = BackupTuning {
                    compress,
                    chunk_size,
                    memory_budget: (payload + TRANSFER_BUFFER)
                        .max(payload + workspace)
                        .max(TRANSFER_RESERVATION),
                    concurrency: usize::MAX,
                };
                let minimum = tuning.limits(encrypted).unwrap();
                assert_eq!(minimum.workers, if compress == 0 { 64 } else { 1 });
                assert_eq!(minimum.single_record_window, compress > 0);
                assert!(minimum.reservation <= tuning.memory_budget);
                assert!(!minimum.overlap);
                tuning.memory_budget -= 1;
                assert!(tuning.limits(encrypted).is_err());
                tuning.memory_budget = usize::MAX;
                let maximum = tuning.limits(encrypted).unwrap().for_initial_local_backup();
                assert!((1..=64).contains(&maximum.workers));
                assert!(
                    maximum
                        .reservation
                        .checked_add(maximum.pack_batch_budget())
                        .is_some()
                );
            }
        }
    }

    #[tokio::test]
    async fn compressed_backups_restore_at_the_previous_minimum_budget() {
        use crate::{BackupRequest, RepositoryAccess, RestoreRequest, Storage, backup, restore};
        use std::fs;

        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        fs::create_dir(&source).unwrap();
        let mut state = 47_u64;
        let random: Vec<_> = (0..112 * 1024 + 41)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let repeated = random[..4096].repeat(17);
        fs::write(source.join("random"), &random).unwrap();
        fs::write(source.join("repeated"), &repeated).unwrap();
        fs::write(source.join("small"), b"small file").unwrap();

        for encrypted in [false, true] {
            for compress in [1, 3, 22] {
                let chunk_size = 32 * 1024;
                let max_chunk = 2 * chunk_size;
                let workspace = Encoder::new(compress, max_chunk)
                    .unwrap()
                    .extra_bytes(max_chunk);
                let payload = max_chunk + usize::from(encrypted) * crate::encryption::FRAME_SIZE;
                let memory_budget = (payload + TRANSFER_BUFFER)
                    .max(payload + workspace)
                    .max(TRANSFER_RESERVATION);
                let tuning = BackupTuning {
                    compress,
                    chunk_size,
                    concurrency: 64,
                    memory_budget,
                };
                assert!(tuning.limits(encrypted).unwrap().single_record_window);
                let suffix = format!("{compress}-{encrypted}");
                let storage =
                    Storage::local(fixture.path().join(format!("repo-{suffix}"))).unwrap();
                let mut backup_request =
                    BackupRequest::new(storage.clone(), &source).with_tuning(tuning);
                let target = fixture.path().join(format!("restore-{suffix}"));
                let mut restore_request = RestoreRequest::new(storage, "latest", &target);
                if encrypted {
                    let access =
                        RepositoryAccess::default().with_password(b"test password".to_vec());
                    backup_request =
                        backup_request.with_access(access.clone().encrypt_on_creation());
                    restore_request = restore_request.with_access(access);
                }
                let backed_up = backup(backup_request).await.unwrap();
                assert_eq!(backed_up.peak_processing_workers, 1);
                assert!(backed_up.peak_reserved_bytes <= memory_budget);
                restore(restore_request).await.unwrap();
                assert_eq!(fs::read(target.join("random")).unwrap(), random);
                assert_eq!(fs::read(target.join("repeated")).unwrap(), repeated);
                assert_eq!(fs::read(target.join("small")).unwrap(), b"small file");
            }
        }
    }
}
