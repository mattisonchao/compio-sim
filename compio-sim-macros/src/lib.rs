//! Attribute macros for compio-sim. Use them through the `compio-sim` crate.

use proc_macro::TokenStream;
use quote::quote;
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
    expand(input)
        .unwrap_or_else(|e| e.into_compile_error())
        .into()
}

fn expand(input: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    let ItemFn {
        attrs,
        vis,
        sig,
        block,
    } = input;
    if sig.asyncness.is_none() && matches!(sig.output, syn::ReturnType::Default) {
        return Err(syn::Error::new(
            sig.fn_token.span(),
            "#[compio_sim::test] needs an `async fn`, or a `fn` that returns a `TestSpec`",
        ));
    }
    if !sig.inputs.is_empty() {
        return Err(syn::Error::new(
            sig.inputs.span(),
            "#[compio_sim::test] functions take no arguments",
        ));
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return Err(syn::Error::new(
            sig.generics.span(),
            "#[compio_sim::test] functions cannot be generic",
        ));
    }

    let name = &sig.ident;
    let output = &sig.output;
    if sig.asyncness.is_none() {
        return Ok(quote! {
            #[::core::prelude::v1::test]
            #(#attrs)*
            #vis fn #name() {
                fn spec() #output #block
                ::compio_sim::runner::run_spec(::core::stringify!(#name), spec);
            }
        });
    }
    Ok(quote! {
        #[::core::prelude::v1::test]
        #(#attrs)*
        #vis fn #name() {
            async fn body() #output #block
            ::compio_sim::runner::run(::core::stringify!(#name), body);
        }
    })
}
