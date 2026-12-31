//! Counts of what is under way for each instance id, which a task can wait
//! on.

use std::collections::BTreeMap;
use std::sync::Arc;

use config::runtime::Name;
use tokio::sync::watch;

/// How many [`InstanceCount`]s of each instance id are alive. Clones share
/// the counts.
#[derive(Clone, Debug)]
pub(crate) struct InstanceCounts {
    counts: Arc<watch::Sender<BTreeMap<Name, usize>>>,
}

impl Default for InstanceCounts {
    fn default() -> Self {
        Self {
            counts: Arc::new(watch::Sender::new(BTreeMap::new())),
        }
    }
}

impl InstanceCounts {
    /// Counts one more for `instance_id` until the returned guard is dropped.
    pub(crate) fn begin(&self, instance_id: &Name) -> InstanceCount {
        self.counts
            .send_modify(|counts| *counts.entry(instance_id.clone()).or_default() += 1);
        InstanceCount {
            counts: self.clone(),
            instance_id: instance_id.clone(),
        }
    }

    pub(crate) fn of(&self, instance_id: &Name) -> usize {
        self.counts.borrow().get(instance_id).copied().unwrap_or(0)
    }

    /// Waits until the count of `instance_id` is zero.
    pub(crate) async fn none(&self, instance_id: &Name) {
        let mut counts = self.counts.subscribe();
        let _ = counts
            .wait_for(|counts| !counts.contains_key(instance_id))
            .await;
    }
}

/// One in the count of an instance id, from [`InstanceCounts::begin`] until
/// its drop.
#[derive(Debug)]
pub(crate) struct InstanceCount {
    counts: InstanceCounts,
    instance_id: Name,
}

impl InstanceCount {
    pub(crate) fn instance_id(&self) -> &Name {
        &self.instance_id
    }
}

impl Drop for InstanceCount {
    fn drop(&mut self) {
        self.counts.counts.send_modify(|counts| {
            if let Some(count) = counts.get_mut(&self.instance_id) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(&self.instance_id);
                }
            }
        });
    }
}
