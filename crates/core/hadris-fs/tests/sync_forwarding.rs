//! `&mut F`, `Box<F>`, `Sendable<F>` and the drivers' forwarding macro cover
//! every trait method (R10). The methods are
//! read from the trait definition itself, so a method added to
//! `FileSystem` fails here until every forwarding path has it too.

use std::collections::BTreeSet;

fn methods(source: &str) -> BTreeSet<&str> {
    source
        .split("fn ")
        .skip(1)
        .filter_map(|rest| rest.split(['(', '<']).next())
        .filter(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        .collect()
}

/// The text from `start` to the first line that is exactly `end`.
fn block<'s>(source: &'s str, start: &str, end: &str) -> &'s str {
    let body = &source[source.find(start).unwrap()..];
    &body[..body.find(&format!("\n{end}\n")).unwrap()]
}

fn normalized(source: &str) -> String {
    source.replace("\r\n", "\n")
}

#[test]
fn forwarding_covers_the_trait() {
    let source = normalized(include_str!("../src/api/filesystem.rs"));
    let declared = methods(block(&source, "pub trait FileSystem {", "}"));
    assert!(declared.len() > 20, "{declared:?}");

    let pointer = block(&source, "impl<P: super::FileSystemPointer", "}");
    assert_eq!(declared, methods(pointer), "pointers");

    let source = normalized(include_str!("../src/async.rs"));
    let sendable = block(
        &source,
        "impl<F: SendFileSystem> FileSystem for Sendable",
        "}",
    );
    assert_eq!(declared, methods(sendable), "Sendable");

    let source = normalized(include_str!("../src/forward.rs"));
    for arm in ["@native [$", "@inherent [$"] {
        let forwarded: BTreeSet<&str> = source
            .match_indices(&format!("\n    ({arm}"))
            .flat_map(|(at, _)| methods(block(&source[at + 1..], "    (", "    };")))
            .collect();
        assert_eq!(declared, forwarded, "{arm}");
    }
}
