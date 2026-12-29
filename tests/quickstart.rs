//! Keep the copyable program and the Cargo example in sync on every platform.

#[test]
fn guide_contains_the_runnable_example() {
    // A Windows checkout can use CRLF even when the packaged sources use LF.
    let guide = include_str!("../QUICKSTART.md").replace("\r\n", "\n");
    let example = include_str!("../examples/quickstart.rs").replace("\r\n", "\n");
    let block = format!("```rust,no_run\n{}\n```", example.trim_end());
    assert!(
        guide.contains(&block),
        "Update QUICKSTART.md and examples/quickstart.rs together"
    );
}
