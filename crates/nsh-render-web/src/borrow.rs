//! Borrow discipline for callbacks that may reenter the host.
//!
//! The presenter keeps its state in a `RefCell` shared with browser
//! callbacks. A source's `tick` may call back into the presenter
//! synchronously (through a surface or event callback), so running it while
//! the presenter's borrow is held would panic with `BorrowMutError`.
//! [`outside`] prepares the values the call needs under the borrow,
//! releases it, and only then runs the call.

use std::{cell::RefCell, rc::Rc};

/// Prepares `P` under `state`'s borrow, releases the borrow, then runs
/// `call` with the prepared value.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn outside<T, P>(
    state: &Rc<RefCell<T>>,
    prepare: impl FnOnce(&mut T) -> P,
    call: impl FnOnce(P),
) {
    let prepared = prepare(&mut state.borrow_mut());
    call(prepared);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callback_may_reenter_the_state() {
        let state = Rc::new(RefCell::new(0_u32));
        outside(
            &state,
            |value| {
                *value = 1;
                5_u32
            },
            |prepared| {
                // A synchronous source callback borrowing the state again:
                // this would panic if `outside` still held the borrow.
                *state.borrow_mut() += prepared;
            },
        );
        assert_eq!(*state.borrow(), 6);
    }
}
