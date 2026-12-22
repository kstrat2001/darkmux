//! The agentic bug crawler: `plan` turns a materialized workspace into work units and `unit_step`
//! dispatches them. Runs as `darkmux mission launch crawl`. Why: #1959, #2301.

pub mod plan;

mod semver;

pub mod plan_step;

pub mod plan_sites_step;

pub mod unit_step;
