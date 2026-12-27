use std::io;

#[cfg(test)]
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use xai_chat_state::{ChatPersistence, StrictAppendAck, StrictAppendError};
use xai_grok_sampling_types::ConversationItem;

use super::persistence::{PersistenceMsg, store_actor::LocalIoPort};

enum Sink {
    Local(LocalIoPort),
    #[cfg(test)]
    Standalone(mpsc::UnboundedSender<PersistenceMsg>),
}

impl Sink {
    fn send(&self, message: PersistenceMsg) -> Result<(), ()> {
        match self {
            Self::Local(port) => port.send(message).map_err(|_| ()),
            #[cfg(test)]
            Self::Standalone(tx) => tx.send(message).map_err(|_| ()),
        }
    }
}

pub(crate) struct ChannelChatPersistence {
    tx: Sink,
}

impl ChannelChatPersistence {
    pub(crate) fn local(port: LocalIoPort) -> Self {
        Self {
            tx: Sink::Local(port),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(tx: mpsc::UnboundedSender<PersistenceMsg>) -> Self {
        Self {
            tx: Sink::Standalone(tx),
        }
    }
}

impl ChatPersistence for ChannelChatPersistence {
    fn acked_history_rewrites(&self) -> bool {
        true
    }
    fn persist_history_rewrite_and_ack(
        &mut self,
        expected: xai_chat_state::CompactionSnapshot,
        items: Vec<ConversationItem>,
    ) -> oneshot::Receiver<io::Result<()>> {
        let (respond_to, receiver) = oneshot::channel();
        let _ = self.tx.send(PersistenceMsg::PersistHistoryRewriteAndAck {
            expected,
            items,
            respond_to,
        });
        receiver
    }

    fn persist_compaction(
        &mut self,
        expected: xai_chat_state::CompactionSnapshot,
        commit: xai_chat_state::persistence::CompactionCommit,
    ) -> oneshot::Receiver<io::Result<()>> {
        let (respond_to, receiver) = oneshot::channel();
        let _ = self.tx.send(PersistenceMsg::PublishCompaction {
            expected,
            commit: Box::new(commit),
            respond_to,
        });
        receiver
    }

    fn persist_attempt_and_ack(
        &mut self,
        items: &[ConversationItem],
        fence: xai_chat_state::persistence::AttemptFence,
    ) -> oneshot::Receiver<io::Result<()>> {
        let (respond_to, receiver) = oneshot::channel();
        let _ = self.tx.send(PersistenceMsg::RecordToolIntent {
            fence,
            items: items.to_vec(),
            respond_to,
        });
        receiver
    }
    fn persist_message(&mut self, item: &ConversationItem) {
        let _ = self.tx.send(PersistenceMsg::Chat(item.clone()));
    }

    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> oneshot::Receiver<Result<StrictAppendAck, StrictAppendError>> {
        let (reply, receiver) = oneshot::channel();
        if self
            .tx
            .send(PersistenceMsg::AppendCwdSwitchAndAck {
                item: item.clone(),
                respond_to: reply,
            })
            .is_err()
        {
            let (reply, receiver) = oneshot::channel();
            let _ = reply.send(Err(StrictAppendError::Indeterminate(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "session persistence actor unavailable; retry by generation",
            ))));
            return receiver;
        }
        receiver
    }

    fn replace_history(&mut self, items: &[ConversationItem]) {
        let _ = self
            .tx
            .send(PersistenceMsg::ReplaceChatHistory(items.to_vec()));
    }

    fn flush(&mut self) {
        let _ = self.tx.send(PersistenceMsg::Flush);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn channel_persistence_sends_chat_messages() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut persistence = ChannelChatPersistence::new(tx);
        let item = ConversationItem::user("test");
        persistence.persist_message(&item);
        let msg = rx.recv().await.unwrap();
        assert!(matches!(msg, PersistenceMsg::Chat(_)));
    }

    #[tokio::test]
    async fn channel_persistence_sends_acknowledged_chat_append() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut persistence = ChannelChatPersistence::new(tx);
        let item = ConversationItem::working_directory_switch("moved", 1);
        let ack = persistence.persist_working_directory_switch_and_ack(&item);
        let msg = rx.recv().await.unwrap();
        let PersistenceMsg::AppendCwdSwitchAndAck {
            item: persisted,
            respond_to,
        } = msg
        else {
            panic!("expected acknowledged chat append");
        };
        assert_eq!(
            serde_json::to_vec(&persisted).unwrap(),
            serde_json::to_vec(&item).unwrap()
        );
        respond_to.send(Ok(StrictAppendAck::Appended)).unwrap();
        assert!(matches!(
            ack.await.unwrap().unwrap(),
            StrictAppendAck::Appended
        ));
    }

    #[tokio::test]
    async fn channel_persistence_sends_replace_history() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut persistence = ChannelChatPersistence::new(tx);
        persistence.replace_history(&[ConversationItem::system("compacted")]);
        let msg = rx.recv().await.unwrap();
        assert!(matches!(msg, PersistenceMsg::ReplaceChatHistory(_)));
    }

    #[tokio::test]
    async fn channel_persistence_acknowledges_the_whole_attempt() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut persistence = ChannelChatPersistence::new(tx);
        let mut ack =
            persistence.persist_attempt_and_ack(&[ConversationItem::assistant("answer")], None);
        let PersistenceMsg::RecordToolIntent {
            items, respond_to, ..
        } = rx.recv().await.unwrap()
        else {
            panic!("expected an attempt to be committed");
        };
        assert_eq!(items.len(), 1);
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        respond_to.send(Err(io::Error::other("disk full"))).unwrap();
        assert!(ack.await.unwrap().is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn missing_owner_cannot_acknowledge_an_attempt() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let mut persistence = ChannelChatPersistence::new(tx);
        assert!(
            persistence
                .persist_attempt_and_ack(&[ConversationItem::assistant("answer")], None)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn channel_persistence_sends_flush() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut persistence = ChannelChatPersistence::new(tx);
        persistence.flush();
        let msg = rx.recv().await.unwrap();
        assert!(matches!(msg, PersistenceMsg::Flush));
    }
}
