#![deny(clippy::indexing_slicing)]

mod sanitizer;

pub use sanitizer::{
    SECRET_SCRUB_SEAM_OVERLAP_BYTES, redact_json_string_values, redact_secrets,
    redact_secrets_head_tail, redact_url, redact_user_paths, walk_json_strings,
};
