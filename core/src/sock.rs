//! Sockets. Only the bookkeeping exists so far: creating a socket fails with
//! `EAFNOSUPPORT` (see the limitations in `design.md`).

/// The socket table.
#[derive(Default)]
pub struct Sockets {}

impl Sockets {
    /// Release socket `id`.
    pub fn close(&mut self, _id: usize) {}
}
