//! Attribute macros for compio-sim. Use them through the `compio-sim` crate.

mod expand;

use proc_macro::TokenStream;
use syn::spanned::Spanned;
use syn::{ItemFn, parse_macro_input};

/// Marks an `async fn`, or a `fn` that returns a `compio_sim::workload::TestSpec`,
/// as a test that runs under the simulation, once per seed.
///
/// ```ignore
/// #[compio_sim::test]
/// async fn sleeps_an_hour_at_once() {
///     compio::time::sleep(std::time::Duration::from_secs(3600)).await;
/// }
/// ```
///
/// An `async fn` body may return `()` or `Result<(), E>` with `E: Debug`.
/// A `fn` returns the spec to run, made again for every seed; it expands to
/// `compio_sim::runner::run_spec`.
///
/// Seeds are chosen by the environment; see `compio_sim::runner::run`, which
/// an `async fn` expands to. The `compio_sim` crate must be reachable under
/// that name.
#[proc_macro_attribute]
pub fn test(args: TokenStream, item: TokenStream) -> TokenStream {
    if !args.is_empty() {
        let args = proc_macro2::TokenStream::from(args);
        return syn::Error::new(args.span(), "#[compio_sim::test] takes no arguments")
            .into_compile_error()
            .into();
    }
    let input = parse_macro_input!(item as ItemFn);
    expand::expand(input)
        .unwrap_or_else(|e| e.into_compile_error())
        .into()
}
