//! Converted web text uses the session spill store. A shared cache may only
//! retain complete inline content.

const WEB_FETCH_CONTEXT_PERCENT: f64 = 0.03;

pub(super) fn inline_budget(context_window_tokens: u64, max_markdown_length: usize) -> usize {
    let context_budget = (crate::util::truncate::estimate_chars(context_window_tokens) as f64
        * WEB_FETCH_CONTEXT_PERCENT) as usize;
    context_budget.min(max_markdown_length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::spill::SpillContext;
    use crate::util::spill::tests::{REFERENCE, Store};
    use std::sync::Arc;

    #[tokio::test]
    async fn web_spill_respects_context_and_output_caps_and_scrubs_before_slicing() {
        let scope = SpillContext::new(Arc::new(Store::default()));
        let content = format!(
            "{} Bearer {} {}",
            "a".repeat(320),
            "b".repeat(42),
            "文".repeat(2_000)
        );
        for limit in [inline_budget(8_000, 10_000), inline_budget(1_000_000, 600)] {
            assert!(limit <= 1_000);
            let preview = scope.render(&content, limit).await;
            assert!(preview.len() <= limit);
            assert!(preview.contains(REFERENCE));
            let full = scope.read(REFERENCE).await.unwrap();
            assert!(!full.contains(&"b".repeat(20)));
            assert!(full.ends_with(&"文".repeat(2_000)));
        }
        let unavailable = SpillContext::default().render(&content, 512).await;
        assert!(unavailable.len() <= 512);
        assert!(!unavailable.contains("<persisted-output"));
    }
}
