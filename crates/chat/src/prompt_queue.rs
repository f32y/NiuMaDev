use std::collections::VecDeque;

use nmd_protocol::chat::{BlobRef, FileReference, QueuePauseReason, QueuedPromptItem};

use crate::error::ChatError;

pub const MAX_QUEUED_PROMPTS: usize = 64;

/// Bounded FIFO prompt queue supporting pause/resume, editing, removal, and reordering.
#[derive(Clone, Debug, Default)]
pub struct PromptQueue {
    items: VecDeque<QueuedPromptItem>,
    paused_reason: Option<QueuePauseReason>,
}

impl PromptQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn paused_reason(&self) -> Option<QueuePauseReason> {
        self.paused_reason
    }

    pub fn snapshot(&self) -> Vec<QueuedPromptItem> {
        self.items.iter().cloned().collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn enqueue(
        &mut self,
        id: String,
        text: String,
        attachments: Vec<BlobRef>,
        references: Option<Vec<FileReference>>,
        created_at_ms: u64,
    ) -> Result<QueuedPromptItem, ChatError> {
        let item = QueuedPromptItem {
            id,
            text,
            async_question_message_id: None,
            async_question_replies: None,
            attachments,
            references,
            created_at_ms,
            editing: None,
        };
        self.enqueue_item(item.clone())?;

        Ok(item)
    }

    pub(crate) fn enqueue_item(&mut self, item: QueuedPromptItem) -> Result<(), ChatError> {
        if self.items.len() >= MAX_QUEUED_PROMPTS {
            return Err(ChatError::busy(format!(
                "Prompt queue limit ({MAX_QUEUED_PROMPTS}) reached"
            )));
        }

        self.items.push_back(item);

        Ok(())
    }

    pub(crate) fn contains_reply(&self, message_id: &str) -> bool {
        self.items
            .iter()
            .any(|item| item.async_question_message_id.as_deref() == Some(message_id))
    }

    pub(crate) fn async_question_message_ids(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .filter_map(|item| item.async_question_message_id.as_deref())
    }

    pub fn pop_next(&mut self) -> Option<QueuedPromptItem> {
        if self.paused_reason.is_some() {
            return None;
        }
        if self
            .items
            .front()
            .is_some_and(|item| item.editing == Some(true))
        {
            return None;
        }

        self.items.pop_front()
    }

    pub fn is_editing(&self, id: &str) -> bool {
        self.items
            .iter()
            .any(|item| item.id == id && item.editing == Some(true))
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        if self.items.is_empty() {
            self.paused_reason = None;
        }
        self.items.len() != before
    }

    pub fn take(&mut self, id: &str) -> Option<QueuedPromptItem> {
        let pos = self
            .items
            .iter()
            .position(|item| item.id == id && item.editing != Some(true))?;
        let item = self.items.remove(pos)?;

        if self.items.is_empty() {
            self.paused_reason = None;
        }

        Some(item)
    }

    pub fn push_front(&mut self, item: QueuedPromptItem) {
        self.items.push_front(item);
    }

    pub fn update_item(
        &mut self,
        id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Option<Vec<FileReference>>,
    ) -> bool {
        for item in &mut self.items {
            if item.id == id {
                if item.text != text
                    || item.attachments != attachments
                    || item.references != references
                {
                    item.async_question_message_id = None;
                    item.async_question_replies = None;
                }

                item.text = text;
                item.attachments = attachments;
                item.references = references;
                item.editing = Some(false);

                return true;
            }
        }

        false
    }

    pub fn move_item(&mut self, id: &str, delta: isize) -> bool {
        if delta == 0 {
            return false;
        }
        let Some(from) = self.items.iter().position(|item| item.id == id) else {
            return false;
        };

        let target = from as isize + delta;

        if target < 0 || target as usize >= self.items.len() {
            return false;
        }

        let to = target as usize;

        if from == to {
            return false;
        }
        let Some(item) = self.items.remove(from) else {
            return false;
        };

        self.items.insert(to, item);

        true
    }

    pub fn set_editing(&mut self, id: &str, editing: bool) -> bool {
        for item in &mut self.items {
            if item.id == id {
                item.editing = Some(editing);
                return true;
            }
        }

        false
    }

    pub fn pause(&mut self, reason: QueuePauseReason) {
        if !self.items.is_empty() {
            self.paused_reason = Some(reason);
        }
    }

    pub fn resume(&mut self) {
        self.paused_reason = None;
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.paused_reason = None;
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::BlobId;
    use nmd_protocol::chat::{BlobRef, FileReference, FileReferenceType, QueuePauseReason};

    use super::{MAX_QUEUED_PROMPTS, PromptQueue};

    #[test]
    fn prompt_queue_take_move_update_and_clear_pause_on_last_remove() {
        let mut queue = PromptQueue::new();
        queue
            .enqueue("a".to_string(), "first".to_string(), Vec::new(), None, 1)
            .expect("enqueue a");
        queue
            .enqueue("b".to_string(), "second".to_string(), Vec::new(), None, 2)
            .expect("enqueue b");
        queue
            .enqueue("c".to_string(), "third".to_string(), Vec::new(), None, 3)
            .expect("enqueue c");

        assert!(!queue.move_item("a", -1));
        assert!(!queue.move_item("c", 1));
        assert!(!queue.move_item("missing", -1));
        assert!(queue.move_item("c", -1));
        assert!(queue.move_item("c", -1));
        let ids: Vec<String> = queue.snapshot().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, vec!["c", "a", "b"]);

        assert!(queue.set_editing("c", true));
        assert!(queue.is_editing("c"));
        assert!(queue.pop_next().is_none());
        assert!(queue.take("c").is_none());

        let blob = BlobRef {
            blob_id: BlobId::from("blob-1"),
            media_type: "image/png".to_string(),
            byte_length: 12,
        };

        let refs = vec![FileReference {
            relative_path: "src/main.rs".to_string(),
            absolute_path: "/tmp/src/main.rs".to_string(),
            reference_type: FileReferenceType::File,
        }];

        assert!(queue.update_item(
            "c",
            "third edited".to_string(),
            vec![blob.clone()],
            Some(refs.clone()),
        ));
        assert!(!queue.is_editing("c"));
        let front = queue.snapshot().into_iter().next().expect("front item");
        assert_eq!(front.text, "third edited");
        assert_eq!(front.attachments, vec![blob]);
        assert_eq!(front.references, Some(refs));
        assert_eq!(front.editing, Some(false));

        queue.pause(QueuePauseReason::Manual);
        assert_eq!(queue.paused_reason(), Some(QueuePauseReason::Manual));
        assert!(queue.pop_next().is_none());
        let taken = queue.take("a").expect("take a while paused");
        assert_eq!(taken.id, "a");
        queue.push_front(taken);
        assert_eq!(queue.snapshot()[0].id, "a");

        assert!(queue.remove("a"));
        assert!(queue.remove("c"));
        assert_eq!(queue.paused_reason(), Some(QueuePauseReason::Manual));

        assert!(queue.remove("b"));
        assert!(queue.is_empty());
        assert_eq!(queue.paused_reason(), None);
    }

    #[test]
    fn prompt_queue_enforces_max_capacity() {
        let mut queue = PromptQueue::new();

        for i in 0..MAX_QUEUED_PROMPTS {
            queue
                .enqueue(
                    format!("id-{i}"),
                    format!("prompt {i}"),
                    Vec::new(),
                    None,
                    i as u64,
                )
                .expect("enqueue within cap");
        }

        assert!(
            queue
                .enqueue(
                    "overflow".to_string(),
                    "extra".to_string(),
                    Vec::new(),
                    None,
                    999
                )
                .is_err(),
            "queue must reject items above MAX_QUEUED_PROMPTS"
        );
    }

    #[test]
    fn update_item_clears_structured_async_replies_only_when_content_changes() {
        use nmd_protocol::chat::{AsyncQuestionAnswer, QueuedPromptItem};

        let replies = vec![AsyncQuestionAnswer {
            source_message_id: "msg-deploy".to_string(),
            question_index: 0,
            question: "Deploy target?".to_string(),
            answer: "Staging".to_string(),
        }];

        let mut queue = PromptQueue::new();

        queue
            .enqueue_item(QueuedPromptItem {
                id: "q-1".to_string(),
                text: "Deploy target?\nStaging".to_string(),
                async_question_message_id: Some("msg-deploy".to_string()),
                async_question_replies: Some(replies.clone()),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1,
                editing: Some(true),
            })
            .expect("enqueue async reply");

        // Saving identical content keeps the structured reply binding intact.
        assert!(queue.update_item(
            "q-1",
            "Deploy target?\nStaging".to_string(),
            Vec::new(),
            None,
        ));

        let unchanged = &queue.snapshot()[0];
        assert_eq!(
            unchanged.async_question_message_id.as_deref(),
            Some("msg-deploy")
        );
        assert_eq!(unchanged.async_question_replies.as_ref(), Some(&replies));

        // Editing the text detaches both the message ID and structured answers.
        assert!(queue.update_item("q-1", "Cancel deployment".to_string(), Vec::new(), None));
        let edited = &queue.snapshot()[0];
        assert_eq!(edited.text, "Cancel deployment");
        assert_eq!(edited.async_question_message_id, None);
        assert_eq!(edited.async_question_replies, None);
    }
}
