use std::{io, path::Path};
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::frame::{Blake3Hash, CasBlobRef, Payload};

use super::invalid;

pub(super) fn resolve(root: &Path, payload: &Payload) -> io::Result<Vec<u8>> {
    match payload {
        Payload::Inline(bytes) => Ok(bytes.clone()),
        Payload::Cas(reference) => {
            if !reference.is_valid() {
                return Err(invalid("invalid blob reference"));
            }
            let path = root.join("blobs").join(format!("{}.bin", reference.blake3));
            let bytes = fs::read(&path, reference.len)
                .map_err(|e| invalid(format!("missing journal blob: {e}")))?;
            if CasBlobRef::new(&bytes) != *reference {
                return Err(invalid("journal blob digest or length mismatch"));
            }
            Ok(bytes)
        }
    }
}

pub(super) fn persist(root: &Path, bytes: &[u8]) -> io::Result<Payload> {
    let payload = Payload::new(bytes);
    if let Payload::Cas(reference) = &payload {
        let dir = root.join("blobs");
        let path = dir.join(format!("{}.bin", reference.blake3));
        match fs::publish(&path, bytes, false) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                resolve(root, &payload)?;
                fs::open(&path)?.sync_all()?;
                fs::sync_dir(&dir)?;
            }
            result => result?,
        }
    }
    Ok(payload)
}

/// Persist raw bytes into the immutable CAS blob directory regardless of size
/// and return the raw 32-byte BLAKE3 digest.
pub(super) fn put_blob(root: &Path, bytes: &[u8]) -> io::Result<Blake3Hash> {
    let hash = blake3::hash(bytes);
    let hex = hash.to_hex();
    let dir = root.join("blobs");
    fs::ensure_dir(&dir)?;
    let path = dir.join(format!("{hex}.bin"));
    match fs::publish(&path, bytes, false) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let existing = fs::read(&path, bytes.len() as u64)
                .map_err(|err| invalid(format!("existing journal blob unreadable: {err}")))?;
            if *blake3::hash(&existing).as_bytes() != *hash.as_bytes() {
                return Err(invalid("existing journal blob digest mismatch"));
            }
            fs::open(&path)?.sync_all()?;
            fs::sync_dir(&dir)?;
        }
        result => result?,
    }
    Ok(*hash.as_bytes())
}

/// Resolve and integrity-check a CAS blob by its 32-byte BLAKE3 digest.
pub(super) fn get_blob(root: &Path, hash: &Blake3Hash) -> io::Result<Vec<u8>> {
    if *hash == [0u8; 32] {
        return Err(invalid("zero blake3 blob hash"));
    }
    let hex = blake3::Hash::from_bytes(*hash).to_hex();
    let path = root.join("blobs").join(format!("{hex}.bin"));
    let meta = std::fs::metadata(&path)
        .map_err(|e| invalid(format!("missing journal blob: {e}")))?;
    let bytes = fs::read(&path, meta.len())
        .map_err(|e| invalid(format!("unreadable journal blob: {e}")))?;
    if *blake3::hash(&bytes).as_bytes() != *hash {
        return Err(invalid("journal blob digest mismatch"));
    }
    Ok(bytes)
}
