//! The `buggify!` and `process_local!` macros.

/// Returns `true` when this call site should take its unusual path.
///
/// - `buggify!()` fires with probability 1/4 at an enabled site.
/// - `buggify!(p)` fires with probability `p` at an enabled site.
/// - `buggify!(name = "wal-read")` and `buggify!(name = "wal-read", p = 0.1)`
///   belong to the named failpoint `wal-read`: several sites may share a
///   name, are enabled together, show the name in the trace and the coverage
///   report, and can be forced on or off by a test (see compio-sim's
///   `buggify` module). The name is a `&'static str` constant.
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
