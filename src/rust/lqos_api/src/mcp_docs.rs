//! The MCP section of this node's API documentation.
//!
//! The served OpenAPI document and the committed `openapi.json` regenerated
//! from it are built from the constants the MCP server itself uses: the mount,
//! the instructions string and the tool table ([`MCP_INSTRUCTIONS`] is what
//! `lqos_mcp` answers with), so the document cannot list a tool the server does
//! not serve or quote instructions it does not send. The manual page is
//! handwritten; the tests below compare it against the same constants.

use std::fmt::Write as _;
use std::sync::LazyLock;

use crate::web::API_MOUNT_PREFIX;

/// The MCP mount on this node's listener, derived from the API mount.
///
/// The daemon mounts the MCP service beside `/api/v3`, so the path is
/// `/api/v3/mcp`; deriving it keeps the two from drifting apart.
pub static MCP_MOUNT: LazyLock<String> =
    LazyLock::new(|| format!("{API_MOUNT_PREFIX}/mcp"));

/// The heading the MCP section starts with.
///
/// The document tests use it to separate the API's own prose from the section
/// (whose pinned instructions name Insight by product design).
pub const SECTION_HEADING: &str = "## Model Context Protocol (MCP)";

/// The only OAuth scope the MCP authorization server issues.
pub const MCP_OAUTH_SCOPE: &str = "libreqos.read";

/// The instructions the MCP server returns from `initialize`.
///
/// The server (`lqos_mcp`) re-exports this constant, and its test pins the exact
/// wording: a change here is a product change.
pub const MCP_INSTRUCTIONS: &str = "LibreQoS reports network performance now and in the very recent past. These tools are read-only. Use identify to resolve ambiguous circuit or site names, and ask the user when multiple candidates remain. Long-term trends and historical analysis belong to Insight. Missing or unavailable measurements do not mean zero.";

/// One read-only MCP tool: its wire name and the purpose the docs print.
pub struct McpToolDoc {
    /// The tool's `name` on the wire.
    pub name: &'static str,
    /// One line saying what the tool answers, in operator terms.
    pub purpose: &'static str,
}

/// The nine read-only tools, in the order the server declares them.
///
/// This is the single tool list: the docs table is rendered from it, and the
/// MCP client test asserts the server's catalogue equals it.
pub const MCP_TOOL_NAMES: &[McpToolDoc] = &[
    McpToolDoc {
        name: "libreqos_identify",
        purpose: "Resolve a circuit id, a site id or name, or an IP address to ranked candidates.",
    },
    McpToolDoc {
        name: "libreqos_status",
        purpose: "Health, throughput, system and active-user snapshot.",
    },
    McpToolDoc {
        name: "libreqos_throughput",
        purpose: "Current bits and packets per second, down and up.",
    },
    McpToolDoc {
        name: "libreqos_circuit",
        purpose: "Current metrics for one circuit by circuit id.",
    },
    McpToolDoc {
        name: "libreqos_site",
        purpose: "Current network-map entries for one site or node by name.",
    },
    McpToolDoc {
        name: "libreqos_network_map",
        purpose: "The full current network map with its live rates.",
    },
    McpToolDoc {
        name: "libreqos_rtt_histogram",
        purpose: "RTT histogram of very recent circuit measurements.",
    },
    McpToolDoc {
        name: "libreqos_retransmits",
        purpose: "Aggregate TCP retransmit summary and packet counts.",
    },
    McpToolDoc {
        name: "libreqos_ethernet_caps",
        purpose: "Circuits and topology nodes whose Ethernet speed caps their shaped rate.",
    },
];

/// The RFC 9728 well-known prefix every protected-resource metadata path starts
/// with.
///
/// The daemon serves the bare prefix as an alias (MCP clients differ on which
/// form they try first), so it is a constant here rather than a second literal
/// in the router that mounts the suffixed form.
pub const PROTECTED_RESOURCE_METADATA_PREFIX: &str = "/.well-known/oauth-protected-resource";

/// The OAuth protected-resource metadata path for the MCP mount.
pub fn protected_resource_metadata_path() -> String {
    format!(
        "{PROTECTED_RESOURCE_METADATA_PREFIX}{}",
        MCP_MOUNT.as_str()
    )
}

/// The MCP section as CommonMark, for the OpenAPI `info.description`.
///
/// Swagger UI renders that field as markdown, so this text is both the docs
/// page's MCP section and the same prose the manual page carries.
pub fn markdown_section() -> String {
    let mut section = String::new();
    let _ = writeln!(section, "{SECTION_HEADING}\n");
    section.push_str(
        "This node also serves a read-only [Model Context Protocol](https://modelcontextprotocol.io/) \
         server, on the same listener as this API. It exposes the node's current measurements as \
         tools a client can call; nothing here writes, reloads or changes shaping.\n\n",
    );
    let _ = writeln!(
        section,
        "- **Endpoint:** `{}` — streamable HTTP (`POST` for messages, `GET` for the server \
         stream, `DELETE` to end a session).",
        MCP_MOUNT.as_str()
    );
    section.push_str(
        "- **Local API key:** send a key from Local API Keys as `x-bearer: <key>` or \
         `Authorization: Bearer <key>`.\n",
    );
    let _ = writeln!(
        section,
        "- **OAuth:** when the node's `lqos.conf` carries `[mcp_oauth]`, a client can authorize \
         instead. Protected-resource metadata is at `{}`; the only scope is `{MCP_OAUTH_SCOPE}`; \
         the browser signs in with one of the node's own web accounts. Access tokens live in the \
         daemon's memory, so a restart requires authorizing again.",
        protected_resource_metadata_path()
    );
    section.push_str("\nThe server sends these instructions from `initialize`:\n\n");
    let _ = writeln!(section, "> {MCP_INSTRUCTIONS}");
    section.push_str(
        "\nEvery tool is read-only. They report what the node measures **now and in the very \
         recent past**; long-term trends and historical analysis belong to Insight. A measurement \
         the node cannot produce is an error, never a zero.\n\n",
    );
    section.push_str("| Tool | Purpose |\n|---|---|\n");
    for tool in MCP_TOOL_NAMES {
        let _ = writeln!(section, "| `{}` | {} |", tool.name, tool.purpose);
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use utoipa::OpenApi as _;

    /// The manual page, included at compile time so it cannot fall out of step
    /// with the constants the server uses.
    const MANUAL: &str = include_str!("../manual/src/mcp.md");

    #[test]
    fn the_mount_is_derived_from_the_api_mount() {
        assert_eq!(MCP_MOUNT.as_str(), format!("{API_MOUNT_PREFIX}/mcp"));
        assert_eq!(MCP_MOUNT.as_str(), "/api/v3/mcp");
        assert_eq!(
            protected_resource_metadata_path(),
            "/.well-known/oauth-protected-resource/api/v3/mcp"
        );
    }

    /// The document the node serves carries the section, every fact in it is
    /// present, and every tool in the table is a tool the server serves.
    #[test]
    fn the_served_document_carries_the_mcp_section() {
        let document = crate::ApiDoc::openapi();
        let description = document
            .info
            .description
            .expect("the document carries an info description");
        assert_eq!(MCP_TOOL_NAMES.len(), 9, "nine read-only tools");
        for needle in [
            MCP_MOUNT.as_str(),
            MCP_INSTRUCTIONS,
            MCP_OAUTH_SCOPE,
            PROTECTED_RESOURCE_METADATA_PREFIX,
            "x-bearer",
            "Authorization: Bearer",
        ] {
            assert!(
                description.contains(needle),
                "the served description must carry {needle:?}"
            );
        }
        for tool in MCP_TOOL_NAMES {
            assert!(
                description.contains(tool.name),
                "the served description must list {}",
                tool.name
            );
        }
    }

    /// Wording retired with the standalone service's licence model. Keep in
    /// step with `web::tests::RETIRED_WORDING`; `insight` is deliberately
    /// absent because this section names Insight as the long-term product.
    const RETIRED_MCP_PROSE_WORDING: &[&str] = &[
        "license key",
        "licence key",
        "license is invalid",
        "not checked",
        "policy denies",
        "entitlement",
        "all rights reserved",
        "bfnightly",
        "1,000",
    ];

    /// The hand-written MCP prose carries none of the retired wording. The
    /// quoted `MCP_INSTRUCTIONS` block is removed first: it names Insight by
    /// product design, and the one remaining product mention is pinned below.
    #[test]
    fn the_mcp_prose_carries_no_retired_wording() {
        let prose = markdown_section().replace(&format!("> {MCP_INSTRUCTIONS}"), "");
        let lowered = prose.to_lowercase();
        for retired in RETIRED_MCP_PROSE_WORDING {
            assert!(
                !lowered.contains(retired),
                "the MCP section still carries retired wording {retired:?}: {prose}"
            );
        }
        assert_eq!(
            lowered.matches("insight").count(),
            1,
            "the MCP section may name Insight exactly once, as the long-term product: {prose}"
        );
    }

    /// The manual page repeats the same mount, instructions, scope and tool
    /// names; the include is the check, so a renamed tool fails the build.
    #[test]
    fn the_manual_page_carries_the_same_facts() {
        let metadata_path = protected_resource_metadata_path();
        for needle in [
            MCP_MOUNT.as_str(),
            MCP_INSTRUCTIONS,
            MCP_OAUTH_SCOPE,
            metadata_path.as_str(),
            "http://127.0.0.1:9123/api/v3/mcp",
            "[mcp_oauth]",
            "x-bearer",
            "Authorization: Bearer",
        ] {
            assert!(
                MANUAL.contains(needle),
                "the manual page must carry {needle:?}"
            );
        }
        for tool in MCP_TOOL_NAMES {
            assert!(
                MANUAL.contains(tool.name),
                "the manual page must list {}",
                tool.name
            );
        }
    }
}
