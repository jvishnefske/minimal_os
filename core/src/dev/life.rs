// SPDX-License-Identifier: MIT
//! The liveness of a binding, shared by every handle the binding creates.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use super::{DevError, DevResult};

const BINDING: u8 = 0;
const BOUND: u8 = 1;
const UNBINDING: u8 = 2;
const DEAD: u8 = 3;

/// One binding's liveness. A binding that sits on another one (a virtio
/// device on its transport) names it as its parent: its handles are live
/// only while every binding up the chain is.
#[derive(Debug)]
pub(crate) struct Life {
    state: AtomicU8,
    parent: Option<Arc<Life>>,
}

impl Life {
    /// A binding in progress.
    pub(crate) fn new(parent: Option<Arc<Life>>) -> Arc<Life> {
        Arc::new(Life { state: AtomicU8::new(BINDING), parent })
    }

    fn get(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    pub(crate) fn set_bound(&self) {
        self.state.store(BOUND, Ordering::SeqCst);
    }
    pub(crate) fn set_unbinding(&self) {
        self.state.store(UNBINDING, Ordering::SeqCst);
    }
    pub(crate) fn set_dead(&self) {
        self.state.store(DEAD, Ordering::SeqCst);
    }

    /// Handles may be used normally: this binding and every ancestor is
    /// binding or bound.
    pub(crate) fn live(&self) -> bool {
        matches!(self.get(), BINDING | BOUND) && self.parent.as_ref().is_none_or(|p| p.live())
    }

    /// No ancestor has finished unbinding.
    fn ancestors_present(&self) -> bool {
        self.parent.as_ref().is_none_or(|p| p.get() != DEAD && p.ancestors_present())
    }

    /// Check a use of a handle of this binding. Normal use needs a live
    /// binding. While the binding is unbinding, only the driver's own unbind
    /// operation may still reach the device, to quiesce it, by presenting
    /// the [`Quiesce`] token of this very binding.
    pub(crate) fn check(self: &Arc<Self>, q: Option<&Quiesce>) -> DevResult<()> {
        if self.live() {
            return Ok(());
        }
        match q {
            Some(q) if Arc::ptr_eq(&q.life, self) && self.get() == UNBINDING && self.ancestors_present() => Ok(()),
            _ => Err(DevError::Gone),
        }
    }
}

/// Proof that the holder is inside its binding's unbind operation (DM-13,
/// DM-15). Handles of that binding accept it in their `*_quiesce` methods
/// so the driver can stop the device after ordinary use has been cut off.
/// It cannot be created outside the driver model, copied or kept: the
/// model lends it for the duration of the unbind call only.
#[derive(Debug)]
pub struct Quiesce {
    pub(crate) life: Arc<Life>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_follow_the_binding_and_its_parents() {
        let parent = Life::new(None);
        let child = Life::new(Some(parent.clone()));
        assert!(child.live());
        parent.set_bound();
        child.set_bound();
        assert_eq!(child.check(None), Ok(()));
        // the parent starting to unbind cuts the child off too
        parent.set_unbinding();
        assert_eq!(child.check(None), Err(DevError::Gone));
        // the child's own quiesce token works while it unbinds
        child.set_unbinding();
        let q = Quiesce { life: child.clone() };
        assert_eq!(child.check(Some(&q)), Ok(()));
        // ...but not another binding's token
        let other = Quiesce { life: parent.clone() };
        assert_eq!(child.check(Some(&other)), Err(DevError::Gone));
        // and not once the parent is gone, nor after the child is dead
        parent.set_dead();
        assert_eq!(child.check(Some(&q)), Err(DevError::Gone));
        child.set_dead();
        assert_eq!(child.check(Some(&q)), Err(DevError::Gone));
    }
}
