//! Shared types used by `chocofactoryd` and `choco`: `Event`, DB models,
//! workflow definition types. Populated incrementally by later tickets
//! (see .agents/ChocoFactory/04-plan.md).

pub mod context;
pub mod context_tool;
pub mod daemon_lock;
pub mod duration;
pub mod mcp;
pub mod models;
pub mod paths;
pub mod plan_launchers;
pub mod plans;
pub mod version;
