//! Keep the coordinator in the local task from creation through terminal settlement.
//! Its Drop implementation owns cancellation and waiter delivery, including an abort
//! before the executor ever polls the task. No independently spawned guard can outlive it.
use xai_grok_tools::implementations::grok_build::task::coordinator::{
    ChildRunner, SubagentCoordinator,
};

pub(super) struct AgentTreeTeardownGuard<R: ChildRunner>(SubagentCoordinator<R>);

impl<R: ChildRunner> AgentTreeTeardownGuard<R> {
    pub(super) fn arm(coordinator: SubagentCoordinator<R>) -> Self {
        Self(coordinator)
    }

    pub(super) async fn run(self) {
        self.0.run().await;
    }
}
