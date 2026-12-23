//! Central document store: the ownership model for shared-document
//! views (one buffer shown/edited from several panes).
//!
//! Tabs will hold a `DocId` instead of owning a `Document`; two views
//! of the same document acquire the same id, and the document is
//! dropped when the last view releases it. The model is implemented
//! and tested here first so the UI migration can proceed incrementally
//! with the suite green.

use std::path::Path;

use crate::document::Document;

pub type DocId = usize;

#[derive(Default)]
pub struct DocumentStore {
    docs: Vec<Option<Document>>,
    refs: Vec<usize>,
    free: Vec<DocId>,
}

impl DocumentStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a document and return its handle (one reference).
    pub fn add(&mut self, doc: Document) -> DocId {
        if let Some(id) = self.free.pop() {
            self.docs[id] = Some(doc);
            self.refs[id] = 1;
            id
        } else {
            self.docs.push(Some(doc));
            self.refs.push(1);
            self.docs.len() - 1
        }
    }

    /// Load a file into the store.
    pub fn open(&mut self, id: impl Into<String>, path: &Path) -> std::io::Result<DocId> {
        Ok(self.add(Document::open(id, path)?))
    }

    /// Take another reference for a second view of the same document.
    pub fn acquire(&mut self, id: DocId) -> Option<DocId> {
        let r = self.refs.get_mut(id)?;
        if self.docs.get(id)?.is_none() {
            return None;
        }
        *r += 1;
        Some(id)
    }

    /// Drop one reference. Returns true when the document was freed.
    pub fn release(&mut self, id: DocId) -> bool {
        let Some(r) = self.refs.get_mut(id) else {
            return false;
        };
        if *r == 0 {
            return false;
        }
        *r -= 1;
        let freed = *r == 0;
        if freed {
            self.docs[id] = None;
            self.free.push(id);
        }
        freed
    }

    pub fn get(&self, id: DocId) -> Option<&Document> {
        self.docs.get(id)?.as_ref()
    }

    pub fn get_mut(&mut self, id: DocId) -> Option<&mut Document> {
        self.docs.get_mut(id)?.as_mut()
    }

    /// Number of views currently holding this document.
    pub fn refs(&self, id: DocId) -> usize {
        self.refs.get(id).copied().unwrap_or(0)
    }

    pub fn is_shared(&self, id: DocId) -> bool {
        self.refs(id) > 1
    }

    /// Documents alive right now.
    pub fn live_count(&self) -> usize {
        self.docs.iter().filter(|d| d.is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::from_text("t", text, None)
    }

    #[test]
    fn shared_document_lifecycle() {
        let mut store = DocumentStore::new();
        let id = store.add(doc("shared"));
        assert_eq!(store.refs(id), 1);
        assert!(!store.is_shared(id));
        let second = store.acquire(id).unwrap();
        assert_eq!(second, id);
        assert!(store.is_shared(id));
        // Both views see the same buffer and edits through one are
        // visible through the other handle.
        store.get_mut(id).unwrap().insert("X");
        assert_eq!(store.get(second).unwrap().text(), "Xshared");
        // One release keeps it alive, the last one frees it.
        assert!(!store.release(id));
        assert_eq!(store.live_count(), 1);
        assert!(store.release(id));
        assert_eq!(store.live_count(), 0);
        assert!(store.get(id).is_none());
        assert!(store.acquire(id).is_none());
        // Released slots are reused.
        let again = store.add(doc("next"));
        assert_eq!(again, id);
        assert_eq!(store.get(again).unwrap().text(), "next");
    }

    #[test]
    fn open_from_path() {
        let dir = std::env::temp_dir().join(format!("waypad-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.txt");
        std::fs::write(&path, "file content").unwrap();
        let mut store = DocumentStore::new();
        let id = store.open("x", &path).unwrap();
        assert_eq!(store.get(id).unwrap().text(), "file content");
        assert_eq!(
            store.get_mut(id).unwrap().path.as_deref(),
            Some(path.as_path())
        );
        assert!(store.open("y", &dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
