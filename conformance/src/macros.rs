//! The conformance suite's macros.

/// Defines conformance tests, each run once per backend.
///
/// ```ignore
/// conformance! {
///     /// Pins: what this test pins.
///     async fn name() { /* body */ }
/// }
/// ```
///
/// expands to a module `name` with one `#[test]` per driver this crate enables:
/// `io-uring` (Linux only, as compio has no io_uring elsewhere) and `polling`.
/// When neither applies, a single `compiled` test runs on the driver compio was
/// built with.
#[macro_export]
macro_rules! conformance {
    ($( $(#[$meta:meta])* async fn $name:ident() $body:block )*) => {$(
        $(#[$meta])*
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            async fn body() $body

            #[cfg(compio_sim)]
            #[test]
            fn sim() {
                $crate::run_sim(body)
            }

            #[cfg(all(not(compio_sim), target_os = "linux", feature = "io-uring"))]
            #[test]
            fn io_uring() {
                $crate::run($crate::Backend::IoUring, body)
            }

            #[cfg(all(not(compio_sim), feature = "polling"))]
            #[test]
            fn polling() {
                $crate::run($crate::Backend::Polling, body)
            }

            #[cfg(not(any(
                compio_sim,
                all(target_os = "linux", feature = "io-uring"),
                feature = "polling",
            )))]
            #[test]
            fn compiled() {
                $crate::run($crate::Backend::Compiled, body)
            }
        }
    )*};
}
