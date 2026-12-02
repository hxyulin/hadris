//! `send_async!`: the `Send` async generation mode, next to `strip_async!`.

use proc_macro2::{Group, TokenStream as TokenStream2, TokenTree};
use quote::ToTokens;
use syn::parse::{ParseStream, Parser, discouraged::Speculative};
use syn::{ItemTrait, ReceiverKind, ReturnType, Token, TraitItem, Type, parse_quote};

pub(crate) fn transform(input: TokenStream2) -> TokenStream2 {
    transform_stream
        .parse2(input)
        .unwrap_or_else(syn::Error::into_compile_error)
}

fn transform_stream(input: ParseStream<'_>) -> syn::Result<TokenStream2> {
    let mut output = TokenStream2::new();
    while !input.is_empty() {
        if input.peek(Token![trait]) {
            let fork = input.fork();
            if let Ok(mut item) = fork.parse::<ItemTrait>() {
                input.advance_to(&fork);
                transform_trait(&mut item);
                item.to_tokens(&mut output);
                continue;
            }
        }

        let token = match input.parse::<TokenTree>()? {
            TokenTree::Group(group) => {
                let mut transformed = Group::new(group.delimiter(), transform(group.stream()));
                transformed.set_span(group.span());
                TokenTree::Group(transformed)
            }
            token => token,
        };
        output.extend([token]);
    }
    Ok(output)
}

fn transform_trait(item: &mut ItemTrait) {
    let mut needs_send = false;
    let mut needs_sync = false;
    for member in &mut item.items {
        let TraitItem::Fn(method) = member else {
            continue;
        };
        if method.sig.asyncness.take().is_none() {
            continue;
        }
        needs_send = true;
        needs_sync |= method
            .sig
            .receiver()
            .is_some_and(|receiver| match &receiver.kind {
                ReceiverKind::Reference(_, _, None) => true,
                ReceiverKind::Typed(_, ty) => {
                    matches!(&**ty, Type::Reference(ty) if ty.mutability.is_none())
                }
                _ => false,
            });
        let output = core::mem::replace(&mut method.sig.output, ReturnType::Default);
        let ty = match output {
            ReturnType::Default => parse_quote!(()),
            ReturnType::Type(_, ty) => ty,
        };
        method.sig.output =
            parse_quote!(-> impl ::core::future::Future<Output = #ty> + ::core::marker::Send);

        if let Some(body) = &mut method.default {
            *body = parse_quote!({ async move #body });
        }
    }
    if needs_send {
        item.supertraits.push(parse_quote!(::core::marker::Send));
    }
    if needs_sync {
        item.supertraits.push(parse_quote!(::core::marker::Sync));
    }
}

#[cfg(test)]
mod tests {
    use super::transform;

    fn expand(src: &str) -> String {
        transform(src.parse().unwrap()).to_string()
    }

    #[test]
    fn trait_methods_return_send_futures() {
        let out = expand(
            "pub trait Read: ErrorType { async fn read(&mut self, buf: &mut [u8]) -> Result<usize, E>; }",
        );
        assert!(
            out.contains("ErrorType + :: core :: marker :: Send {"),
            "{out}"
        );
        assert!(
            out.contains("fn read (& mut self , buf : & mut [u8]) -> impl :: core :: future :: Future < Output = Result < usize , E > > + :: core :: marker :: Send ;"),
            "{out}"
        );
    }

    #[test]
    fn shared_receivers_add_sync_and_bodies_become_async_blocks() {
        let out = expand("trait Fs { async fn sync(&self) { flush().await } }");
        assert!(
            out.contains("trait Fs : :: core :: marker :: Send + :: core :: marker :: Sync"),
            "{out}"
        );
        assert!(out.contains("{ async move { flush () . await } }"), "{out}");
    }

    #[test]
    fn malformed_input_passes_through() {
        for src in [
            "trait Alias = Read;",
            "trait Fs",
            "trait Fs { async fn read(&self) }",
        ] {
            assert_eq!(
                expand(src),
                src.parse::<proc_macro2::TokenStream>().unwrap().to_string(),
                "{src}"
            );
        }
    }

    #[test]
    fn impls_pass_through() {
        let src = "impl Read for X { async fn read(&mut self) -> usize { 0 } }";
        assert_eq!(
            expand(src),
            src.parse::<proc_macro2::TokenStream>().unwrap().to_string()
        );
    }
}
