pub mod helpers;

// Auto-generated at compile time from src/server/routes/*.rs by build.rs
include!(concat!(env!("OUT_DIR"), "/routes_registry.rs"));
