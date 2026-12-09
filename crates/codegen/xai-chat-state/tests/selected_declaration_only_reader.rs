use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use xai_chat_state::persistence::native::{NativeCheckpoint, NativeCompoundProofInput, digest};
use xai_grok_sampling_types::ConversationItem;
use xai_grok_sampling_types::conversation::native_search_history::*;

fn normalized(checkpoint: &NativeCheckpoint) -> Value {
    let (links, accounting) = match &checkpoint.identity {
        NativeIdentityExtension::Revision1Unknown => (json!(null), json!(null)),
        NativeIdentityExtension::Revision2 {
            eligible_member_links,
            eligible_member_accounting,
        } => (
            json!(eligible_member_links),
            json!(eligible_member_accounting),
        ),
    };
    let messages = match &checkpoint.messages_metadata {
        NativeMessagesMetadataState::LegacyUnrecorded => json!(null),
        NativeMessagesMetadataState::Revision3 {
            messages_response_metadata,
        } => json!(messages_response_metadata),
    };
    json!({"record":checkpoint.record,"source":checkpoint.source,"active":checkpoint.active,
        "ledger":checkpoint.ledger,"eligible_links":links,"eligible_accounting":accounting,"messages_metadata":messages})
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

struct Bundle {
    directory: PathBuf,
    hashes: BTreeMap<String, String>,
}

impl Bundle {
    fn open(directory: PathBuf) -> Self {
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(directory.join("case.json")).unwrap()).unwrap();
        let hashes: BTreeMap<String, String> =
            serde_json::from_value(manifest["files"].clone()).unwrap();
        assert!(!hashes.is_empty());
        let bundle = Self { directory, hashes };
        for name in bundle.hashes.keys() {
            assert!(
                relative(Path::new(name)),
                "fixture manifest path must be relative"
            );
            bundle.read(name);
        }
        bundle
    }

    fn read(&self, name: &str) -> Vec<u8> {
        assert!(relative(Path::new(name)), "fixture path must be relative");
        let bytes = std::fs::read(self.directory.join(name)).expect("fixture file is present");
        let expected = self
            .hashes
            .get(name)
            .expect("fixture file has a manifest hash");
        assert!(digest(&bytes) == *expected, "fixture hash mismatch");
        bytes
    }

    fn decode(&self) -> NativeCheckpoint {
        let load = |reference: &NativeBlobRef| {
            if !reference
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
                || reference.digest.len() != 64
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            Ok(self.read(&format!("blobs/{}", reference.digest)))
        };
        let bytes = self.read("checkpoint.json");
        if self.hashes.contains_key("compound/commit.json") {
            let proof = NativeCompoundProofInput {
                commit: serde_json::from_slice(&self.read("compound/commit.json")).unwrap(),
                authority_bytes: self.read("compound/authority.bytes").into(),
                metadata_bytes: self.read("compound/metadata.bytes").into(),
                image_bytes: self.read("compound/image.jsonl").into(),
            };
            NativeCheckpoint::decode_with_compound_proof(bytes, proof, load)
                .expect("compound fixture validates")
        } else {
            NativeCheckpoint::decode(bytes, load).expect("fixture validates")
        }
    }
}

#[test]
fn reads_checkpoint_bundle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let path = std::env::var("SELECTED_COMPAT_FIXTURE").unwrap_or_else(|_| {
        "crates/codegen/xai-chat-state/tests/fixtures/selected-declaration-only/v3".into()
    });
    assert!(
        relative(Path::new(&path)),
        "fixture selection must stay inside the checkout"
    );
    let bundle = Bundle::open(root.join(path));
    let checkpoint = bundle.decode();
    checkpoint.validate().expect("decoded fixture validates");
    let history_bytes = bundle.read("history.json");
    let history: Vec<ConversationItem> = serde_json::from_slice(&history_bytes).unwrap();
    checkpoint
        .matches_history(&history)
        .expect("retained history matches checkpoint views");
    assert!(
        serde_json::to_vec(&history).unwrap() == history_bytes,
        "retained history bytes mismatch"
    );
    let expected: Value = serde_json::from_slice(&bundle.read("expected.json")).unwrap();
    assert!(
        normalized(&checkpoint) == expected,
        "decoded structure mismatch"
    );
    for (reference, bytes) in &checkpoint.blobs {
        assert!(
            bundle.read(&format!("blobs/{reference}")) == bytes.as_ref(),
            "retained blob bytes mismatch"
        );
    }
}
