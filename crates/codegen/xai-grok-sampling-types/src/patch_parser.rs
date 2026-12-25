//! The V4A patch language shared by wire decoders, approval and execution.

use std::path::{Path, PathBuf};

/// Every update block contains an actual edit. A blank content line has a prefix.
/// Only the first block may omit its context marker.
pub const V4A_GRAMMAR: &str = r#"start: "*** Begin Patch" LF hunk+ "*** End Patch" LF?
hunk: add | delete | update
add: "*** Add File: " target LF added+
delete: "*** Delete File: " target LF
update: "*** Update File: " target LF move_to? context? changes (context changes)* eof?
move_to: "*** Move to: " target LF
context: "@@" LF | ("@@ " target LF)+
changes: same* edit (same | edit)*
same: " " text? LF
edit: added | "-" text? LF
added: "+" text? LF
eof: "*** End of File" LF
target: /[^\r\n\x00]*[^\s\x00][^\r\n\x00]*/
text: /[^\r\n\x00]+/
LF: "\n"
"#;

pub const JSON_PATCH_EXAMPLE: &str = r#"Pass one JSON object to `apply_patch` with the patch string in its only field.

```json
{"patch":"*** Begin Patch\n*** Add File: note.txt\n+ok\n*** End Patch"}
```"#;

pub const FREEFORM_PATCH_EXAMPLE: &str = r#"Pass the patch text directly to `apply_patch` without a shell command or JSON wrapper.

```text
*** Begin Patch
*** Add File: note.txt
+ok
*** End Patch
```"#;

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyPatchInput {
    /// The exact V4A patch text.
    pub patch: String,
}

// Serde's derived struct decoder also accepts positional arrays. The tool
// accepts an object only, and duplicate fields must survive until validation.
impl<'de> serde::Deserialize<'de> for ApplyPatchInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PatchObject;

        impl<'de> serde::de::Visitor<'de> for PatchObject {
            type Value = ApplyPatchInput;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object with a single patch string")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields {
                    patch: String,
                }

                let Fields { patch } = serde::Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(ApplyPatchInput { patch })
            }
        }

        deserializer.deserialize_map(PatchObject)
    }
}

#[derive(Debug, PartialEq, Clone, thiserror::Error)]
pub enum ParseError {
    #[error("Invalid patch: {0}")]
    InvalidPatchError(String),
    #[error("Invalid patch hunk on line {line_number}: {message}")]
    InvalidHunkError { message: String, line_number: usize },
}

#[derive(Debug, PartialEq, Clone)]
pub struct ParsedPatch {
    pub hunks: Vec<Hunk>,
    /// Original wire bytes, including the optional terminal LF.
    pub patch: String,
}

impl ParsedPatch {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.hunks.iter().flat_map(|hunk| {
            let (source, destination) = match hunk {
                Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => (path, None),
                Hunk::UpdateFile {
                    path, move_path, ..
                } => (path, move_path.as_deref()),
            };
            std::iter::once(source.as_path()).chain(destination)
        })
    }
}

#[derive(Debug, PartialEq, Clone)]
#[allow(clippy::enum_variant_names)]
pub enum Hunk {
    AddFile {
        path: PathBuf,
        contents: String,
    },
    DeleteFile {
        path: PathBuf,
    },
    UpdateFile {
        path: PathBuf,
        move_path: Option<PathBuf>,
        chunks: Vec<UpdateFileChunk>,
    },
}

#[derive(Debug, PartialEq, Clone, Default)]
pub struct UpdateFileChunk {
    /// Ordered jump markers before this replacement block.
    pub contexts: Vec<String>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// Preserve original context bytes even when matching normalizes whitespace.
    pub unchanged: Vec<(usize, usize)>,
    pub is_end_of_file: bool,
}

fn invalid(line_number: usize, message: &str) -> ParseError {
    ParseError::InvalidHunkError {
        line_number,
        message: message.to_owned(),
    }
}

fn target(raw: &str, line: usize) -> Result<PathBuf, ParseError> {
    if raw.trim().is_empty() {
        return Err(invalid(line, "Expected a nonempty path"));
    }
    Ok(PathBuf::from(raw))
}

type Lines<'a> = std::iter::Peekable<std::iter::Enumerate<std::str::Split<'a, char>>>;

fn update_chunk(lines: &mut Lines<'_>, first: bool) -> Result<UpdateFileChunk, ParseError> {
    let mut chunk = UpdateFileChunk::default();
    let Some(&(start, header)) = lines.peek() else {
        return Err(ParseError::InvalidPatchError("Incomplete update".into()));
    };
    if header == "@@" {
        lines.next();
    } else {
        while let Some(&(idx, line)) = lines.peek()
            && let Some(context) = line.strip_prefix("@@ ")
        {
            if context.trim().is_empty() {
                return Err(invalid(idx + 1, "Expected context text or a bare @@"));
            }
            chunk.contexts.push(context.to_owned());
            lines.next();
        }
        if !first && chunk.contexts.is_empty() {
            return Err(invalid(start + 1, "Expected @@ before another change"));
        }
    }
    let mut changed = false;
    while let Some(&(_, line)) = lines.peek() {
        if let Some(text) = line.strip_prefix(' ') {
            chunk
                .unchanged
                .push((chunk.old_lines.len(), chunk.new_lines.len()));
            chunk.old_lines.push(text.to_owned());
            chunk.new_lines.push(text.to_owned());
        } else if let Some(text) = line.strip_prefix('+') {
            chunk.new_lines.push(text.to_owned());
            changed = true;
        } else if let Some(text) = line.strip_prefix('-') {
            chunk.old_lines.push(text.to_owned());
            changed = true;
        } else {
            break;
        }
        lines.next();
    }
    if !changed {
        return Err(invalid(
            start + 1,
            "An update requires at least one + or - line",
        ));
    }
    chunk.is_end_of_file = lines
        .next_if(|(_, line)| *line == "*** End of File")
        .is_some();
    Ok(chunk)
}

/// Accept exactly the grammar sent to a freeform provider. Never trim, repair
/// or unwrap input, even when the caller received it in a JSON string.
pub fn parse_patch(patch: &str) -> Result<ParsedPatch, ParseError> {
    use ParseError::InvalidPatchError;
    if patch.contains(['\r', '\0']) {
        return Err(InvalidPatchError(
            "Use LF separators and omit NUL bytes".into(),
        ));
    }
    let text = patch.strip_suffix('\n').unwrap_or(patch);
    let mut lines = text.split('\n').enumerate().peekable();
    if lines.next() != Some((0, "*** Begin Patch")) {
        return Err(InvalidPatchError(
            "Expected *** Begin Patch on the first line".into(),
        ));
    }
    let mut hunks = Vec::new();
    while let Some((idx, header)) = lines.next() {
        let line_number = idx + 1;
        if header == "*** End Patch" {
            if lines.next().is_some() {
                return Err(invalid(
                    line_number + 1,
                    "Unexpected text after *** End Patch",
                ));
            }
            if hunks.is_empty() {
                return Err(InvalidPatchError(
                    "Expected at least one file operation".into(),
                ));
            }
            return Ok(ParsedPatch {
                patch: patch.to_owned(),
                hunks,
            });
        }
        let hunk = if let Some(path) = header.strip_prefix("*** Add File: ") {
            let path = target(path, line_number)?;
            let mut contents = String::new();
            while let Some(&(_, line)) = lines.peek()
                && let Some(text) = line.strip_prefix('+')
            {
                contents.push_str(text);
                contents.push('\n');
                lines.next();
            }
            if contents.is_empty() {
                return Err(invalid(
                    line_number,
                    "An addition requires at least one + line",
                ));
            }
            Hunk::AddFile { path, contents }
        } else if let Some(path) = header.strip_prefix("*** Delete File: ") {
            Hunk::DeleteFile {
                path: target(path, line_number)?,
            }
        } else if let Some(path) = header.strip_prefix("*** Update File: ") {
            let path = target(path, line_number)?;
            let move_path = if let Some(&(idx, line)) = lines.peek()
                && let Some(dest) = line.strip_prefix("*** Move to: ")
            {
                lines.next();
                Some(target(dest, idx + 1)?)
            } else {
                None
            };
            let mut chunks = Vec::new();
            loop {
                let chunk = update_chunk(&mut lines, chunks.is_empty())?;
                let at_end = chunk.is_end_of_file;
                chunks.push(chunk);
                if at_end || !lines.peek().is_some_and(|(_, line)| line.starts_with("@@")) {
                    break;
                }
            }
            Hunk::UpdateFile {
                path,
                move_path,
                chunks,
            }
        } else {
            return Err(invalid(
                line_number,
                "Expected Add File, Delete File, Update File or End Patch",
            ));
        };
        hunks.push(hunk);
    }
    Err(InvalidPatchError(
        "Expected *** End Patch on the last line".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_patch_rejects_wrappers_and_missing_or_malformed_operations() {
        let body = "*** Begin Patch\n*** Delete File: a\n*** End Patch";
        for bad in [
            format!("<<'EOF'\n{body}\nEOF"),
            format!("apply_patch {body}"),
            format!(" {body}"),
            format!("{body} "),
            format!("{body}\n\n"),
            format!("{body}\nextra"),
            body.replace('\n', "\r\n"),
            body.replace("a\n", "a\0\n"),
            "*** Begin Patch\n*** End Patch".into(),
        ] {
            assert!(parse_patch(&bad).is_err(), "{bad:?}");
        }
        for op in [
            "*** Delete File: ",
            "*** Add File:  \n+x",
            "*** Add File: x",
            "*** Add File: f\n+x\n",
            "*** Update File: a",
            "*** Update File: \n+x",
            "*** Update File: a\n*** Move to: \n+x",
            "*** Update File: a\n@@",
            "*** Update File: a\n@@ \n+x",
            "*** Update File: a\n@@\n same",
            "*** Update File: a\n@@\n@@\n+x",
            "*** Update File: a\n@@\n\n+x",
            "*** Update File: a\n+x\n\n-y",
            "*** Update File: a\n+x\n*** End of File\n@@\n+x",
            "*** Update File: a\n*** End of File",
            " *** Delete File: x",
            "*** Update File: a\n+x\n*** Move to: b",
            "*** Move to: b",
        ] {
            let patch = format!("*** Begin Patch\n{op}\n*** End Patch");
            assert!(parse_patch(&patch).is_err(), "{op:?}");
        }
    }

    #[test]
    fn strict_patch_retains_input_order_context_and_significant_spaces() {
        let text = "*** Begin Patch\n*** Add File: file name \n+ a  \n+\n*** Update File: src\n*** Move to: dst\n@@ class A\n@@   def b\n foo \n-old\n+new\n@@\n+\n*** End of File\n*** Delete File: z\n*** End Patch\n";
        let parsed = parse_patch(text).unwrap();
        assert_eq!(parsed.patch, text);
        assert_eq!(
            parsed.paths().collect::<Vec<_>>(),
            ["file name ", "src", "dst", "z"].map(Path::new)
        );
        let [
            Hunk::AddFile { contents, .. },
            Hunk::UpdateFile { chunks, .. },
            Hunk::DeleteFile { .. },
        ] = &parsed.hunks[..]
        else {
            panic!("expected three ordered operations")
        };
        assert_eq!(contents, " a  \n\n");
        let [first, last] = &chunks[..] else {
            panic!("expected two chunks")
        };
        assert_eq!(first.contexts, ["class A", "  def b"]);
        assert_eq!(first.old_lines, ["foo ", "old"]);
        assert_eq!(first.new_lines, ["foo ", "new"]);
        assert!(!first.is_end_of_file);
        assert!(last.is_end_of_file);
        assert_eq!(last.new_lines, [""]);
    }

    #[test]
    fn patch_json_is_a_single_string_field() {
        for invalid in [
            r#"["*** Begin Patch\n*** Delete File: a\n*** End Patch"]"#,
            r#""*** Begin Patch\n*** Delete File: a\n*** End Patch""#,
            r#"{}"#,
            r#"{"patch":null}"#,
            r#"{"command":["apply_patch","text"]}"#,
            r#"{"patch":"a","other":0}"#,
            r#"{"patch":"a","patch":"b"}"#,
            r#"{"patch":["text"]}"#,
        ] {
            assert!(serde_json::from_str::<ApplyPatchInput>(invalid).is_err());
        }
        let raw = "*** Begin Patch\n*** Update File: a\n-old\n+new\n*** End Patch";
        assert!(serde_json::from_value::<ApplyPatchInput>(serde_json::json!([raw])).is_err());
        let input: ApplyPatchInput =
            serde_json::from_value(serde_json::json!({"patch":raw})).unwrap();
        assert_eq!(parse_patch(&input.patch).unwrap().patch, raw);
    }
}
