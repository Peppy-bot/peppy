//! The wire publishers of one topic whose messages name their recipient.

use crate::error::Result;

/// One declared wire publisher per recipient that the slot of the topic holds,
/// each declared at the first publish to its recipient.
#[derive(Debug)]
pub(super) struct RecipientPublishers<R, P> {
    declared: tokio::sync::Mutex<Vec<(R, P)>>,
}

impl<R, P> Default for RecipientPublishers<R, P> {
    fn default() -> Self {
        Self {
            declared: tokio::sync::Mutex::default(),
        }
    }
}

impl<R: Clone + PartialEq, P: Clone> RecipientPublishers<R, P> {
    /// The publisher for the recipient that `pick` chooses. `pick` reads the
    /// slot once: it removes the publishers of the recipients that the slot
    /// holds no more, and answers one that it holds. `None` when it chooses no
    /// recipient.
    pub(super) async fn publisher_for<F>(
        &self,
        pick: impl FnOnce(&mut Vec<(R, P)>) -> Option<R>,
        declare: impl FnOnce(R) -> F,
    ) -> Result<Option<P>>
    where
        F: Future<Output = Result<P>>,
    {
        let mut declared = self.declared.lock().await;
        let Some(recipient) = pick(&mut declared) else {
            return Ok(None);
        };
        if let Some((_, publisher)) = declared.iter().find(|(known, _)| *known == recipient) {
            return Ok(Some(publisher.clone()));
        }
        let publisher = declare(recipient.clone()).await?;
        declared.push((recipient, publisher.clone()));
        Ok(Some(publisher))
    }
}
