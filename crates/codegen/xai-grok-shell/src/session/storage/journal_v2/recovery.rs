//! Find the cuts from newest header to oldest, then decode exactly the
//! accepted lines. Never ask a decoder to inspect an excluded suffix.
use super::{
    invalid,
    lease::{self, Lease},
    optional, segment,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::{
    chain,
    frame::{Frame, FrameError, JournalEntryKind as Entry, SEGMENT_LIMIT, SegmentCutRef},
};

#[derive(Default)]
pub(super) struct Disk {
    pub frames: Vec<Frame>,
    pub leases: Vec<Lease>,
    pub active: Option<PathBuf>,
    pub segments: Vec<PathBuf>,
}

fn segments(root: &Path, leases: &[Lease], last: u64) -> io::Result<BTreeMap<u64, BTreeSet<u64>>> {
    let mut segments = BTreeMap::<u64, BTreeSet<u64>>::new();
    for path in optional(fs::list(&root.join("journal")))?.unwrap_or_default() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| invalid("invalid journal name"))?;
        if name.starts_with(".tmp-") {
            continue;
        }
        let mut parts = name.split('.');
        let generation = parts
            .nth(1)
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| invalid("invalid generation"))?;
        if generation > last {
            continue;
        }
        let index = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| invalid("invalid segment number"))?;
        let lease = generation
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|i| leases.get(i))
            .ok_or_else(|| invalid("orphan segment"))?;
        if path != segment::path(root, lease, index) {
            return Err(invalid("segment name does not match lease"));
        }
        segments.entry(generation).or_default().insert(index);
    }
    Ok(segments)
}

fn line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    remaining: usize,
) -> io::Result<Option<Frame>> {
    buf.clear();
    if reader.take(remaining as u64 + 1).read_until(b'\n', buf)? == 0 {
        return Ok(None);
    }
    if buf.len() > remaining {
        return Err(invalid("oversized segment"));
    }
    match Frame::decode(buf) {
        Err(FrameError::TornTail) => Ok(None),
        result => result.map(Some).map_err(invalid),
    }
}

pub(super) fn scan(root: &Path) -> io::Result<Disk> {
    scan_at(root, None)
}

/// A pinned active segment may keep growing. Treat the captured cut exactly
/// like a successor's inclusive seal, never decoding beyond the last row.
pub(super) fn scan_at(root: &Path, cut: Option<SegmentCutRef>) -> io::Result<Disk> {
    let last = cut.map_or(u64::MAX, |seal| seal.prev_gen);
    let leases = lease::through(root, last)?;
    let paths = segments(root, &leases, last)?;
    let mut chain = Vec::new();
    let mut seal = cut;
    let mut buf = Vec::new();
    for lease in leases.iter().rev() {
        let generation = lease.generation;
        let Some(indices) = paths.get(&generation) else {
            continue;
        };
        if !indices.contains(&0) {
            return Err(invalid("missing initial segment"));
        }
        let mut reader = BufReader::new(fs::open(&segment::path(root, lease, 0))?);
        let Some(frame) = line(&mut reader, &mut buf, SEGMENT_LIMIT)? else {
            if indices.len() != 1 {
                return Err(invalid("missing header before roll"));
            }
            // EmptyIntermediateLeaseGen. The successor must have observed
            // exactly the same gap when it reserved its generation.
            continue;
        };
        let Entry::LeaseAcquired(header) = frame.entry() else {
            return Err(invalid("missing lease header"));
        };
        if frame.generation() != generation
            || header.writer_uuid != *lease.writer_uuid.as_bytes()
            || header.prev_cut.map(|c| c.prev_gen) != lease.predecessor
            || (!chain.is_empty() && seal.map(|s| s.prev_gen) != Some(generation))
        {
            return Err(invalid("invalid or late lease header"));
        }
        chain.push((lease, indices, seal));
        seal = header.prev_cut;
    }
    if seal.is_some() {
        return Err(invalid("missing published predecessor"));
    }
    let mut frames = Vec::new();
    let mut active = None;
    let mut accepted_segments = Vec::new();
    for (lease, indices, seal) in chain.into_iter().rev() {
        let mut reached = false;
        'segments: for (expected, &index) in (0..).zip(indices) {
            if expected != index {
                return Err(invalid("missing rolled segment"));
            }
            let path = segment::path(root, lease, index);
            accepted_segments.push(path.clone());
            let mut reader = BufReader::new(fs::open(&path)?);
            let mut used = 0;
            while let Some(frame) = line(&mut reader, &mut buf, SEGMENT_LIMIT - used)? {
                if frame.generation() != lease.generation
                    || frame.prev_seg_end_crc32c().is_some() != (index != 0 && used == 0)
                {
                    return Err(invalid("bad segment link or generation"));
                }
                used += buf.len();
                reached = seal.is_some_and(|cut| cut.accepted_through_seq == frame.seq());
                if used == buf.len() {
                    active = Some(path.clone());
                }
                frames.push(frame);
                if reached {
                    break 'segments;
                }
            }
            if (!buf.is_empty() || used == 0) && indices.last() != Some(&index) {
                return Err(invalid("torn interior segment"));
            }
            if index == 0 && used == 0 {
                return Err(invalid("header disappeared"));
            }
        }
        if seal.is_some() && !reached {
            return Err(invalid("missing sealed bytes"));
        }
    }
    if cut.is_none()
        && (leases != lease::reservations(root)? || paths != segments(root, &leases, last)?)
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "journal changed during discovery",
        ));
    }
    let journal = chain::fold(&frames).map_err(invalid)?;
    if cut.is_some() && journal.tail != cut {
        return Err(invalid("lineage cut mismatch"));
    }
    Ok(Disk {
        frames,
        leases,
        active,
        segments: accepted_segments,
    })
}
