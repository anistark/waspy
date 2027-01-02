//! The numbers the compiler gives the names it makes up.
//!
//! A lambda lifted out of its function, a `with` block's manager, and the
//! like get a name with a number in it, unique across the files of the program
//! being compiled. Each compilation counts from 0, so a program compiled
//! second in a process is the module it would have been compiled first.

use std::cell::Cell;

/// What is numbered, each apart.
#[derive(Clone, Copy)]
pub(crate) enum Series {
    /// Functions lifted out of an expression or another function.
    Lambda,
    /// The managers and results of `with` blocks.
    With,
    /// The files of `with open(...)` blocks that name none.
    WithFile,
    /// The items of the comprehensions `list()` and `tuple()` lower to, so
    /// nested ones never share one.
    ListCall,
    /// The values a tuple assignment to subscripts or attributes holds.
    Unpack,
    /// The items a method of a `collections` user class walks.
    UserItem,
}

/// How many series there are.
const SERIES: usize = Series::UserItem as usize + 1;

thread_local! {
    /// The next number of each series, of the compilation on this thread.
    static NEXT: Cell<[u32; SERIES]> = const { Cell::new([0; SERIES]) };
}

/// Goes on with the numbers that were current, when a compilation ends.
pub(crate) struct Scope {
    previous: [u32; SERIES],
}

impl Drop for Scope {
    fn drop(&mut self) {
        NEXT.with(|next| next.set(self.previous));
    }
}

/// Count from 0 until the scope is dropped.
pub(crate) fn scope() -> Scope {
    Scope {
        previous: NEXT.with(|next| next.replace([0; SERIES])),
    }
}

/// The next number of a series.
pub(crate) fn next(series: Series) -> u32 {
    NEXT.with(|next| {
        let mut all = next.get();
        let number = all[series as usize];
        all[series as usize] += 1;
        next.set(all);
        number
    })
}
