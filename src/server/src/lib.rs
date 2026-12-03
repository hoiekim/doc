//! The doc server.
//!
//! It serves the HTTP API (`docs/api.md`) and the WebSocket protocol, and is
//! tested from outside by the API suite (`src/api-tests`). It was written as
//! a file-by-file port of a TypeScript server for Bun, and its modules keep
//! the names of those files. Where a comment here speaks of "the original" or
//! "the TypeScript" of a server module, it means that implementation, whose
//! observable behaviour the API suite pins. `common` ports the parts of the
//! web app's `src/client/common` the server uses; `tests/` holds them to that
//! TypeScript.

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
pub mod notifications;
pub mod pages;
pub mod permissions;
pub mod ratelimit;
pub mod realtime;
pub mod routes;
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
