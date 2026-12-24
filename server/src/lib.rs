//! FileTagSystem server library. `main.rs` wires configuration and starts the
//! HTTP server; everything else lives here so it can be tested directly.
//!
//! Layering (no cycles): `models`/`error` → `crypto`/`tls`/`config` → `db` →
//! `disk` → `storage`/`perm`/`catalog`/`tags`/`search`/`auth`/`ingest`/
//! `transcode`/`bundle` → `pdf` → `api` → `serve`.

pub mod api;
pub mod audit;
pub mod auth;
pub mod bundle;
pub mod catalog;
pub mod clock;
pub mod config;
pub mod crypto;
pub mod database;
pub mod db;
pub mod disk;
pub mod error;
pub mod ingest;
pub mod maintenance;
pub mod models;
pub mod pdf;
pub mod perm;
pub mod ratelimit;
pub mod relink;
pub mod search;
pub mod serve;
pub mod storage;
pub mod tags;
pub mod text;
pub mod thumbnail;
pub mod tls;
pub mod transcode;
