//! Needs `redis-server` installed. Why: #255.

// Each test binary compiles this module and uses a different subset.
#![allow(dead_code)]

pub mod mock_lmstudio;
pub mod fixture_port;
pub mod fixture_reaper;
pub mod harness;
