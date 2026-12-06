//! The tiny-tracker test host: a toy tracker (items with `item.create`,
//! `item.update`, `item.link` and `item.cancel`) behind mws-mcp, over stdio.
//! An in-memory atomic journal and in-memory holds; everything is lost at
//! exit. For trying the tools from an MCP client and for FlynnOS's tests.
//!
//! Run it with `cargo run -p mws-mcp --example tiny_tracker`, and send each
//! call's identity in `_meta`: `{"io.mws/principal": {"agent": "a", "session": "s1"}}`.

mod tracker;

use mws_mcp::MwsServer;
use rmcp::ServiceExt;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (engine, items) = tracker::engine();
    let server = MwsServer::new(engine)
        .with_server_info("mws-tiny-tracker", env!("CARGO_PKG_VERSION"))
        .with_tool(tracker::ItemGet(items))?;
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
