use crate::domain::ToolError;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const MAX_RETAINED_CURSORS: usize = 256;

#[derive(Clone)]
pub(super) struct CursorRegistry<T> {
    prefix: &'static str,
    entries: Arc<Mutex<VecDeque<(String, T)>>>,
}

impl<T: Clone> CursorRegistry<T> {
    pub(super) fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            entries: Arc::default(),
        }
    }

    pub(super) fn insert(&self, cursor: T) -> Result<String, ToolError> {
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|_| ToolError::Transport)?;
        let token = format!("{}.{}", self.prefix, URL_SAFE_NO_PAD.encode(random));
        let mut entries = self.entries.lock().expect("cursor lock poisoned");
        if entries.len() == MAX_RETAINED_CURSORS {
            entries.pop_front();
        }
        entries.push_back((token.clone(), cursor));
        Ok(token)
    }

    pub(super) fn get(&self, token: &str) -> Option<T> {
        self.entries
            .lock()
            .expect("cursor lock poisoned")
            .iter()
            .find(|(key, _)| key == token)
            .map(|(_, value)| value.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_can_be_replayed_until_evicted_and_are_instance_local() {
        let registry = CursorRegistry::new("test");
        let first = registry.insert(0).unwrap();
        assert_eq!(registry.get(&first), Some(0));
        assert_eq!(registry.get(&first), Some(0));
        assert_eq!(CursorRegistry::<u32>::new("test").get(&first), None);
        for current in 1..=MAX_RETAINED_CURSORS {
            let token = registry.insert(current).unwrap();
            assert_eq!(registry.get(&token), Some(current));
        }
        assert!(registry.get(&first).is_none());
    }
}
