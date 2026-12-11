//! A slab of reference-counted kernel objects addressed by small integers.

use alloc::vec::Vec;

/// Objects of type `T` with a reference count each. Ids are reused.
pub struct Slab<T> {
    slots: Vec<Option<(usize, T)>>,
}

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Slab { slots: Vec::new() }
    }
}

impl<T> Slab<T> {
    /// An empty slab.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `v` with a reference count of one and return its id.
    pub fn insert(&mut self, v: T) -> usize {
        if let Some(i) = self.slots.iter().position(Option::is_none) {
            self.slots[i] = Some((1, v));
            i
        } else {
            self.slots.push(Some((1, v)));
            self.slots.len() - 1
        }
    }

    /// The object with this id.
    pub fn get(&self, id: usize) -> Option<&T> {
        self.slots.get(id)?.as_ref().map(|s| &s.1)
    }

    /// The object with this id, mutably.
    pub fn get_mut(&mut self, id: usize) -> Option<&mut T> {
        self.slots.get_mut(id)?.as_mut().map(|s| &mut s.1)
    }

    /// Add a reference.
    pub fn retain(&mut self, id: usize) {
        if let Some(Some(s)) = self.slots.get_mut(id) {
            s.0 += 1;
        }
    }

    /// Drop a reference; returns the object when it was the last one.
    pub fn release(&mut self, id: usize) -> Option<T> {
        let slot = self.slots.get_mut(id)?;
        let s = slot.as_mut()?;
        s.0 -= 1;
        if s.0 == 0 { slot.take().map(|s| s.1) } else { None }
    }

    /// The reference count of `id` (0 if absent).
    pub fn refs(&self, id: usize) -> usize {
        self.slots.get(id).and_then(|s| s.as_ref()).map_or(0, |s| s.0)
    }

    /// Number of live objects.
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// True when no object is live.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Ids and objects, in id order.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &T)> {
        self.slots.iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|s| (i, &s.1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_reused_and_refcounted() {
        let mut s: Slab<&str> = Slab::new();
        assert!(s.is_empty());
        let a = s.insert("a");
        let b = s.insert("b");
        assert_eq!((a, b, s.len()), (0, 1, 2));
        s.retain(a);
        assert_eq!(s.refs(a), 2);
        assert_eq!(s.release(a), None);
        assert_eq!(s.release(a), Some("a"));
        assert_eq!(s.get(a), None);
        assert_eq!(s.release(a), None);
        assert_eq!(s.insert("c"), 0);
        *s.get_mut(b).unwrap() = "B";
        assert_eq!(s.iter().collect::<Vec<_>>(), [(0, &"c"), (1, &"B")]);
        assert_eq!(s.refs(99), 0);
    }
}
