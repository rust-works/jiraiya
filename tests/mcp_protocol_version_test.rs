//! MCP protocol version negotiation (issue #221).
//!
//! These tests serve `JiraiyaServer` on one end of an in-memory duplex and
//! speak raw JSON-RPC lines on the other, so they see exactly the version the
//! server puts on the wire. A generic rmcp client would negotiate for them and
//! hide the answer.

#![cfg(feature = "mcp")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use rmcp::service::ServiceExt;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

use jiraiya::mcp::JiraiyaServer;

/// The newest revision that still has an `initialize` handshake in rmcp 3.12.
const NEWEST_WITH_INITIALIZE: &str = "2025-11-25";

/// A raw JSON-RPC connection to a `JiraiyaServer`.
struct Connection {
    writer: tokio::io::WriteHalf<DuplexStream>,
    lines: Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
}

impl Connection {
    fn open() -> Self {
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            // The handshake may legitimately fail in some tests; the server
            // task ends either way when the client half is dropped.
            if let Ok(service) = JiraiyaServer::new().serve(server_transport).await {
                let _ = service.waiting().await;
            }
        });
        let (reader, writer) = tokio::io::split(client_transport);
        Self {
            writer,
            lines: BufReader::new(reader).lines(),
        }
    }

    async fn send(&mut self, message: &Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    /// Reads messages until the response to request `id` arrives.
    async fn response(&mut self, id: u64) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("server closed the stream before responding");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == id {
                    return message;
                }
            }
        })
        .await
        .expect("timed out waiting for the server's response")
    }
}

/// Sends `initialize` asking for `requested` and returns the version the
/// server answers with.
async fn negotiated_version(requested: &str) -> String {
    let mut connection = Connection::open();
    connection
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": requested,
                "capabilities": {},
                "clientInfo": {"name": "protocol-version-test", "version": "0.0.0"}
            }
        }))
        .await;
    let response = connection.response(1).await;
    response["result"]["protocolVersion"]
        .as_str()
        .unwrap_or_else(|| panic!("no protocolVersion in {response}"))
        .to_string()
}

#[tokio::test]
async fn initialize_echoes_the_newest_handshake_version() {
    assert_eq!(
        negotiated_version(NEWEST_WITH_INITIALIZE).await,
        NEWEST_WITH_INITIALIZE
    );
}

#[tokio::test]
async fn initialize_echoes_an_older_supported_version() {
    assert_eq!(negotiated_version("2024-11-05").await, "2024-11-05");
}

/// 2026-07-28 has no `initialize` handshake, so the server answers with the
/// newest version that has one, not the oldest it knows.
#[tokio::test]
async fn initialize_for_a_version_without_handshake_falls_back_to_the_newest() {
    assert_eq!(
        negotiated_version("2026-07-28").await,
        NEWEST_WITH_INITIALIZE
    );
}

#[tokio::test]
async fn initialize_for_an_unknown_future_version_falls_back_to_the_newest() {
    assert_eq!(
        negotiated_version("2099-01-01").await,
        NEWEST_WITH_INITIALIZE
    );
}

/// From 2026-07-28 each request names its own protocol version in `_meta`,
/// with no `initialize` first.
#[tokio::test]
async fn stateless_request_without_initialize_is_served() {
    let mut connection = Connection::open();
    connection
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "protocol-version-test",
                        "version": "0.0.0"
                    }
                }
            }
        }))
        .await;
    let response = connection.response(7).await;
    assert!(response.get("error").is_none(), "{response}");
    let tools = response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {response}"));
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "atlassian_auth_status"),
        "{response}"
    );
}
