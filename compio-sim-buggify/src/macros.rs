//! The `buggify!` and `process_local!` macros.

/// Returns `true` when this call site should take its unusual path.
///
/// `buggify!()` fires with probability 1/4 at an enabled site;
/// `buggify!(p)` with probability `p`. Without `--cfg compio_sim`, and
/// outside a simulation, it is always `false`. See the [crate] docs.
#[cfg(compio_sim)]
#[macro_export]
macro_rules! buggify {
    () => {
        $crate::buggify!(0.25)
    };
    ($p:expr) => {{
        static SITE: $crate::hook::Site = $crate::hook::Site {
            file: ::core::file!(),
            line: ::core::line!(),
            column: ::core::column!(),
        };
        $crate::hook::buggify(&SITE, $p)
    }};
}

/// Returns `true` when this call site should take its unusual path.
///
/// `buggify!()` fires with probability 1/4 at an enabled site;
/// `buggify!(p)` with probability `p`. Without `--cfg compio_sim`, and
/// outside a simulation, it is always `false`. See the [crate] docs.
#[cfg(not(compio_sim))]
#[macro_export]
macro_rules! buggify {
    () => {
        false
    };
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
