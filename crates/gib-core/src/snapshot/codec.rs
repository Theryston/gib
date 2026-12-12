use std::io;
use std::mem::MaybeUninit;

use zstd::zstd_safe::{self, zstd_sys};

use super::format::Codec;

#[derive(Clone, Copy)]
pub(super) struct Encoder {
    parameters: zstd_sys::ZSTD_compressionParameters,
    workspace: usize,
}

impl Encoder {
    pub(super) fn new(level: i32, max_chunk: usize) -> io::Result<Self> {
        // These functions take and return plain values. The estimate applies
        // to the same parameters used for our one-shot, single-threaded work.
        let parameters = unsafe { zstd_sys::ZSTD_getCParams(level, max_chunk as u64, 0) };
        let estimate = unsafe { zstd_sys::ZSTD_estimateCCtxSize_usingCParams(parameters) };
        let workspace = check(estimate)?.next_multiple_of(8);
        Ok(Self {
            parameters,
            workspace,
        })
    }

    pub(super) fn extra_bytes(self, max_chunk: usize) -> usize {
        self.workspace + zstd_safe::compress_bound(max_chunk)
    }

    pub(super) fn encode(self, raw: Vec<u8>) -> io::Result<(Codec, Vec<u8>)> {
        // The static context uses this aligned storage for its entire lifetime
        // and never allocates internally. No dictionary or internal workers
        // are enabled. The context must not be freed separately.
        let mut workspace = Vec::<MaybeUninit<u64>>::with_capacity(self.workspace / 8);
        let mut encoded = Vec::<u8>::with_capacity(zstd_safe::compress_bound(raw.len()));
        let length = unsafe {
            let context =
                zstd_sys::ZSTD_initStaticCCtx(workspace.as_mut_ptr().cast(), self.workspace);
            if context.is_null() {
                return Err(io::Error::other(
                    "could not initialize the Zstandard workspace",
                ));
            }
            check(zstd_sys::ZSTD_CCtx_setCParams(context, self.parameters))?;
            check(zstd_sys::ZSTD_compress2(
                context,
                encoded.as_mut_ptr().cast(),
                encoded.capacity(),
                raw.as_ptr().cast(),
                raw.len(),
            ))?
        };
        if length < raw.len() {
            // Zstandard initialized exactly the reported number of bytes.
            unsafe { encoded.set_len(length) };
            // Returning a compact buffer allows the encoding reservation to
            // be released while the record remains in a pack.
            drop(raw);
            Ok((Codec::Zstandard, encoded.into_boxed_slice().into_vec()))
        } else {
            Ok((Codec::Raw, raw))
        }
    }
}

fn check(value: usize) -> io::Result<usize> {
    if unsafe { zstd_sys::ZSTD_isError(value) } == 0 {
        Ok(value)
    } else {
        Err(io::Error::other(zstd_safe::get_error_name(value)))
    }
}
