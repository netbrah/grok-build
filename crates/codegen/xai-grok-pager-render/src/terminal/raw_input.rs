//! Byte-level access to the terminal's input for callers outside this crate that park crossterm's reader first.
//!
//! The same source and write path as the startup probes: [`RawTtyInput`] reads the descriptor crossterm reads key
//! events from, and [`write_until`] writes to the terminal on the TUI's own output path (the dup'd stderr) under the
//! stderr lock, so nothing is redirected. A caller owns every byte it reads and must hand back what it does not use.

use std::time::Instant;

/// The input crossterm reads, opened for raw byte reads.
pub struct RawTtyInput {
    #[cfg(unix)]
    input: super::probe::TtyInput,
}

impl RawTtyInput {
    /// `None` when there is no terminal to read (or on a platform without one).
    pub fn open() -> Option<Self> {
        #[cfg(unix)]
        {
            super::probe::tty_input_fd().map(|input| Self { input })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// The next byte, or `None` once `deadline` passes (or the read fails).
    pub fn read_byte_until(&mut self, deadline: Instant) -> Option<u8> {
        #[cfg(unix)]
        {
            use super::probe::{PollRead, poll_read_byte, remaining_millis_ceil};
            let fd = self.input.as_raw_fd();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match poll_read_byte(fd, remaining_millis_ceil(remaining)) {
                    PollRead::Byte(byte) => return Some(byte),
                    PollRead::Interrupted => continue,
                    PollRead::Timeout if Instant::now() < deadline => continue,
                    PollRead::Timeout | PollRead::Error => return None,
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = deadline;
            None
        }
    }
}

/// Write `bytes` to the terminal before `deadline`; `false` if it could not be written in full.
pub fn write_until(bytes: &[u8], deadline: Instant) -> bool {
    #[cfg(unix)]
    {
        super::probe::write_query_until(bytes, deadline)
    }
    #[cfg(not(unix))]
    {
        let _ = (bytes, deadline);
        false
    }
}
