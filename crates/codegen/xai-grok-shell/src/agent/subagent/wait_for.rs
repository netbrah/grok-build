//! Tag the calls in one approved shell dispatch batch before any can launch. The
//! coordinator owns the workers and their waiters. Ending a batch seals membership
//! even when dispatch is interrupted or an individual tool rejects its input.
use tokio::sync::mpsc;
use xai_grok_tools::implementations::grok_build::task::types::SubagentEvent;

pub(crate) struct SpawnBatch {
    tx: mpsc::UnboundedSender<SubagentEvent>,
    batch: uuid::Uuid,
}

impl SpawnBatch {
    pub(crate) fn begin(
        tx: Option<mpsc::UnboundedSender<SubagentEvent>>,
        parent: &str,
        calls: Vec<String>,
    ) -> Option<Self> {
        if calls.is_empty() {
            return None;
        }
        let tx = tx?;
        let batch = uuid::Uuid::now_v7();
        tx.send(SubagentEvent::BeginSpawnBatch {
            parent_session_id: parent.to_owned(),
            batch,
            calls,
        })
        .ok()?;
        Some(Self { tx, batch })
    }
}

impl Drop for SpawnBatch {
    fn drop(&mut self) {
        let _ = self
            .tx
            .send(SubagentEvent::SealSpawnBatch { batch: self.batch });
    }
}
