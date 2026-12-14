//! Keeps `llms.txt` aligned with the runnable examples.

#[test]
fn llms_txt_embeds_the_example_sources() {
    let llms = include_str!("../../llms.txt");
    for (name, source) in [
        ("embed.rs", include_str!("../examples/embed.rs")),
        ("transaction.rs", include_str!("../examples/transaction.rs")),
        ("pgwire.rs", include_str!("../examples/pgwire.rs")),
    ] {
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
        "https://docs.rs/takyonic-core/1.0.0/takyonic_core/",
        "https://docs.rs/takyonic-storage/1.0.0/takyonic_storage/",
        "https://docs.rs/takyonic-index/1.0.0/takyonic_index/",
        "https://docs.rs/takyonic-query/1.0.0/takyonic_query/",
        "https://docs.rs/takyonic-net/1.0.0/takyonic_net/",
    ] {
        assert!(llms.contains(url), "llms.txt is missing {url}");
    }
}
