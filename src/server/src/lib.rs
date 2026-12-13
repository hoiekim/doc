//! The doc server.
//!
//! It serves the HTTP API (`docs/api.md`) and the WebSocket protocol, and is
//! tested from outside by the API suite (`src/api-tests`), which pins its
//! observable behaviour. `common` ports the parts of the web app's
//! `src/client/common` the server uses; where a comment in `common` speaks of
//! "the original" or "the TypeScript", it means that code, and `tests/` holds
//! the ports to it.

pub mod alarm;
pub mod app;
pub mod auth;
pub mod auth_client;
pub mod bases;
pub mod common;
pub mod config;
pub mod content;
pub mod db;
pub mod duplicate;
pub mod emails;
pub mod export;
pub mod files;
pub mod http;
pub mod jsutil;
pub mod logger;
pub mod mail;
pub mod mcp;
pub mod notifications;
pub mod pages;
pub mod permissions;
pub mod ratelimit;
pub mod realtime;
pub mod routes;
pub mod schema;
pub mod search;
pub mod shares;
pub mod smtp;
pub mod spaces;
pub mod sso;
pub mod static_files;
pub mod storage;
pub mod storage_s3;
pub mod users;
pub mod validate;
pub mod zip;
