use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ItemFn, ReturnType};

#[proc_macro_attribute]
pub fn test(args: TokenStream, item: TokenStream) -> TokenStream {
    if !args.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "hotl_test_macros::test takes no arguments",
        )
        .to_compile_error()
        .into();
    }
    let mut func = parse_macro_input!(item as ItemFn);
    if func.sig.asyncness.take().is_none() {
        return syn::Error::new_spanned(
            func.sig.fn_token,
            "hotl_test_macros::test goes on an async fn",
        )
        .to_compile_error()
        .into();
    }
    let output = match &func.sig.output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    };
    let attrs = &func.attrs;
    let vis = &func.vis;
    let sig = &func.sig;
    let body = &func.block;
    quote! {
        #[::core::prelude::v1::test]
        #(#attrs)*
        #vis #sig {
            let body = async #body;
            let body: ::core::pin::Pin<&mut dyn ::core::future::Future<Output = #output>> =
                ::core::pin::pin!(body);
            ::hotl_test_macros::test_runtime().block_on(body)
        }
    }
    .into()
}
