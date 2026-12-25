//! Writeback push: async queue that flushes session updates to the backend.
//!
//! `RemoteSync` runs a background task that buffers ACP notifications and flushes them to the backend via [`BackendClient::save_session_data()`].
//!
//! ## Backpressure
//!
//! When the buffer exceeds [`MAX_PENDING`], the task attempts an emergency flush.
//! If that also fails (network down), the oldest messages are dropped to prevent unbounded memory growth.
//!
//! ## Drop behavior
//!
//! When `RemoteSync` is dropped, the sender half of the channel closes and the background task exits.
//! **Pending buffered messages are lost.**
//! This is acceptable because the local JSONL files are the source of truth: writeback is best-effort.

use crate::remote::BackendClient;
use crate::session::export::{ExportedMessage, ExportedMetadata};
use agent_client_protocol as acp;
use tokio::sync::mpsc;
use xai_grok_telemetry::id::agent_id;

/// Max buffered notifications before triggering an emergency flush.
/// Sized to keep memory under ~50MB even with large notifications.
const MAX_PENDING: usize = 512;

/// How many oldest messages to drop when an emergency flush fails.
/// Dropping a batch (not one-by-one) avoids repeated failed flushes.
const DROP_BATCH_SIZE: usize = 64;

enum SyncMsg {
    CloseForMemory(tokio::sync::oneshot::Sender<()>),
    Queue(Box<acp::SessionNotification>),
    Flush,
    SetTitle {
        title: String,
        is_manual: bool,
    },
    /// Drop the cached title and manual flag so later flushes cannot re-advertise a pin the local summary no longer has.
    ClearTitle,
    SetModelId(String),
    SetAgentId(String),
    SetNativeFormLatch(crate::session::persistence::NativeFormLatch),
    /// Resident share (latch replace-safety R1): the backend replaces metadata on every write, so the share's
    /// upsert+save must carry this task's live metadata and run inside its FIFO, never a disk copy from outside.
    Share {
        messages: Vec<ExportedMessage>,
        respond_to: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Clone)]
pub struct RemoteSync {
    tx: mpsc::UnboundedSender<SyncMsg>,
}

impl RemoteSync {
    #[cfg(test)]
    pub(crate) fn test_identity_observer() -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (observed_tx, observed_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if let SyncMsg::SetAgentId(agent_id) = message {
                    let _ = observed_tx.send(agent_id);
                }
            }
        });
        (RemoteSync { tx }, observed_rx)
    }

    #[cfg(test)]
    pub(crate) fn test_observer() -> (Self, mpsc::UnboundedReceiver<acp::SessionNotification>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (observed_tx, observed_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if let SyncMsg::Queue(notification) = message {
                    let _ = observed_tx.send(*notification);
                }
            }
        });
        (Self { tx }, observed_rx)
    }

    /// Metadata is included on every flush to keep the backend session row current.
    pub(crate) fn new(
        session_id: String,
        metadata: ExportedMetadata,
        client: BackendClient,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(sync_task(session_id, metadata, client, None, rx));
        Self { tx }
    }

    /// Like [`RemoteSync::new`], for the sync of the persistence actor registered under `generation`
    /// (`session::persistence::register_legacy_sync`). Once a newer actor registers for the session, this sync's
    /// message flushes carry no metadata and no upsert (M1): the newer actor owns the session row.
    pub(crate) fn new_fenced(
        session_id: String,
        metadata: ExportedMetadata,
        client: BackendClient,
        generation: Option<u64>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(sync_task(session_id, metadata, client, generation, rx));
        Self { tx }
    }

    pub(crate) async fn close_for_memory(self) -> std::io::Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx.send(SyncMsg::CloseForMemory(tx))
            .map_err(|_| std::io::Error::other("writeback unavailable"))?;
        rx.await.map_err(std::io::Error::other)
    }

    pub fn queue(&self, notification: acp::SessionNotification) {
        let _ = self.tx.send(SyncMsg::Queue(Box::new(notification)));
    }

    pub fn flush(&self) {
        let _ = self.tx.send(SyncMsg::Flush);
    }

    pub fn set_title(&self, title: String) {
        let _ = self.tx.send(SyncMsg::SetTitle {
            title,
            is_manual: false,
        });
    }

    pub fn set_manual_title(&self, title: String) {
        let _ = self.tx.send(SyncMsg::SetTitle {
            title,
            is_manual: true,
        });
    }

    pub fn clear_title(&self) {
        let _ = self.tx.send(SyncMsg::ClearTitle);
    }

    pub(crate) fn set_model_id(&self, model_id: String) {
        let _ = self.tx.send(SyncMsg::SetModelId(model_id));
    }

    pub(crate) fn set_agent_id(&self, agent_id: String) {
        let _ = self.tx.send(SyncMsg::SetAgentId(agent_id));
    }

    pub(crate) fn set_native_form_latch(
        &self,
        latch: crate::session::persistence::NativeFormLatch,
    ) {
        let _ = self.tx.send(SyncMsg::SetNativeFormLatch(latch));
    }
}

impl RemoteSync {
    /// Shares through this task (see [`SyncMsg::Share`]); resolves after the upsert+save, `Err` if the task is gone.
    pub(crate) fn share(
        &self,
        messages: Vec<ExportedMessage>,
        respond_to: tokio::sync::oneshot::Sender<Result<(), String>>,
    ) {
        if let Err(mpsc::error::SendError(SyncMsg::Share { respond_to, .. })) =
            self.tx.send(SyncMsg::Share { messages, respond_to })
        {
            let _ = respond_to.send(Err("writeback sync task has stopped".to_owned()));
        }
    }
}

fn apply_native_form_latch(
    metadata: &mut ExportedMetadata,
    latch: crate::session::persistence::NativeFormLatch,
) {
    metadata.native_form_latch = Some(latch);
    metadata.native_form_latch_raw = None;
    metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
}

/// Posts the pending messages. `metadata: None` is the superseded flush (M1): the request omits the `metadata`
/// key entirely (never `null`), so the backend keeps the stored value, and the session-row upsert is skipped.
async fn do_flush(
    client: &BackendClient,
    session_id: &str,
    metadata: Option<&ExportedMetadata>,
    pending: &mut Vec<acp::SessionNotification>,
) -> bool {
    if pending.is_empty() {
        return true;
    }

    let messages: Vec<ExportedMessage> = pending
        .iter()
        .map(ExportedMessage::from_notification)
        .collect();

    match client
        .save_session_data(session_id, &messages, metadata)
        .await
    {
        Ok(()) => {
            tracing::debug!(count = pending.len(), "Writeback: synced");
            pending.clear();

            // Link session to agent so the relay can route requests to it.
            if let Some(metadata) = metadata
                && let Err(e) = client
                    .upsert_session(session_id, metadata, &agent_id())
                    .await
            {
                tracing::warn!(error = %e, "Writeback: failed to upsert session");
            }

            true
        }
        Err(crate::remote::client::BackendError::SessionDeleted { .. }) => {
            // R-pr80-fence: a deleted session is never written again, so its pending events are dropped, not retried.
            pending.clear();
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, pending = pending.len(), "Writeback: flush failed");
            false
        }
    }
}

/// A superseded task's explicit title change: PUT the row title with no `metadata` key (`metadata_body: None`).
async fn upsert_title_only(client: &BackendClient, session_id: &str, metadata: &ExportedMetadata) {
    if let Err(e) = client
        .upsert_session_value(session_id, metadata, None, &agent_id())
        .await
    {
        tracing::warn!(error = %e, "Writeback: failed to upsert superseded session title");
    }
}

/// Re-posts the live metadata once a late fork registration has finished. A failure only warns (documented residual).
/// `metadata: None` is a superseded task (M1): nothing is re-upserted, since the newer actor's own sync task does
/// its own barrier wait and re-upsert.
async fn reupsert_after_late_registration(
    client: &BackendClient,
    session_id: &str,
    metadata: Option<&ExportedMetadata>,
) {
    let Some(metadata) = metadata else {
        return;
    };
    if let Err(e) = client.upsert_session(session_id, metadata, &agent_id()).await {
        tracing::warn!(error = %e, "Writeback: failed to re-upsert after late fork registration");
    }
}

/// FIFO-close path: waits for the late fork registration, then re-upserts the live metadata. `superseded` is
/// evaluated after the wait, right before the upsert (S-m1-6): a newer actor can register during the wait.
async fn reupsert_when_registration_finishes(
    mut done: tokio::sync::watch::Receiver<bool>,
    client: &BackendClient,
    session_id: &str,
    metadata: &ExportedMetadata,
    superseded: impl Fn() -> bool,
) {
    // S3: bounded (fork_barrier::EXIT_WAIT) so a registration that never finishes cannot keep the task alive forever
    // This expiry is the LRS_res_forkRegTimeout shape: the live metadata is not re-upserted and the task exits
    match tokio::time::timeout(
        crate::remote::fork_barrier::EXIT_WAIT,
        crate::remote::fork_barrier::finished(&mut done),
    )
    .await
    {
        Ok(()) => {
            let live = (!superseded()).then_some(metadata);
            reupsert_after_late_registration(client, session_id, live).await;
        }
        Err(_) => tracing::warn!(
            session_id = %session_id,
            wait_secs = crate::remote::fork_barrier::EXIT_WAIT.as_secs(),
            "Writeback: fork registration still pending at exit; giving up without re-upsert (live latch may be replaced)"
        ),
    }
}

async fn sync_task(
    session_id: String,
    mut metadata: ExportedMetadata,
    client: BackendClient,
    fence: Option<u64>,
    mut rx: mpsc::UnboundedReceiver<SyncMsg>,
) {
    // M1: evaluated when a flush runs, so a flush queued before the reattach but run after it is fenced too.
    let superseded = || {
        fence.is_some_and(|generation| {
            crate::session::persistence::legacy_sync_superseded(&session_id, generation)
        })
    };
    let mut pending: Vec<acp::SessionNotification> = Vec::new();
    // A fork child writes only after its fork registration lands; if the bounded wait expires, the live metadata
    // is re-upserted once the late registration finishes (remote/fork_barrier.rs)
    let mut late_registration = match crate::remote::fork_barrier::wait(
        &session_id,
        crate::remote::fork_barrier::REGISTRATION_WAIT,
    )
    .await
    {
        crate::remote::fork_barrier::Wait::Clear => None,
        crate::remote::fork_barrier::Wait::Expired(done) => {
            tracing::warn!(
                session_id = %session_id,
                "Writeback: fork registration still pending; syncing now and re-upserting after it lands"
            );
            Some(done)
        }
    };

    loop {
        let next = match late_registration.as_mut() {
            Some(done) => tokio::select! {
                () = crate::remote::fork_barrier::finished(done) => None,
                msg = rx.recv() => Some(msg),
            },
            None => Some(rx.recv().await),
        };
        let Some(msg) = next else {
            late_registration = None;
            let live = (!superseded()).then_some(&metadata);
            reupsert_after_late_registration(&client, &session_id, live).await;
            continue;
        };
        let Some(msg) = msg else {
            // R-lrs-f1: the FIFO closed while the late fork registration PUT is still in flight. Stay alive until it
            // resolves and re-upsert, or the stale copy-time PUT can land last and drop the live latch.
            if let Some(done) = late_registration.take() {
                reupsert_when_registration_finishes(done, &client, &session_id, &metadata, &superseded).await;
            }
            break;
        };
        match msg {
            SyncMsg::CloseForMemory(ack) => {
                // Stop every clone, including the normal flush-on-exit path.
                rx.close();
                let _ = ack.send(());
                return;
            }
            SyncMsg::Queue(n) => {
                if pending.len() >= MAX_PENDING {
                    tracing::warn!(
                        pending = pending.len(),
                        "Writeback: buffer full, attempting emergency flush"
                    );

                    metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                    let live = (!superseded()).then_some(&metadata);
                    if !do_flush(&client, &session_id, live, &mut pending).await {
                        let dropped = pending.drain(0..DROP_BATCH_SIZE.min(pending.len())).count();
                        tracing::error!(
                            dropped = dropped,
                            "Writeback: emergency flush failed, dropping oldest messages"
                        );
                    }
                }
                pending.push(*n);
            }
            SyncMsg::Flush => {
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                let live = (!superseded()).then_some(&metadata);
                do_flush(&client, &session_id, live, &mut pending).await;
            }
            SyncMsg::SetTitle { title, is_manual } => {
                metadata.title = Some(title);
                metadata.title_is_manual = is_manual.then_some(true);
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                if superseded() {
                    // M1: the rename itself is the one session-row field this task may still own; send it without metadata.
                    upsert_title_only(&client, &session_id, &metadata).await;
                } else if let Err(e) = client
                    .save_session_data(&session_id, &[], Some(&metadata))
                    .await
                {
                    tracing::warn!(?e, "Writeback: failed to sync title to backend");
                } else if let Err(e) = client
                    .upsert_session(&session_id, &metadata, &agent_id())
                    .await
                {
                    // save_session_data does not write the session-row title (the backend upsert uses `title=None`)
                    // Without this upsert, `list` and `--resume` keep the pre-rename row until the next message flush
                    tracing::warn!(error = %e, "Writeback: failed to upsert session title");
                }
            }
            SyncMsg::ClearTitle => {
                // Empty string, not `None`: an omitted field leaves the backend's prior pin in place
                metadata.title = Some(String::new());
                metadata.title_is_manual = Some(false);
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                if superseded() {
                    upsert_title_only(&client, &session_id, &metadata).await;
                } else if let Err(e) = client
                    .save_session_data(&session_id, &[], Some(&metadata))
                    .await
                {
                    tracing::warn!(?e, "Writeback: failed to clear title on backend");
                } else if let Err(e) = client
                    .upsert_session(&session_id, &metadata, &agent_id())
                    .await
                {
                    // Same row-title gap as SetTitle: save_session_data does not clear the session-row pin (the backend upsert uses `title=None`)
                    tracing::warn!(error = %e, "Writeback: failed to upsert cleared session title");
                }
            }
            SyncMsg::SetModelId(id) => {
                metadata.model_id = Some(id);
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                if !superseded()
                    && let Err(e) = client
                    .save_session_data(&session_id, &[], Some(&metadata))
                    .await
                {
                    tracing::warn!(?e, "Writeback: failed to sync model_id to backend");
                }
            }
            SyncMsg::SetAgentId(id) => {
                metadata.agent_id = Some(id);
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                if !superseded()
                    && let Err(e) = client
                    .save_session_data(&session_id, &[], Some(&metadata))
                    .await
                {
                    tracing::warn!(?e, "Writeback: failed to sync agent_id to backend");
                }
            }
            SyncMsg::Share {
                messages,
                respond_to,
            } => {
                metadata.updated_at = Some(chrono::Utc::now().to_rfc3339());
                // M1: a superseded share still publishes (the user asked for it) but without metadata.
                let live = (!superseded()).then_some(&metadata);
                let result = match client
                    .upsert_session_value(
                        &session_id,
                        &metadata,
                        live.and_then(|m| serde_json::to_value(m).ok()),
                        &agent_id(),
                    )
                    .await
                {
                    Err(e) => Err(e.to_string()),
                    Ok(()) => match client
                        .save_session_data(&session_id, &messages, live)
                        .await
                    {
                        Ok(()) => Ok(()),
                        // Same as BackendClient::share_session: a 413 is fine, the data already went to GCS
                        Err(crate::remote::client::BackendError::RequestFailed {
                            status: 413, ..
                        }) => {
                            tracing::warn!(session_id = %session_id, "Writeback: share save returned 413");
                            Ok(())
                        }
                        Err(e) => Err(e.to_string()),
                    },
                };
                let _ = respond_to.send(result);
            }
            SyncMsg::SetNativeFormLatch(latch) => {
                apply_native_form_latch(&mut metadata, latch);
                if !superseded()
                    && let Err(e) = client
                    .save_session_data(&session_id, &[], Some(&metadata))
                    .await
                {
                    tracing::warn!(?e, "Writeback: failed to sync native_form_latch to backend");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::info::Info;
    use crate::session::persistence::{NativeFormLatch, Summary};

    fn test_summary(id: &str, latch: Option<NativeFormLatch>) -> Summary {
        let info = Info {
            id: acp::SessionId::new(id),
            cwd: "/tmp/sync-test".to_string(),
        };
        let mut summary = Summary::new(&info, acp::ModelId::new("test-model")).unwrap();
        summary.native_form_latch = latch;
        summary
    }

    /// S3: the exit-time wait for a late fork registration is bounded by the value derived in `fork_barrier::EXIT_WAIT`.
    #[test]
    fn s3_exit_wait_is_derived_from_the_client_constants() {
        assert_eq!(
            crate::remote::fork_barrier::EXIT_WAIT,
            std::time::Duration::from_secs(80),
            "(1 + AUTH_RETRY_MAX_RETRIES) x DEFAULT_TIMEOUT + CONNECT_TIMEOUT + slack"
        );
    }

    /// S3: a registration that never finishes must not keep a closing sync task alive forever. The paused clock
    /// auto-advances; the outer timeout is longer than `EXIT_WAIT`, so only a missing bound can trip it.
    #[tokio::test(start_paused = true)]
    async fn s3_exit_wait_expires_without_reupsert_when_registration_never_finishes() {
        // The registration future hangs before any HTTP timeout applies: the stand-in for a hung token refresh in
        // `auth_header_map().await` (client.rs send_with_auth), which runs before the per-request `.timeout(DEFAULT_TIMEOUT)`
        // is attached. The guard is only dropped when the task ends, so `finished` alone would wait forever.
        let held = crate::remote::fork_barrier::begin("sync-s3-never-finishes");
        let hung_registration = tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        let crate::remote::fork_barrier::Wait::Expired(done) = crate::remote::fork_barrier::wait(
            "sync-s3-never-finishes",
            std::time::Duration::from_millis(1),
        )
        .await
        else {
            panic!("the registration is held, so the wait must expire");
        };
        let client = BackendClient::new();
        let summary = test_summary("sync-s3-never-finishes", None);
        let metadata = ExportedMetadata::from_summary(&summary);
        let outer = crate::remote::fork_barrier::EXIT_WAIT + std::time::Duration::from_secs(60);
        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            outer,
            reupsert_when_registration_finishes(done, &client, "sync-s3-never-finishes", &metadata, &|| false),
        )
        .await;
        println!("LATCH_SAFETY_S3 elapsed={:?} bounded={}", start.elapsed(), result.is_ok());
        assert!(result.is_ok(), "the exit-time wait must be bounded by EXIT_WAIT");
        assert!(start.elapsed() <= crate::remote::fork_barrier::EXIT_WAIT + std::time::Duration::from_secs(1));
        hung_registration.abort();
    }

    /// N2: applying a live latch drops a carried raw latch, so the two never both serialize under `nativeFormLatch`.
    #[test]
    fn apply_native_form_latch_clears_the_raw_passthrough() {
        let summary = test_summary("sync-latch-raw-clear", None);
        let mut metadata = ExportedMetadata::from_summary(&summary);
        metadata.native_form_latch_raw = Some(serde_json::json!({ "unexpected": "shape" }));
        apply_native_form_latch(
            &mut metadata,
            NativeFormLatch {
                d2_sent_since_cut: true,
                thinking_cut_after_item: None,
            },
        );
        assert!(metadata.native_form_latch.is_some() && metadata.native_form_latch_raw.is_none());
        let text = serde_json::to_string(&metadata).unwrap();
        assert_eq!(text.matches("\"nativeFormLatch\"").count(), 1, "{text}");
    }

    #[test]
    fn set_native_form_latch_updates_and_clears_metadata() {
        let summary = test_summary("sync-latch-update", None);
        let mut metadata = ExportedMetadata::from_summary(&summary);
        metadata.updated_at = Some("2020-01-01T00:00:00Z".to_string());
        assert_eq!(metadata.native_form_latch, None);

        let latched = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(4),
        };
        apply_native_form_latch(&mut metadata, latched);
        assert_eq!(metadata.native_form_latch, Some(latched));
        assert_ne!(
            metadata.updated_at.as_deref(),
            Some("2020-01-01T00:00:00Z")
        );

        let cleared = NativeFormLatch {
            d2_sent_since_cut: false,
            thinking_cut_after_item: None,
        };
        apply_native_form_latch(&mut metadata, cleared);
        assert_eq!(metadata.native_form_latch, Some(cleared));
    }

    #[test]
    fn absent_or_existing_latch_preserved_across_unrelated_metadata_fields() {
        let absent_summary = test_summary("sync-latch-absent", None);
        let mut absent_meta = ExportedMetadata::from_summary(&absent_summary);
        assert_eq!(absent_meta.native_form_latch, None);
        absent_meta.model_id = Some("other-model".to_string());
        absent_meta.agent_id = Some("agent-1".to_string());
        assert_eq!(absent_meta.native_form_latch, None);
        let absent_json = serde_json::to_value(&absent_meta).unwrap();
        assert!(absent_json.get("nativeFormLatch").is_none());

        let existing = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(2),
        };
        let existing_summary = test_summary("sync-latch-existing", Some(existing));
        let mut existing_meta = ExportedMetadata::from_summary(&existing_summary);
        existing_meta.model_id = Some("other-model".to_string());
        existing_meta.agent_id = Some("agent-2".to_string());
        assert_eq!(existing_meta.native_form_latch, Some(existing));
        let existing_json = serde_json::to_value(&existing_meta).unwrap();
        assert_eq!(
            existing_json.get("nativeFormLatch"),
            Some(&serde_json::json!({
                "d2_sent_since_cut": true,
                "thinking_cut_after_item": 2,
            }))
        );
    }

    #[test]
    fn set_native_form_latch_enqueues_without_panic_when_task_stopped() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let sync = RemoteSync { tx };
        sync.set_native_form_latch(NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(1),
        });
    }
}
