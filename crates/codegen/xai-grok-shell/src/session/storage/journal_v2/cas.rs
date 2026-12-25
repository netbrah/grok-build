use std::{io, path::Path};
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::frame::{CasBlobRef, Payload};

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
