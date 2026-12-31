//! The background tasks that supervise the instances of a stack: the exit
//! watcher of each process, the wait of a restart and the health monitor.
//! The stack counts the live ones of each instance id, so a test can wait
//! until nothing more acts on an instance before it reads what the instance
//! became.

use config::runtime::Name;
use tokio::task::JoinHandle;

use crate::instance_counts::InstanceCounts;

/// The live background tasks of each instance id. Clones share the count.
#[derive(Clone, Debug, Default)]
pub struct InstanceTasks(InstanceCounts);

impl InstanceTasks {
    /// Spawns `task` as a background task of `instance_id`, which counts as
    /// live until it ends or is aborted.
    pub fn spawn<F>(&self, instance_id: &Name, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let live = self.0.begin(instance_id);
        tokio::spawn(async move {
            let _live = live;
            task.await
        })
    }

    /// How many background tasks of `instance_id` are live.
    pub fn live(&self, instance_id: &Name) -> usize {
        self.0.of(instance_id)
    }

    /// Waits until no background task of `instance_id` is live.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn ended(&self, instance_id: &Name) {
        self.0.none(instance_id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::InstanceTasks;
    use config::runtime::Name;

    fn id(name: &str) -> Name {
        Name::new(name).expect("a valid instance id")
    }

    #[tokio::test]
    async fn a_task_is_live_until_it_ends() {
        let tasks = InstanceTasks::default();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let task = tasks.spawn(&id("a"), async move {
            let _ = released.await;
        });
        assert_eq!(tasks.live(&id("a")), 1);
        assert_eq!(tasks.live(&id("b")), 0, "another instance has none");

        release.send(()).expect("the task waits");
        tasks.ended(&id("a")).await;
        assert_eq!(tasks.live(&id("a")), 0);
        task.await.expect("the task ended");
    }

    #[tokio::test]
    async fn the_tasks_of_an_instance_end_with_its_last_one() {
        let tasks = InstanceTasks::default();
        let (first_release, first_released) = tokio::sync::oneshot::channel::<()>();
        let (second_release, second_released) = tokio::sync::oneshot::channel::<()>();
        let first = tasks.spawn(&id("a"), async move {
            let _ = first_released.await;
        });
        let second = tasks.spawn(&id("a"), async move {
            let _ = second_released.await;
        });
        assert_eq!(tasks.live(&id("a")), 2);

        first_release.send(()).expect("the first task waits");
        first.await.expect("the first task ended");
        assert_eq!(tasks.live(&id("a")), 1);
        second_release.send(()).expect("the second task waits");
        tasks.ended(&id("a")).await;
        second.await.expect("the second task ended");
    }

    #[tokio::test]
    async fn an_aborted_task_is_not_live() {
        let tasks = InstanceTasks::default();
        let task = tasks.spawn(&id("a"), std::future::pending::<()>());
        task.abort();
        tasks.ended(&id("a")).await;
        assert!(task.await.expect_err("aborted").is_cancelled());
    }
}
