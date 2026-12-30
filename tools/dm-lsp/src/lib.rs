//! Standalone DreamMaker Language Server (`dmrun-lsp`), Debug Adapter (`dmrun-dap`),
//! and unified AI Agent MCP Server (`dmrun-lsp --mcp`).

pub mod atelier_rpc;
pub mod checker;
pub mod code_actions;
pub mod dap;
pub mod engine_source;
pub mod features;
pub mod formatter;
pub mod hierarchy;
pub mod lsp;
pub mod mcp;
pub mod rpc;
pub mod workspace;
