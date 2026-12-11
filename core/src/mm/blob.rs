//! Immutable-by-default file contents that mappings can share.

use alloc::sync::Arc;
use alloc::vec::Vec;

/// The bytes of a regular file.
///
/// Files unpacked from the initramfs point straight into the boot image
/// (`Static`), so a 50 MiB executable costs no copy. A file-backed mapping
/// holds a clone of the blob; the first write to the file afterwards copies
/// it (`Arc::make_mut`), so private mappings keep the contents they mapped.
#[derive(Clone)]
pub enum Blob {
    /// Bytes that live for the whole run (the initramfs image).
    Static(&'static [u8]),
    /// Heap bytes, shared with mappings.
    Shared(Arc<Vec<u8>>),
}

impl Default for Blob {
    fn default() -> Self {
        Blob::Static(&[])
    }
}

impl Blob {
    /// The contents.
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Blob::Static(s) => s,
            Blob::Shared(v) => v,
        }
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// True for an empty file.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The contents as a growable vector, copying first if they are static
    /// or shared with a mapping.
    pub fn make_mut(&mut self) -> &mut Vec<u8> {
        if let Blob::Static(s) = self {
            *self = Blob::Shared(Arc::new(s.to_vec()));
        }
        match self {
            Blob::Shared(v) => Arc::make_mut(v),
            // just replaced above
            Blob::Static(_) => unreachable!("static blob was converted"),
        }
    }
}

impl From<Vec<u8>> for Blob {
    fn from(v: Vec<u8>) -> Self {
        Blob::Shared(Arc::new(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writing_copies_a_static_or_shared_blob() {
        let mut b = Blob::Static(b"abc");
        let snapshot = b.clone();
        b.make_mut().push(b'd');
        assert_eq!(b.as_slice(), b"abcd");
        assert_eq!(snapshot.as_slice(), b"abc");
        let mapped = b.clone();
        b.make_mut()[0] = b'X';
        assert_eq!((b.as_slice(), mapped.as_slice()), (&b"Xbcd"[..], &b"abcd"[..]));
        assert_eq!(b.len(), 4);
        assert!(Blob::default().is_empty());
        assert_eq!(Blob::from(alloc::vec![1u8, 2]).len(), 2);
    }
}
