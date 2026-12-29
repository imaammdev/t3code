//! What a stream remembers of the records it sent, up to a number of them.

use std::collections::VecDeque;

pub(crate) struct Memory<T> {
    most: usize,
    /// Least recently sent first. Short enough to search.
    kept: VecDeque<(String, T)>,
}

impl<T> Memory<T> {
    pub fn new(most: usize) -> Self {
        Self {
            most,
            kept: VecDeque::new(),
        }
    }

    pub fn get(&self, id: &str) -> Option<&T> {
        let found = self.kept.iter().find(|(kept, _)| kept == id);
        found.map(|(_, value)| value)
    }

    pub fn keep(&mut self, id: &str, value: T) {
        self.drop(id);
        self.kept.push_back((id.to_owned(), value));
        if self.kept.len() > self.most {
            self.kept.pop_front();
        }
    }

    pub fn drop(&mut self, id: &str) {
        self.kept.retain(|(kept, _)| kept != id);
    }

    pub fn clear(&mut self) {
        self.kept.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.kept.iter().map(|(id, value)| (id.as_str(), value))
    }
}
