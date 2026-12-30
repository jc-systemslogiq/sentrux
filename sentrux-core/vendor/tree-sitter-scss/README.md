# tree-sitter-scss (vendored)

Generated parser and external scanner for SCSS, compiled into the binary by
`sentrux-core/build.rs` when the `bundled-grammars` feature is enabled.

- Source: https://github.com/tree-sitter-grammars/tree-sitter-scss
- Commit: `d7154f38270e84ed90ab269a14168a1386af525b` (ABI 14)
- License: MIT, see `LICENSE`
- Files: `src/parser.c`, `src/scanner.c`, `src/tree_sitter/*.h`, unmodified

The `tree-sitter-scss` crate on crates.io (1.0.0) has the same parser, but it depends on an
open-ended range of the `tree-sitter` crate and exports that crate's `Language` type, so it can
pull in a second, incompatible runtime. To update, copy the same files from a newer commit,
change the commit above and run `cargo test --features bundled-grammars`.
