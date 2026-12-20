//! Import resolution — resolves import specifiers to file paths.
//!
//! TypeScript and JavaScript use deterministic tsconfig + workspace resolution.
//! Other languages use the suffix-index resolver.

pub mod helpers;
pub mod suffix;
pub mod tsconfig;
