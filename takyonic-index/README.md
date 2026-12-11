# takyonic-index

Index layer of Takyonic: secondary indexes, graph edge prefixes, HNSW vector search and BM25 full-text search built on `takyonic-core` and `takyonic-storage`. The optional `simd` feature enables vectorized kernels.

This crate is part of [Takyonic](https://github.com/anilozdev/takyonic), a pure-Rust hybrid database engine with zero third-party dependencies and `#![forbid(unsafe_code)]` on default builds. See the [project README](https://github.com/anilozdev/takyonic#readme) for architecture, usage and the roadmap.

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
