//! goodshed keeps the code of functions and hands it out by its digest. The
//! [design](https://marshalyard.github.io/docs/design/goodshed.html) says why it is as it is.

pub mod access;
pub mod clean;
pub mod config;
pub mod image;
pub mod metrics;
pub mod name;
pub mod send;
pub mod server;
pub mod space;
pub mod store;
pub mod upload;
