use xai_grok_sampler::{SamplingClient, client::PrefixComparison};
use xai_grok_session_kernel::compaction::PrefixCache;

pub(super) fn warm_client(client: SamplingClient, prefix_binding: u64) -> SamplingClient {
    client.with_prefix_reuse(prefix_binding, eligible)
}

fn eligible(bytes: PrefixComparison<'_>) -> bool {
    let cached = PrefixCache {
        prefix: bytes.cached,
        tools: bytes.cached_tools,
        ttl_seconds: bytes.remaining.as_secs() + u64::from(bytes.remaining.subsec_nanos() != 0),
        vertex: bytes.vertex,
    };
    cached.reusable(bytes.candidate, bytes.tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_reuse_checks_the_entire_body_tools_and_strict_ttl() {
        let candidate = |seconds, vertex, prefix: &'static [u8], tools: &'static [u8]| {
            eligible(PrefixComparison {
                cached: b"start middle end",
                candidate: prefix,
                cached_tools: b"[A,B]",
                tools,
                remaining: std::time::Duration::from_secs(seconds),
                vertex,
            })
        };
        assert!(candidate(61, false, b"start middle end", b"[A,B]"));
        assert!(!candidate(60, false, b"start middle end", b"[A,B]"));
        assert!(!candidate(61, true, b"start middle end", b"[A,B]"));
        assert!(!candidate(61, false, b"start shaken end", b"[A,B]"));
        assert!(!candidate(61, false, b"start middle end", b"[B,A]"));
    }
}
