//! The ends of instances that are under way. An instance leaves its id when
//! its slot is removed, and what the instance held under that id (its
//! contract links, its offered endpoints, what other daemons know of it)
//! ends after that. The path that ends the instance holds an [`InstanceEnd`]
//! over both, and the process of a new instance under the id starts once no
//! end of that id is under way, so an end never takes what a later process
//! holds.

use config::runtime::Name;

use crate::instance_counts::{InstanceCount, InstanceCounts};

/// The ends under way in one stack. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct InstanceEnds(InstanceCounts);

impl InstanceEnds {
    /// Begins an end of `instance_id`, which is under way until the returned
    /// guard is dropped. The caller begins it before the slot is marked
    /// exited or removed: a start that finds the id free then finds the end
    /// too.
    pub fn begin(&self, instance_id: &Name) -> InstanceEnd {
        InstanceEnd(self.0.begin(instance_id))
    }

    /// Whether an end of `instance_id` is under way.
    pub fn is_under_way(&self, instance_id: &Name) -> bool {
        self.0.of(instance_id) > 0
    }

    /// Waits until no end of `instance_id` is under way.
    pub(crate) async fn over(&self, instance_id: &Name) {
        self.0.none(instance_id).await;
    }
}

/// An end of an instance that is under way until the drop of this guard.
#[derive(Debug)]
#[must_use = "the end is over once this is dropped"]
pub struct InstanceEnd(InstanceCount);

impl InstanceEnd {
    pub fn instance_id(&self) -> &Name {
        self.0.instance_id()
    }
}

#[cfg(test)]
mod tests {
    use super::InstanceEnds;
    use config::runtime::Name;

    fn id(name: &str) -> Name {
        Name::new(name).expect("a valid instance id")
    }

    #[tokio::test]
    async fn an_id_is_free_once_its_last_end_is_over() {
        let ends = InstanceEnds::default();
        let of_the_exit = ends.begin(&id("a"));
        let of_the_stop = ends.begin(&id("a"));
        assert_eq!(of_the_exit.instance_id(), &id("a"));
        assert!(ends.is_under_way(&id("a")));
        assert!(!ends.is_under_way(&id("b")), "another id has none");
        ends.over(&id("b")).await;

        drop(of_the_stop);
        assert!(ends.is_under_way(&id("a")), "the exit's end goes on");
        let over = tokio::spawn({
            let ends = ends.clone();
            async move { ends.over(&id("a")).await }
        });
        drop(of_the_exit);
        over.await.expect("the wait ends with the last end");
        assert!(!ends.is_under_way(&id("a")));
    }
}
