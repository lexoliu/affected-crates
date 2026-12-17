//! Whether two revisions of a Rust source file differ in anything the
//! crate's dependents can observe.
//!
//! Both sides are parsed with `syn` and compared as token streams after
//! normalisation: comments vanish in the lexer (doc comments become `doc`
//! attributes), items carrying exactly `#[cfg(test)]` are dropped, and
//! attributes that only configure the defining crate's lints or hints are
//! removed. What remains can still differ only through code, so an unchanged
//! stream means no reverse dependency can see the change.

use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit_mut::{self, VisitMut};

/// Attributes that configure only the crate that carries them: lint levels
/// are evaluated where the code is defined, `inline` is a codegen hint, and
/// `doc` is what doc comments lex to. `must_use` and `deprecated` are
/// deliberately absent, because they raise lints in dependents. Every other
/// attribute stays: `cfg` selects code, `derive` and `repr` generate or lay
/// it out.
const IGNORED_ATTRIBUTES: &[&str] = &["allow", "deny", "doc", "expect", "forbid", "inline", "warn"];

/// Whether `base` and `head` differ once normalised. A side that does not
/// parse counts as a difference: the caller widens rather than narrowing on
/// a guess.
pub fn differs(base: &str, head: &str) -> bool {
    match (normalized(base), normalized(head)) {
        (Some(base), Some(head)) => base != head,
        _ => true,
    }
}

fn normalized(source: &str) -> Option<String> {
    let mut file = syn::parse_file(source).ok()?;
    DropTestItems.visit_file_mut(&mut file);
    Some(strip_ignored(file.into_token_stream()).to_string())
}

/// Removes every item, at any nesting level that holds items, whose outer
/// attributes include exactly `#[cfg(test)]`: test code compiles only into
/// its own crate's test targets. `cfg(all(test, …))` is not matched, since it
/// is test code only on some configurations.
struct DropTestItems;

impl VisitMut for DropTestItems {
    fn visit_file_mut(&mut self, file: &mut syn::File) {
        file.items.retain(|item| !is_test(item));
        visit_mut::visit_file_mut(self, file);
    }

    fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut module.content {
            items.retain(|item| !is_test(item));
        }
        visit_mut::visit_item_mod_mut(self, module);
    }

    fn visit_item_impl_mut(&mut self, item: &mut syn::ItemImpl) {
        item.items.retain(|item| !is_test(item));
        visit_mut::visit_item_impl_mut(self, item);
    }

    fn visit_item_trait_mut(&mut self, item: &mut syn::ItemTrait) {
        item.items.retain(|item| !is_test(item));
        visit_mut::visit_item_trait_mut(self, item);
    }

    fn visit_item_foreign_mod_mut(&mut self, item: &mut syn::ItemForeignMod) {
        item.items.retain(|item| !is_test(item));
        visit_mut::visit_item_foreign_mod_mut(self, item);
    }

    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        block
            .stmts
            .retain(|stmt| !matches!(stmt, syn::Stmt::Item(item) if is_test(item)));
        visit_mut::visit_block_mut(self, block);
    }
}

/// Whether the leading outer attributes of `item`'s tokens include
/// `#[cfg(test)]`. Every item prints its outer attributes first.
fn is_test(item: &impl ToTokens) -> bool {
    let mut tokens = item.to_token_stream().into_iter();
    while let (Some(TokenTree::Punct(pound)), Some(TokenTree::Group(attribute))) =
        (tokens.next(), tokens.next())
    {
        if pound.as_char() != '#' || attribute.delimiter() != Delimiter::Bracket {
            return false;
        }
        if is_cfg_test(attribute.stream()) {
            return true;
        }
    }
    false
}

fn is_cfg_test(attribute: TokenStream) -> bool {
    let mut tokens = attribute.into_iter();
    let (Some(TokenTree::Ident(cfg)), Some(TokenTree::Group(arguments)), None) =
        (tokens.next(), tokens.next(), tokens.next())
    else {
        return false;
    };
    let mut arguments_tokens = arguments.stream().into_iter();
    cfg == "cfg"
        && arguments.delimiter() == Delimiter::Parenthesis
        && matches!(
            (arguments_tokens.next(), arguments_tokens.next()),
            (Some(TokenTree::Ident(test)), None) if test == "test"
        )
}

fn strip_ignored(stream: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut kept = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        if let Some(length) = ignored_attribute_len(&tokens[index..]) {
            index += length;
            continue;
        }
        kept.push(match &tokens[index] {
            TokenTree::Group(group) => {
                TokenTree::Group(Group::new(group.delimiter(), strip_ignored(group.stream())))
            }
            other => other.clone(),
        });
        index += 1;
    }
    kept.into_iter().collect()
}

/// The token count of an ignored attribute (`#[name …]` or `#![name …]`)
/// starting `tokens`, `None` when `tokens` does not start with one.
fn ignored_attribute_len(tokens: &[TokenTree]) -> Option<usize> {
    let TokenTree::Punct(pound) = tokens.first()? else {
        return None;
    };
    if pound.as_char() != '#' {
        return None;
    }
    let (bang, attribute) = match tokens.get(1)? {
        TokenTree::Punct(bang) if bang.as_char() == '!' => (1, tokens.get(2)?),
        other => (0, other),
    };
    let TokenTree::Group(attribute) = attribute else {
        return None;
    };
    if attribute.delimiter() != Delimiter::Bracket {
        return None;
    }
    let mut inner = attribute.stream().into_iter();
    let TokenTree::Ident(name) = inner.next()? else {
        return None;
    };
    // A path such as `clippy::foo` starts with `::` after its first segment
    // and is a tool attribute, not one of the built-in names.
    if matches!(inner.next(), Some(TokenTree::Punct(colon)) if colon.as_char() == ':') {
        return None;
    }
    IGNORED_ATTRIBUTES
        .iter()
        .any(|ignored| name == ignored)
        .then_some(2 + bang)
}

#[cfg(test)]
mod tests {
    use super::differs;

    #[test]
    fn comments_and_doc_comments_do_not_differ() {
        assert!(!differs(
            "//! Crate.\n/// One.\npub fn f() { /* x */ let _ = 1; }\n",
            "//! The crate.\n/// Returns nothing.\n// note\npub fn f() { let _ = 1; }\n",
        ));
    }

    #[test]
    fn lint_attributes_do_not_differ() {
        assert!(!differs(
            "pub fn f() {}\n",
            "#![allow(dead_code)]\n#[inline]\n#[expect(unused)]\n#[warn(missing_docs)]\npub fn f() {}\n",
        ));
    }

    #[test]
    fn test_items_do_not_differ() {
        assert!(!differs(
            "pub fn f() {}\n#[cfg(test)]\nmod tests { #[test] fn t() {} }\n",
            "pub fn f() {}\n#[cfg(test)]\nmod tests { #[test] fn t() { assert!(true); } }\n",
        ));
        assert!(!differs(
            "pub struct S;\nimpl S { pub fn f() {} }\n",
            "pub struct S;\nimpl S { pub fn f() {} #[cfg(test)] fn helper() {} }\n",
        ));
    }

    #[test]
    fn code_differs() {
        assert!(differs("pub fn f() {}\n", "pub fn f() { let _ = 1; }\n"));
    }

    #[test]
    fn attributes_dependents_observe_differ() {
        assert!(differs("pub fn f() {}\n", "#[must_use]\npub fn f() {}\n"));
        assert!(differs("pub fn f() {}\n", "#[deprecated]\npub fn f() {}\n"));
        assert!(differs(
            "pub struct S;\n",
            "#[derive(Clone)]\npub struct S;\n"
        ));
    }

    #[test]
    fn conditional_test_code_differs() {
        assert!(differs(
            "#[cfg(all(test, unix))]\nmod t {}\n",
            "#[cfg(all(test, unix))]\nmod t { fn f() {} }\n",
        ));
    }

    #[test]
    fn tool_attributes_named_like_builtins_differ() {
        assert!(differs(
            "pub fn f() {}\n",
            "#[clippy::doc]\npub fn f() {}\n"
        ));
    }

    #[test]
    fn unparsable_source_differs() {
        assert!(differs("pub fn f() {}\n", "pub fn f( {}\n"));
    }
}
