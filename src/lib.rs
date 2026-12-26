//! SpaceGrove: a very fast disk space analyzer.
//!
//! [`scan::scan`] returns a [`tree::Tree`]; [`view`], [`filter`], [`treemap`] and [`csv`] answer
//! questions about it, and the front ends (terminal, command line, window, web) show it.

pub mod csv;
pub mod filter;
pub mod ops;
pub mod scan;
pub mod tree;
pub mod treemap;
pub mod view;
pub mod volumes;
