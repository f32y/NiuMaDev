//! Framework-agnostic composer draft attachments and file references state.

use nmd_protocol::chat::{BlobRef, FileReference, StoredComposerDraft};

/// Holds pending attachments and file references for a chat composer independently of UI toolkits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerDraftState {
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
}

impl ComposerDraftState {
    pub fn is_empty(&self) -> bool {
        self.attachments.is_empty() && self.references.is_empty()
    }

    pub fn has_payload(&self, text: &str) -> bool {
        !text.trim().is_empty() || !self.attachments.is_empty() || !self.references.is_empty()
    }

    pub fn clear(&mut self) {
        self.attachments.clear();
        self.references.clear();
    }

    /// Appends a file reference if an identical `absolute_path` entry is not already present.
    pub fn add_reference(&mut self, reference: FileReference) -> bool {
        let exists = self
            .references
            .iter()
            .any(|existing| existing.absolute_path == reference.absolute_path);

        if exists {
            return false;
        }

        self.references.push(reference);

        true
    }

    pub fn remove_reference(&mut self, index: usize) -> Option<FileReference> {
        if index < self.references.len() {
            Some(self.references.remove(index))
        } else {
            None
        }
    }

    /// Appends an attachment when below `max_attachments` and not already present by `blob_id`.
    pub fn add_attachment(&mut self, blob: BlobRef, max_attachments: usize) -> bool {
        if self.attachments.len() >= max_attachments {
            return false;
        }
        if self
            .attachments
            .iter()
            .any(|existing| existing.blob_id == blob.blob_id)
        {
            return false;
        }

        self.attachments.push(blob);

        true
    }

    pub fn remove_attachment(&mut self, index: usize) -> Option<BlobRef> {
        if index < self.attachments.len() {
            Some(self.attachments.remove(index))
        } else {
            None
        }
    }

    pub fn to_stored_draft(&self, text: String) -> StoredComposerDraft {
        StoredComposerDraft {
            text,
            attachments: self.attachments.clone(),
            references: self.references.clone(),
        }
    }

    pub fn restore_from_stored(&mut self, draft: &StoredComposerDraft) -> String {
        self.attachments = draft.attachments.clone();
        self.references = draft.references.clone();
        draft.text.clone()
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::BlobId;
    use nmd_protocol::chat::{BlobRef, FileReference, FileReferenceType, StoredComposerDraft};

    use super::ComposerDraftState;

    fn sample_blob(id: &str) -> BlobRef {
        BlobRef {
            blob_id: BlobId::from(id),
            media_type: "image/png".to_string(),
            byte_length: 128,
        }
    }

    fn sample_ref(relative: &str, absolute: &str) -> FileReference {
        FileReference {
            relative_path: relative.to_string(),
            absolute_path: absolute.to_string(),
            reference_type: FileReferenceType::File,
        }
    }

    #[test]
    fn composer_draft_state_dedups_bounds_and_round_trips_stored_draft() {
        let mut draft = ComposerDraftState::default();
        assert!(!draft.has_payload("   "));
        assert!(draft.add_reference(sample_ref("src/lib.rs", "/repo/src/lib.rs")));
        assert!(!draft.add_reference(sample_ref("src/lib.rs", "/repo/src/lib.rs")));
        assert!(draft.add_reference(sample_ref("src/main.rs", "/repo/src/main.rs")));

        assert!(draft.add_attachment(sample_blob("b1"), 2));
        assert!(!draft.add_attachment(sample_blob("b1"), 2));
        assert!(draft.add_attachment(sample_blob("b2"), 2));
        assert!(!draft.add_attachment(sample_blob("b3"), 2));

        assert!(draft.has_payload(""));

        let stored: StoredComposerDraft = draft.to_stored_draft("hello".to_string());
        let mut restored = ComposerDraftState::default();
        let text = restored.restore_from_stored(&stored);
        assert_eq!(text, "hello");
        assert_eq!(restored, draft);

        assert!(restored.remove_reference(0).is_some());
        assert!(restored.remove_attachment(0).is_some());
        restored.clear();
        assert!(restored.is_empty());
    }
}
