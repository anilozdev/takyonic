# takyonic-storage

Storage engine of Takyonic: CRC32-protected write-ahead log, memtable, zone-map SSTables, compaction and MVCC snapshot isolation. It has no knowledge of the query language.

This crate is part of [Takyonic](https://github.com/anilozdev/takyonic), a pure-Rust hybrid database engine with zero third-party dependencies and `#![forbid(unsafe_code)]` on default builds. See the [project README](https://github.com/anilozdev/takyonic#readme) for architecture, usage and the roadmap.

## License

Licensed under either of the Apache License, Version 2.0 or the MIT license, at your option.
