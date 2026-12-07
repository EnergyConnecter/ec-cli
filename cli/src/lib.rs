//! `ec_core`: the Energy Connect public-API client behind the `ec` binary, driven by the
//! shared tool catalog (`backend/agent-tools/tools.json`). `prepare` and `execute` take a
//! tool name and JSON arguments, so `ec mcp` can reuse them with no command-line tree.

pub mod catalog;
// Private: `client::send` sends any prepared request, so exposing it would let a caller send a
// confirm tool's write without `execute` and its token check.
pub(crate) mod client;
pub mod confirm;
pub mod credentials;
pub mod exec;
pub mod mcp;
pub mod request;
pub mod schema;
pub mod text;

pub use exec::{execute, prepare, Ctx, ErrorKind, ExecError, Timeouts, ToolOutput};
pub use request::{new_idempotency_key, validate_idempotency_key, PreparedRequest};
