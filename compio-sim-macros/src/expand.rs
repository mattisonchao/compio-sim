//! The expansion of `#[compio_sim::test]`.

use quote::quote;
use syn::ItemFn;
use syn::spanned::Spanned;

pub(crate) fn expand(input: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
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
