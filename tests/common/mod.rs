//! Shared pieces of the integration tests and `examples/panbench.rs`: a pty to
//! run a program on, a fake graphics terminal to run it against, and generated
//! documents to open.

#![allow(dead_code)] // each user takes a different subset

pub mod driver;
pub mod faketerm;
pub mod fixtures;
pub mod pty;
