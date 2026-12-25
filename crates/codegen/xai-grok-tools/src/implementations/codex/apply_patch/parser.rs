//! Re-export the parser used for incoming freeform and function calls.
pub use xai_grok_sampling_types::patch_parser::{
    Hunk, ParsedPatch, UpdateFileChunk, V4A_GRAMMAR, parse_patch,
};
