# tree-sitter-vue (vendored)

Generated parser and external scanner for Vue single-file components, compiled into the
binary by `sentrux-core/build.rs` when the `bundled-grammars` feature is enabled.

- Source: https://github.com/tree-sitter-grammars/tree-sitter-vue
- Commit: `ce8011a414fdf8091f4e4071752efc376f4afb08` (ABI 15)
- License: MIT, see `LICENSE`
- Files: `src/parser.c`, `src/scanner.c`, `src/tag.h`, `src/tree_sitter/*.h`, unmodified

The `tree-sitter-vue` crate on crates.io comes from a different, unmaintained grammar, so
the sources are vendored. To update, copy the same files from a newer commit, change the
commit above and run `cargo test --features bundled-grammars`.
