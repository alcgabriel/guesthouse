//! The places where a change to a disk can be cut short: by a crash, a power cut or a kill. The code that
//! changes one calls [`point`] between any two steps, which does nothing in a program. A test has it end
//! the change there, as a kill does: nothing the change would still have cleaned up is.

#[cfg(not(test))]
pub(crate) fn point() {}

#[cfg(test)]
pub(crate) use stand_in::{point, run_cut_at, run_met_at};

#[cfg(test)]
mod stand_in {
    use std::cell::{Cell, RefCell};
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    struct Cut;

    /// How many points are still passed before it, and what it does.
    type Met = (usize, Box<dyn FnOnce()>);

    thread_local! {
        /// How many points are still passed. None passes them all.
        static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
        /// What somebody else does at one of them.
        static MET: RefCell<Option<Met>> = const { RefCell::new(None) };
    }

    pub(crate) fn point() {
        match MET.take() {
            Some((0, meanwhile)) => meanwhile(),
            met => MET.set(met.map(|(left, meanwhile)| (left - 1, meanwhile))),
        }
        match LEFT.get() {
            Some(0) => resume_unwind(Box::new(Cut)),
            left => LEFT.set(left.map(|left| left - 1)),
        }
    }

    /// Runs `change`, and `meanwhile` when it has passed `points` of them. Says whether it came that far too.
    pub(crate) fn run_met_at<T>(
        points: usize,
        meanwhile: impl FnOnce() + 'static,
        change: impl FnOnce() -> T,
    ) -> (T, bool) {
        MET.set(Some((points, Box::new(meanwhile))));
        let done = change();
        (done, MET.take().is_none())
    }

    /// Runs `change` until it has passed `points` of them, and says what it returned, or nothing if it
    /// was cut short there. Locks go with it, as they do with a process.
    pub(crate) fn run_cut_at<T>(points: usize, change: impl FnOnce() -> T) -> Option<T> {
        LEFT.set(Some(points));
        let done = catch_unwind(AssertUnwindSafe(change));
        LEFT.set(None);
        done.map_err(|why| {
            if !why.is::<Cut>() {
                resume_unwind(why)
            }
        })
        .ok()
    }
}
