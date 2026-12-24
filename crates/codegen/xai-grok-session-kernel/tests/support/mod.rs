use xai_grok_session_kernel::{
    Wire,
    affinity::{CanonicalBlock, NativeKind, ReplayAffinity},
};

pub fn route(wire: Wire, model: &str) -> ReplayAffinity {
    ReplayAffinity {
        provider_id: match wire {
            Wire::Messages => "Anthropic",
            Wire::GenerateContent | Wire::Interactions => "Google",
            Wire::Responses | Wire::Chat => "OpenAI",
        }
        .into(),
        wire,
        endpoint_origin: "direct".into(),
        wire_model_id: model.into(),
        account_scope: "team".into(),
        enc_affinity_pin: "pin".into(),
        responses_framing: "standard".into(),
        thinking_enabled: true,
        replay_affecting_betas: Default::default(),
    }
}

pub fn native(binding: &ReplayAffinity, hash: &str, kind: NativeKind) -> CanonicalBlock {
    CanonicalBlock::Native {
        text: format!("reason {hash}"),
        block_hash: hash.into(),
        binding: Box::new(binding.clone()),
        kind,
    }
}
