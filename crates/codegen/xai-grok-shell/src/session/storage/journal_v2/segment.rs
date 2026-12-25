use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::frame::{
    Frame, JournalEntryKind, LeaseAcquired, SegmentCursor, SegmentCutRef,
};

use super::{invalid, lease::Lease};

pub(super) fn path(root: &Path, lease: &Lease, index: u64) -> PathBuf {
    root.join("journal").join(format!(
        "journal.{:06}.{index:04}.{}.jsonl",
        lease.generation, lease.writer_uuid
    ))
}

pub(super) struct Segment {
    pub lease: Lease,
    pub tail: SegmentCutRef,
    pub index: u64,
    cursor: SegmentCursor,
    file: Option<File>,
    pub pin: Option<PathBuf>,
    length: u64,
    pub frozen: bool,
}

impl Segment {
    pub(super) fn acquire(
        root: &Path,
        latest: u64,
        prev_cut: Option<SegmentCutRef>,
    ) -> io::Result<Self> {
        let lease = Lease::reserve(root, latest, prev_cut.map(|cut| cut.prev_gen))?;
        // No Journal exists to run its drop handler if the header fails.
        // Keep the reservation on disk for recovery and never reuse its slot.
        Self::start(root, lease.clone(), prev_cut).inspect_err(|_| lease.retire_local())
    }

    pub(super) fn start(
        root: &Path,
        lease: Lease,
        prev_cut: Option<SegmentCutRef>,
    ) -> io::Result<Self> {
        let seq = prev_cut
            .map_or(0, |c| c.accepted_through_seq)
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let uuid = *lease.writer_uuid.as_bytes();
        let frame = Frame::new(
            lease.generation,
            seq,
            JournalEntryKind::LeaseAcquired(LeaseAcquired {
                writer_uuid: uuid,
                prev_cut,
            }),
        )
        .map_err(invalid)?;
        let mut segment = Self {
            tail: SegmentCutRef {
                prev_gen: lease.generation,
                prev_writer_uuid: uuid,
                accepted_through_seq: seq - 1,
                accepted_through_in_band_seq: prev_cut
                    .map_or(0, |c| c.accepted_through_in_band_seq),
                accepted_tail_crc32c: 0,
            },
            lease,
            index: 0,
            cursor: SegmentCursor::default(),
            file: None,
            pin: None,
            length: 0,
            frozen: false,
        };
        segment.append(root, frame)?;
        Ok(segment)
    }

    pub(super) fn verify(&self, root: &Path) -> io::Result<PathBuf> {
        self.lease.fence(root)?;
        let name = path(root, &self.lease, self.index);
        let actual = fs::open(&name)?.metadata()?;
        if actual.len() != self.length {
            return Err(invalid("journal segment length changed"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let open = self
                .file
                .as_ref()
                .ok_or_else(|| invalid("missing segment"))?
                .metadata()?;
            // The sole permitted alias is the exact link registered by this
            // writer while holding its mutex. Recheck both paths on append.
            let valid_links = match &self.pin {
                Some(pin) => {
                    let linked = fs::open(pin)?.metadata()?;
                    actual.nlink() == 2
                        && (actual.dev(), actual.ino()) == (linked.dev(), linked.ino())
                }
                None => actual.nlink() == 1,
            };
            if (actual.dev(), actual.ino()) != (open.dev(), open.ino()) || !valid_links {
                return Err(invalid("journal segment replaced"));
            }
        }
        Ok(name)
    }

    pub(super) fn sync(&self, root: &Path) -> io::Result<()> {
        if self.frozen {
            return Err(io::Error::other("journal requires recovery"));
        }
        if let Some(file) = &self.file {
            file.sync_all()?;
        }
        self.verify(root).map(drop)
    }

    pub(super) fn append(&mut self, root: &Path, frame: Frame) -> io::Result<()> {
        if self.frozen {
            return Err(io::Error::other("journal requires recovery"));
        }
        if self.file.is_some() {
            self.verify(root)?;
        } else {
            self.lease.fence(root)?;
        }
        let mut cursor = self.cursor;
        let frame = cursor.append(frame).map_err(invalid)?;
        let next = xai_grok_session_kernel::chain::advance_in_band(
            self.tail.accepted_through_in_band_seq,
            frame.class(),
        )
        .ok_or_else(|| invalid("in-band sequence overflow"))?;
        if frame.prev_seg_end_crc32c().is_some() {
            self.index = self
                .index
                .checked_add(1)
                .ok_or_else(|| invalid("segment overflow"))?;
            self.file = None;
            self.pin = None;
            self.length = 0;
        }
        // From the first write until the final fence a failed operation may
        // have landed. No further operation can depend on an uncertain head.
        self.frozen = true;
        let new = self.file.is_none();
        let file = match &mut self.file {
            Some(file) => file,
            None => self
                .file
                .insert(fs::create_exclusive(&path(root, &self.lease, self.index))?),
        };
        file.write_all(frame.encode())?;
        file.sync_all()?;
        if new {
            fs::sync_dir(&root.join("journal"))?;
        }
        self.length += frame.encode().len() as u64;
        self.verify(root)?;
        self.tail.accepted_through_seq = frame.seq();
        self.tail.accepted_through_in_band_seq = next;
        self.tail.accepted_tail_crc32c = frame.crc32c();
        self.cursor = cursor;
        self.frozen = false;
        Ok(())
    }
}
