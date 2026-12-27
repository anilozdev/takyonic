//! Keeps `llms.txt` aligned with the runnable examples.

/// Git on Windows may check sources out with CRLF. Compare the logical text.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[test]
fn llms_txt_embeds_the_example_sources() {
    let llms = normalize_newlines(include_str!("../../llms.txt"));
    for (name, source) in [
        ("embed.rs", include_str!("../examples/embed.rs")),
        ("transaction.rs", include_str!("../examples/transaction.rs")),
        ("savepoint.rs", include_str!("../examples/savepoint.rs")),
        ("on_conflict.rs", include_str!("../examples/on_conflict.rs")),
        ("pgwire.rs", include_str!("../examples/pgwire.rs")),
    ] {
        let source = normalize_newlines(source);
        let fence = format!("```rust\n{source}```");
        assert!(
            llms.contains(&fence),
            "llms.txt is missing the {name} snippet"
        );
        let url =
            format!("https://github.com/anilozdev/takyonic/blob/main/takyonic-net/examples/{name}");
        assert!(llms.contains(&url), "llms.txt is missing {url}");
    }

    for url in [
        "https://github.com/anilozdev/takyonic/blob/main/README.md",
        "https://github.com/anilozdev/takyonic/blob/main/CHANGELOG.md",
        "https://github.com/anilozdev/takyonic/blob/main/AGENTS.md",
        "https://github.com/anilozdev/takyonic/blob/main/ROADMAP.md",
        "https://docs.rs/takyonic-core/latest/takyonic_core/",
        "https://docs.rs/takyonic-storage/latest/takyonic_storage/",
        "https://docs.rs/takyonic-index/latest/takyonic_index/",
        "https://docs.rs/takyonic-query/latest/takyonic_query/",
        "https://docs.rs/takyonic-net/latest/takyonic_net/",
    ] {
        assert!(llms.contains(url), "llms.txt is missing {url}");
    }
}
