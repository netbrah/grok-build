use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use xai_grok_config::session_io as fs;
use xai_grok_lifecycle::BootId;
use xai_tty_utils::probe_process;

use super::{invalid, optional};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lease {
    pub generation: u64,
    pub writer_uuid: Uuid,
    host: String,
    pid: u32,
    pgid: u32,
    start_time: u64,
    boot_id: Option<String>,
    // A reservation records the last header observed under the predecessor
    // fence. A later completion in a skipped slot cannot silently join the chain.
    pub predecessor: Option<u64>,
}

fn host() -> io::Result<String> {
    let name = gethostname::gethostname();
    if name.is_empty() {
        return Err(invalid("missing lease host"));
    }
    Ok(blake3::hash(name.as_encoded_bytes()).to_hex().to_string())
}

fn path(root: &Path, generation: u64) -> PathBuf {
    root.join("lease")
        .join(format!("lease.{generation:06}.json"))
}

fn read(root: &Path, generation: u64) -> io::Result<Lease> {
    let lease: Lease = serde_json::from_slice(&fs::read(&path(root, generation), 4096)?)?;
    if lease.generation != generation || lease.writer_uuid.is_nil() {
        return Err(invalid("lease identity mismatch"));
    }
    Ok(lease)
}

pub(super) fn reservations(root: &Path) -> io::Result<Vec<Lease>> {
    through(root, u64::MAX)
}

pub(super) fn through(root: &Path, last: u64) -> io::Result<Vec<Lease>> {
    let mut leases = Vec::new();
    for file in optional(fs::list(&root.join("lease")))?.unwrap_or_default() {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| invalid("invalid lease name"))?;
        if name.starts_with(".tmp-") {
            continue;
        }
        let generation = name
            .strip_prefix("lease.")
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| invalid("invalid lease reservation"))?;
        if generation > last {
            continue;
        }
        if file != path(root, generation) {
            return Err(invalid("noncanonical lease name"));
        }
        leases.push(read(root, generation)?);
    }
    leases.sort_by_key(|l| l.generation);
    if !leases.iter().zip(1..).all(|(l, i)| l.generation == i) {
        return Err(invalid("missing lease reservation"));
    }
    Ok(leases)
}

// A task may exit while its host process stays alive. Only the owner that
// failed to start or dropped its writer can retire this particular UUID.
static RETIRED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
    std::sync::LazyLock::new(Default::default);

impl Lease {
    pub(super) fn retire_local(&self) {
        if let Ok(mut retired) = RETIRED.lock() {
            retired.insert(self.writer_uuid);
        }
    }

    pub(super) fn fence(&self, root: &Path) -> io::Result<()> {
        let next = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("generation overflow"))?;
        if optional(fs::open(&path(root, next)))?.is_some() || read(root, self.generation)? != *self
        {
            return Err(io::Error::other("session writer fenced"));
        }
        Ok(())
    }

    pub(super) fn require_quiescent(&self) -> io::Result<()> {
        self.quiescent_with(std::env::var("GROK_SESSION_FENCED_WRITER").ok().as_deref())
    }

    fn quiescent_with(&self, externally_fenced: Option<&str>) -> io::Result<()> {
        if self.pid == std::process::id()
            && self.host == host()?
            && RETIRED
                .lock()
                .is_ok_and(|retired| retired.contains(&self.writer_uuid))
        {
            return Ok(());
        }
        // The operator attests that this exact writer has been externally
        // fenced. A blanket override could also evict a concurrent successor.
        let attested = externally_fenced == Some(self.writer_uuid.to_string().as_str());
        if self.host == host()?
            && let (Some(previous), Some(current)) = (&self.boot_id, BootId::current())
        {
            if previous != current.as_str() {
                return Ok(());
            }
            match probe_process(self.pid) {
                Ok(None) => return Ok(()),
                Ok(Some(peer)) if peer.start_time != self.start_time => return Ok(()),
                Ok(Some(peer)) if peer.pgid == self.pgid => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "session writer is still running",
                    ));
                }
                _ => {}
            }
        }
        if attested {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "cannot verify prior writer. Fence it externally before setting GROK_SESSION_FENCED_WRITER={}",
                self.writer_uuid
            ),
        ))
    }

    pub(super) fn reserve(root: &Path, latest: u64, predecessor: Option<u64>) -> io::Result<Self> {
        let generation = latest
            .checked_add(1)
            .ok_or_else(|| invalid("generation overflow"))?;
        let owner =
            probe_process(std::process::id())?.ok_or_else(|| invalid("unknown writer identity"))?;
        let lease = Self {
            generation,
            writer_uuid: Uuid::new_v4(),
            host: host()?,
            pid: owner.pid,
            pgid: owner.pgid,
            start_time: owner.start_time,
            boot_id: BootId::current().map(|b| b.as_str().to_owned()),
            predecessor,
        };
        let file = path(root, generation);
        match fs::publish(&file, &serde_json::to_vec(&lease)?, false) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                read(root, generation)?.require_quiescent()?;
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "lease changed during open",
                ));
            }
            result => result.inspect_err(|_| lease.retire_local())?,
        }
        lease.fence(root).inspect_err(|_| lease.retire_local())?;
        Ok(lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_v2_racing_reservations_see_a_complete_winner() {
        let dir = tempfile::tempdir().unwrap();
        fs::ensure_dir(&dir.path().join("lease")).unwrap();
        let start = std::sync::Barrier::new(2);
        let reserve = || {
            start.wait();
            Lease::reserve(dir.path(), 0, None)
        };
        std::thread::scope(|scope| {
            let peer = scope.spawn(reserve);
            let first = reserve();
            let second = peer.join().unwrap();
            let (winner, loser) = if first.is_ok() {
                (first, second)
            } else {
                (second, first)
            };
            assert_eq!(loser.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert_eq!(reservations(dir.path()).unwrap(), vec![winner.unwrap()]);
        });
    }

    #[test]
    fn foreign_and_unknown_owners_require_their_exact_external_fence() {
        let tmp = tempfile::tempdir().unwrap();
        fs::ensure_dir(&tmp.path().join("lease")).unwrap();
        let lease = Lease::reserve(tmp.path(), 0, None).unwrap();
        let fence = lease.writer_uuid.to_string();
        let mut foreign = lease.clone();
        foreign.host = "different".to_owned();
        let mut unknown = lease.clone();
        unknown.boot_id = None;
        for prior in [foreign, unknown] {
            for attestation in [
                None,
                Some("true"),
                Some(Uuid::new_v4().to_string().as_str()),
            ] {
                assert_eq!(
                    prior.quiescent_with(attestation).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            prior.quiescent_with(Some(&fence)).unwrap();
        }
        if lease.boot_id.is_some() {
            assert!(lease.quiescent_with(Some(&fence)).is_err());
        }
    }
}
