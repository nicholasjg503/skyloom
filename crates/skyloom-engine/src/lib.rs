//! A fast drone-mapping pipeline: photos in, georeferenced map products out.
#![allow(clippy::needless_range_loop)]
pub mod bundle;
pub mod features;
pub mod geometry;
pub mod image;
pub mod matching;
pub mod sfm;
pub mod pipeline;
pub mod dense;
pub mod dem;
pub mod ortho;
pub mod output;
