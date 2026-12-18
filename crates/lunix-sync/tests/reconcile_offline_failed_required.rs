//! M17 c: `AttachHost::offline_failed` is a required method. A host that does
//! not write the durable `failed` line loses what an offline run discarded, so
//! a default body that ignores the call must not come back. Rust has no
//! negative-impl test without `trybuild`; the trait's own text is the check
//! (a required method ends in `;`, a defaulted one has a body).

use std::path::Path;

/// The declaration of `name` inside `trait AttachHost`, up to its terminator.
fn declaration(src: &str, name: &str) -> String {
    let start = src
        .find("pub trait AttachHost")
        .expect("the trait is in the file");
    let body = &src[start..];
    // Anchored on a line that begins with the signature, so a comment or a
    // doc line that quotes it is not taken for the declaration.
    let head = format!("fn {name}(");
    let mut offset = 0;
    let mut at = None;
    for line in body.split_inclusive('\n') {
        if line.trim_start().starts_with(&head) {
            at = Some(offset + (line.len() - line.trim_start().len()));
            break;
        }
        offset += line.len();
    }
    let at = at.unwrap_or_else(|| panic!("the trait declares {name}"));
    let rest = &body[at..];
    let end = rest
        .find(['{', ';'])
        .unwrap_or_else(|| panic!("{name} has no terminator"));
    rest[..=end].to_owned()
}

#[test]
fn offline_failed_has_no_default_body() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/reconcile/attach.rs");
    let src = std::fs::read_to_string(&path).expect("read the trait's source");
    let d = declaration(&src, "offline_failed");
    assert!(
        d.ends_with(';'),
        "offline_failed has a default body again: {d}"
    );
    // The check sees a default when there is one: the optional hooks next to
    // it still have bodies.
    assert!(declaration(&src, "offline_done").ends_with('{'));
}

/// A doc line that quotes the signature is not the declaration.
#[test]
fn a_quoted_signature_is_not_the_declaration() {
    let src = "pub trait AttachHost {\n    /// Calls fn offline_failed(x) { later }\n    fn offline_failed(&mut self);\n}\n";
    assert_eq!(
        declaration(src, "offline_failed"),
        "fn offline_failed(&mut self);"
    );
}
