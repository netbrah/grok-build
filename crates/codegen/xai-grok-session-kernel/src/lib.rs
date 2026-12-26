//! Pure transitions for the v2 session journal and provider replay.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Wire {
    Responses,
    Messages,
    Chat,
    GenerateContent,
    Interactions,
}

pub mod affinity;
pub mod chain;
pub mod compaction;
pub mod frame;
pub mod pairing;
pub mod step_fold;
