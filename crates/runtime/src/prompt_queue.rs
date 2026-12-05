use std::collections::VecDeque;

use nmt_protocol::chat::{BlobRef, FileReference, QueuePauseReason, QueuedPromptItem};

use crate::error::RuntimeError;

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

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn paused_reason(&self) -> Option<QueuePauseReason> {
        self.paused_reason
    }

    pub fn snapshot(&self) -> Vec<QueuedPromptItem> {
        self.items.iter().cloned().collect()
    }

    pub fn enqueue(
        &mut self,
        id: String,
        text: String,
        attachments: Vec<BlobRef>,
        references: Option<Vec<FileReference>>,
        created_at_ms: u64,
    ) -> Result<QueuedPromptItem, RuntimeError> {
        if self.items.len() >= MAX_QUEUED_PROMPTS {
            return Err(RuntimeError::busy(format!(
                "Prompt queue limit ({MAX_QUEUED_PROMPTS}) reached"
            )));
        }

        let item = QueuedPromptItem {
            id,
            text,
            attachments,
            references,
            created_at_ms,
            editing: None,
        };

        self.items.push_back(item.clone());

        Ok(item)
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

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();

        self.items.retain(|item| item.id != id);

        self.items.len() != before
    }

    pub fn update_text(&mut self, id: &str, text: String) -> bool {
        for item in &mut self.items {
            if item.id == id {
                item.text = text;
                item.editing = Some(false);

                return true;
            }
        }

        false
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
