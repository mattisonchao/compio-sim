//! The `buggify!`, `process_local!` and `core_local!` macros.

/// Returns `true` when this call site should take its unusual path.
///
/// - `buggify!()` fires with probability 1/4 at an enabled site.
/// - `buggify!(p)` fires with probability `p` at an enabled site.
/// - `buggify!(name = "wal-read")` and `buggify!(name = "wal-read", p = 0.1)`
///   belong to the named failpoint `wal-read`: several sites may share a
///   name, are enabled together, show the name in the trace and the coverage
///   report, and can be forced on or off by a test (see compio-sim's
///   `buggify` module). The name is a `&'static str` constant.
/// - `buggify!(name = "wal-read", off)` is a named site that is off unless a
///   test forces it: it never draws from the seed, so adding one leaves every
///   seed's run unchanged. A site with `p = 0` draws nothing either.
/// - `buggify!(name = "wal-read", off, fired = expr)` is an off site whose
///   caller decides itself whether it fires, say from a forced value: unless
///   the name is forced, it fires when `expr` is true. Either way the site
///   and whether it fired are counted in the coverage report.
///
/// Without `--cfg compio_sim`, and outside a simulation, it is always
/// `false`, and without the cfg its arguments are never evaluated. See the
/// [crate] docs.
#[cfg(compio_sim)]
#[macro_export]
macro_rules! buggify {
    () => {
        $crate::buggify!(0.25)
    };
    (name = $name:expr $(,)?) => {
        $crate::buggify!(name = $name, p = 0.25)
    };
    (name = $name:expr, off $(,)?) => {
        $crate::buggify!(name = $name, off, fired = false)
    };
    (name = $name:expr, off, fired = $fired:expr $(,)?) => {{
        static SITE: $crate::hook::Site = $crate::hook::Site {
            name: ::core::option::Option::Some($name),
            file: ::core::file!(),
            line: ::core::line!(),
            column: ::core::column!(),
        };
        $crate::hook::buggify_off(&SITE, $fired)
    }};
    (name = $name:expr, p = $p:expr $(,)?) => {{
        static SITE: $crate::hook::Site = $crate::hook::Site {
            name: ::core::option::Option::Some($name),
            file: ::core::file!(),
            line: ::core::line!(),
            column: ::core::column!(),
        };
        $crate::hook::buggify(&SITE, $p)
    }};
    ($p:expr) => {{
        static SITE: $crate::hook::Site = $crate::hook::Site {
            name: ::core::option::Option::None,
            file: ::core::file!(),
            line: ::core::line!(),
            column: ::core::column!(),
        };
        $crate::hook::buggify(&SITE, $p)
    }};
}

/// Returns `true` when this call site should take its unusual path.
///
/// - `buggify!()` fires with probability 1/4 at an enabled site.
/// - `buggify!(p)` fires with probability `p` at an enabled site.
/// - `buggify!(name = "wal-read")` and `buggify!(name = "wal-read", p = 0.1)`
///   belong to the named failpoint `wal-read`: several sites may share a
///   name, are enabled together, show the name in the trace and the coverage
///   report, and can be forced on or off by a test (see compio-sim's
///   `buggify` module). The name is a `&'static str` constant.
/// - `buggify!(name = "wal-read", off)` is a named site that is off unless a
///   test forces it: it never draws from the seed, so adding one leaves every
///   seed's run unchanged. A site with `p = 0` draws nothing either.
/// - `buggify!(name = "wal-read", off, fired = expr)` is an off site whose
///   caller decides itself whether it fires, say from a forced value: unless
///   the name is forced, it fires when `expr` is true. Either way the site
///   and whether it fired are counted in the coverage report.
///
/// Without `--cfg compio_sim`, and outside a simulation, it is always
/// `false`, and without the cfg its arguments are never evaluated. See the
/// [crate] docs.
#[cfg(not(compio_sim))]
#[macro_export]
macro_rules! buggify {
    () => {
        false
    };
    (name = $name:expr $(,)?) => {{
        // Type-checked, never evaluated.
        if false {
            let _: &'static str = $name;
        }
        false
    }};
    (name = $name:expr, off $(,)?) => {{
        // Type-checked, never evaluated.
        if false {
            let _: &'static str = $name;
        }
        false
    }};
    (name = $name:expr, off, fired = $fired:expr $(,)?) => {{
        // Type-checked, never evaluated.
        if false {
            let _: &'static str = $name;
            let _: bool = $fired;
        }
        false
    }};
    (name = $name:expr, p = $p:expr $(,)?) => {{
        // Type-checked, never evaluated.
        if false {
            let _: &'static str = $name;
            let _: f64 = $p;
        }
        false
    }};
    ($p:expr) => {{
        // Type-checked, never evaluated.
        if false {
            let _: f64 = $p;
        }
        false
    }};
}

/// Declares statics with one value per simulated process incarnation.
///
/// ```
/// compio_sim_buggify::process_local! {
///     static NAME: String = String::from("unnamed");
///     pub(crate) static PEERS: std::sync::Mutex<Vec<u32>> = Default::default();
/// }
///
/// assert_eq!(NAME.with(|name| name.len()), 7);
/// ```
///
/// The value type must be `Send + Sync + 'static`, as for any static. See
/// the [crate] docs.
#[macro_export]
macro_rules! process_local {
    ($($(#[$attr:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;)*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::ProcessLocal<$ty> = $crate::ProcessLocal::new(|| $init);
        )*
    };
}

/// Declares thread-locals with one value per simulated core.
///
/// The syntax is that of `thread_local!`:
///
/// ```
/// use std::cell::{Cell, RefCell};
///
/// compio_sim_buggify::core_local! {
///     static NEXT_ID: Cell<u64> = Cell::new(1);
///     pub(crate) static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
/// }
///
/// assert_eq!(NEXT_ID.with(|id| id.replace(id.get() + 1)), 1);
/// SCRATCH.with(|s| s.borrow_mut().push(0));
/// ```
///
/// Each static is a [`CoreLocal`](crate::CoreLocal), read with
/// [`with`](crate::CoreLocal::with). In a simulation, with
/// `--cfg compio_sim`, each core of each process incarnation has its own
/// value; otherwise each static is the `thread_local!` it declares. The value
/// need not be `Send` or `Sync`. See the [crate] docs.
#[macro_export]
macro_rules! core_local {
    ($($(#[$attr:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;)*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::CoreLocal<$ty> = {
                ::std::thread_local! {
                    static FALLBACK: $ty = $init;
                }
                $crate::CoreLocal::new(FALLBACK, || $init)
            };
        )*
    };
}
