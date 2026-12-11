# takyonic-query

Query layer of Takyonic: a Pratt parser for TQL and PostgreSQL-style SQL, the AST, a cost-based planner and a register-based bytecode VM. The optional `simd` feature enables vectorized execution.

This crate is part of [Takyonic](https://github.com/anilozdev/takyonic), a pure-Rust hybrid database engine with zero third-party dependencies and `#![forbid(unsafe_code)]` on default builds. See the [project README](https://github.com/anilozdev/takyonic#readme) for architecture, usage and the roadmap.

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
