use std::sync::Arc;
use std::{fmt, io};

use argon2::{Algorithm, Argon2, Block, Params, Version};
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

const SALT_SIZE: usize = 16;
const KEY_SIZE: usize = 32;
const NONCE_SIZE: usize = 24;
const TAG_SIZE: usize = 16;
pub(crate) const FRAME_SIZE: usize = NONCE_SIZE + TAG_SIZE;
const KDF_V1: u8 = 1;
pub(crate) const ENVELOPE_SIZE: usize = 1 + SALT_SIZE + KEY_SIZE + FRAME_SIZE;
pub(crate) const METADATA_MAGIC: &[u8] = b"GIBAEAD\x01";
pub(crate) const METADATA_OVERHEAD: usize = METADATA_MAGIC.len() + FRAME_SIZE;

/// Password and initialization intent supplied by the application.
#[derive(Clone, Default)]
pub struct RepositoryAccess {
    pub(crate) create_encrypted: bool,
    pub(crate) password: Option<Arc<Zeroizing<Vec<u8>>>>,
}

impl RepositoryAccess {
    /// Largest password accepted by the versioned repository unlock.
    pub const MAX_PASSWORD_BYTES: usize = 4096;

    /// Requires encrypted protection if this operation initializes a repository.
    pub fn encrypt_on_creation(mut self) -> Self {
        self.create_encrypted = true;
        self
    }

    /// Supplies a password owned by the operation context.
    pub fn with_password(mut self, password: impl Into<Vec<u8>>) -> Self {
        self.password = Some(Arc::new(Zeroizing::new(password.into())));
        self
    }

    pub(crate) fn passphrase(&self) -> Option<&[u8]> {
        self.password.as_ref().map(|password| password.as_slice())
    }
}

impl fmt::Debug for RepositoryAccess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RepositoryAccess")
            .field("create_encrypted", &self.create_encrypted)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Encryption {
    cipher: XChaCha20Poly1305,
    id_key: Zeroizing<[u8; KEY_SIZE]>,
}

impl Encryption {
    fn new(mut key: Zeroizing<[u8; KEY_SIZE]>) -> Self {
        // Derive independent keys for AEAD and content-addressed object names.
        let master = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&key[..])
            .expect("HMAC supports a 32-byte key");
        let derive = |label: &[u8]| {
            let mut mac = master.clone();
            mac.update(label);
            mac.finalize().into_bytes()
        };
        let id_key = Zeroizing::new(derive(b"gib.v1/object-id").into());
        key.copy_from_slice(&derive(b"gib.v1/aead"));
        Self {
            cipher: XChaCha20Poly1305::new((&*key).into()),
            id_key,
        }
    }

    pub(crate) fn digest(&self, kind: &str, bytes: &[u8]) -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&self.id_key[..])
            .expect("HMAC supports a 32-byte key");
        mac.update(&(kind.len() as u64).to_le_bytes());
        mac.update(kind.as_bytes());
        mac.update(bytes);
        mac.finalize().into_bytes().into()
    }

    pub(crate) fn seal_metadata(&self, key: &str, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        let frame = self.seal(key.as_bytes(), &mut bytes)?;
        Ok([METADATA_MAGIC, &frame, &bytes].concat())
    }

    pub(crate) fn open_metadata<'a>(
        &self,
        key: &str,
        bytes: &'a mut [u8],
        limit: usize,
    ) -> io::Result<&'a [u8]> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "repository authentication failed",
            )
        };
        let (magic, record) = bytes
            .split_at_mut_checked(METADATA_MAGIC.len())
            .ok_or_else(invalid)?;
        let (frame, body) = record
            .split_first_chunk_mut::<FRAME_SIZE>()
            .ok_or_else(invalid)?;
        if magic != METADATA_MAGIC || body.len() > limit {
            return Err(invalid());
        }
        self.open(key.as_bytes(), body, frame)?;
        Ok(body)
    }

    pub(crate) fn seal(&self, aad: &[u8], bytes: &mut [u8]) -> io::Result<[u8; FRAME_SIZE]> {
        seal(&self.cipher, aad, bytes)
    }

    pub(crate) fn open(
        &self,
        aad: &[u8],
        bytes: &mut [u8],
        frame: &[u8; FRAME_SIZE],
    ) -> io::Result<()> {
        open(&self.cipher, aad, bytes, frame)
    }
}

pub(crate) fn create_envelope(password: &[u8], header: &[u8]) -> io::Result<(Vec<u8>, Encryption)> {
    let mut salt = [0; SALT_SIZE];
    getrandom::fill(&mut salt).map_err(io::Error::from)?;
    let wrap = wrapping_cipher(password, &salt)?;
    let mut key = Zeroizing::new([0; KEY_SIZE]);
    getrandom::fill(&mut key[..]).map_err(io::Error::from)?;
    let mut envelope = Vec::with_capacity(ENVELOPE_SIZE);
    envelope.push(KDF_V1);
    envelope.extend_from_slice(&salt);
    let aad = [header, &envelope].concat();
    let mut boxed_key = Zeroizing::new(*key);
    let frame = seal(&wrap, &aad, &mut boxed_key[..])?;
    envelope.extend_from_slice(&frame);
    envelope.extend_from_slice(&boxed_key[..]);
    Ok((envelope, Encryption::new(key)))
}

pub(crate) fn valid_envelope(envelope: &[u8]) -> bool {
    envelope.len() == ENVELOPE_SIZE && envelope[0] == KDF_V1
}

pub(crate) fn unlock(password: &[u8], header: &[u8], envelope: &[u8]) -> io::Result<Encryption> {
    if !valid_envelope(envelope) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported key envelope",
        ));
    }
    let (params, protected) = envelope.split_at(1 + SALT_SIZE);
    let (frame, key) = protected
        .split_first_chunk::<FRAME_SIZE>()
        .expect("validated envelope");
    let wrap = wrapping_cipher(password, &params[1..])?;
    let aad = [header, params].concat();
    let mut key = Zeroizing::new(<[u8; KEY_SIZE]>::try_from(key).expect("validated envelope"));
    open(&wrap, &aad, &mut key[..], frame)?;
    Ok(Encryption::new(key))
}

fn wrapping_cipher(password: &[u8], salt: &[u8]) -> io::Result<XChaCha20Poly1305> {
    // Version 1 fixes the Argon2id v1.3 profile to RFC 9106's second option.
    // The repository cannot choose memory, time or parallelism at unlock.
    let params = Params::new(64 * 1024, 3, 4, Some(KEY_SIZE)).expect("valid Argon2id profile");
    let count = params.block_count();
    let mut blocks = Zeroizing::new(Vec::<Block>::new());
    blocks.try_reserve_exact(count).map_err(io::Error::other)?;
    blocks.resize(count, Block::default());
    let mut key = Zeroizing::new([0; KEY_SIZE]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(password, salt, &mut key[..], &mut blocks[..])
        .map_err(|_| io::Error::other("repository key derivation failed"))?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

fn seal(cipher: &XChaCha20Poly1305, aad: &[u8], bytes: &mut [u8]) -> io::Result<[u8; FRAME_SIZE]> {
    let mut nonce = [0; NONCE_SIZE];
    getrandom::fill(&mut nonce).map_err(io::Error::from)?;
    let tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), aad, bytes)
        .map_err(|_| io::Error::other("repository record encryption failed"))?;
    let mut frame = [0; FRAME_SIZE];
    frame[..NONCE_SIZE].copy_from_slice(&nonce);
    frame[NONCE_SIZE..].copy_from_slice(&tag);
    Ok(frame)
}

fn open(
    cipher: &XChaCha20Poly1305,
    aad: &[u8],
    bytes: &mut [u8],
    frame: &[u8; FRAME_SIZE],
) -> io::Result<()> {
    let (nonce, tag) = frame.split_at(NONCE_SIZE);
    cipher
        .decrypt_in_place_detached(XNonce::from_slice(nonce), aad, bytes, Tag::from_slice(tag))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "repository authentication failed",
            )
        })
}
