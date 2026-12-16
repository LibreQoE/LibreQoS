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
pub static MCP_MOUNT: LazyLock<String> = LazyLock::new(|| format!("{API_MOUNT_PREFIX}/mcp"));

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
pub const MCP_INSTRUCTIONS: &str = "LibreQoS reports network performance now and in the very recent past. Its measurement tools are read-only; libreqos_submit_suggestion sends a user-directed anonymous suggestion to the Insight team and reads or writes no account data. Use identify to resolve ambiguous circuit or site names, and ask the user when multiple candidates remain. Long-term trends and historical analysis belong to Insight. Missing or unavailable measurements do not mean zero.";

/// One MCP tool: its wire name and the purpose the docs print.
pub struct McpToolDoc {
    /// The tool's `name` on the wire.
    pub name: &'static str,
    /// One line saying what the tool answers, in operator terms.
    pub purpose: &'static str,
}

/// The twenty tools, in the order the server declares them.
///
/// This is the single tool list: the docs table is rendered from it, and the
/// MCP client test asserts the server's catalogue equals it. All but the last
/// are read-only measurement tools; `libreqos_submit_suggestion` sends a
/// user-directed anonymous suggestion to the Insight team.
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
    McpToolDoc {
        name: "libreqos_executive_summary",
        purpose: "Executive dashboard: catalog counts, the current global heatmap and QoO, top ASNs and oversubscribed sites.",
    },
    McpToolDoc {
        name: "libreqos_executive_heatmap",
        purpose: "One page of per-entity executive history for one metric and one entity kind.",
    },
    McpToolDoc {
        name: "libreqos_executive_leaderboard",
        purpose: "One page of one executive ranking: worst sites by RTT, oversubscribed sites, upgrade candidates or top ASNs.",
    },
    McpToolDoc {
        name: "libreqos_network_topology",
        purpose: "The current resolved topology with each node's parents, attachments and saved override.",
    },
    McpToolDoc {
        name: "libreqos_circuit_ancestors",
        purpose: "One circuit's current effective parent chain up to the synthetic root.",
    },
    McpToolDoc {
        name: "libreqos_tree_circuits",
        purpose: "The circuits attached to one tree node, with their current live rates.",
    },
    McpToolDoc {
        name: "libreqos_circuits_live",
        purpose: "Current live metrics for a batch of up to 250 circuit ids.",
    },
    McpToolDoc {
        name: "libreqos_circuit_activity",
        purpose: "One circuit's current live flows or its top autonomous systems.",
    },
    McpToolDoc {
        name: "libreqos_virtual_lanes",
        purpose: "The current ACM virtual-lane fleet: active lanes, shared nodes, overrides and impact.",
    },
    McpToolDoc {
        name: "libreqos_impact",
        purpose: "The current fleet Shaping Impact: KPIs, CAKE tins, QoO and protected subscribers.",
    },
    McpToolDoc {
        name: "libreqos_submit_suggestion",
        purpose: "Send an anonymous suggestion or feedback message to the Insight team; reads or writes no account data.",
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
    format!("{PROTECTED_RESOURCE_METADATA_PREFIX}{}", MCP_MOUNT.as_str())
}

/// The MCP section as CommonMark, for the OpenAPI `info.description`.
///
/// Swagger UI renders that field as markdown, so this text is both the docs
/// page's MCP section and the same prose the manual page carries.
pub fn markdown_section() -> String {
    let mut section = String::new();
    let _ = writeln!(section, "{SECTION_HEADING}\n");
    section.push_str(
        "This node also serves a [Model Context Protocol](https://modelcontextprotocol.io/) \
         server, on the same listener as this API. It exposes the node's current measurements as \
         tools a client can call, plus one tool that sends a user-directed anonymous suggestion; \
         nothing here writes, reloads or changes this node's shaping or account data.\n\n",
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
        "\nEvery measurement tool is read-only. They report what the node measures **now and in \
         the very recent past**; long-term trends and historical analysis belong to Insight. A \
         measurement the node cannot produce is an error, never a zero. The one non-measurement \
         tool, `libreqos_submit_suggestion`, sends a user-directed anonymous suggestion and reads \
         or writes no account data.\n\n",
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
        assert_eq!(MCP_TOOL_NAMES.len(), 20, "twenty MCP tools");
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
    /// product design, and the remaining two product mentions are pinned below
    /// (historical-analysis destination and suggestion destination).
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
            2,
            "the MCP section may name Insight only as the historical product and the suggestion destination: {prose}"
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

#[cfg(test)]
mod manual_parity {
    use std::path::{Path, PathBuf};

    use utoipa::OpenApi as _;

    /// The manual's schema directory and its table of contents.
    fn manual_paths() -> (PathBuf, PathBuf) {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/manual/src"));
        (root.join("endpoints/schemas"), root.join("SUMMARY.md"))
    }

    /// Published components that predate this manual page set and still have no
    /// page of their own.
    ///
    /// A ratchet, not an exemption: the test below compares the gap EXACTLY, so a
    /// new unpaged schema fails, and so does paging one of these without removing
    /// it from the list. The list is the CPU & Workers, bridge-placement, ACM and
    /// version-inventory families, all documented on `/cpu_workers` before this
    /// page set existed.
    const KNOWN_UNPAGED: &[&str] = &[
        "AutobalanceSection",
        "BridgeSection",
        "CircuitAcm",
        "CircuitAcmClass",
        "CircuitAcmDirection",
        "CircuitOwner",
        "CircuitRollupTransit",
        "CpuTopologySection",
        "CpuUsageRow",
        "CpuUsageSection",
        "CpuWorkersResponse",
        "DataplaneVersion",
        "DeferredMaintenanceSection",
        "LibreqosVersion",
        "LqosApiVersion",
        "LqosdVersion",
        "MoveRow",
        "MovesSection",
        "NodeOwners",
        "OwnershipSection",
        "QooDataTransit",
        "WorkerCounters",
        "WorkerRow",
        "WorkersSection",
    ];

    /// Schema pages that outlived the component they described. Also a ratchet.
    ///
    /// `LibreQoSConfig` is linked from the configuration endpoints' response
    /// text but is not a component of the served document, so the page is kept
    /// for the links that reach it rather than deleted.
    const KNOWN_ORPHANS: &[&str] = &["LibreQoSConfig"];

    /// Every component the served document publishes has a schema page, and every
    /// schema page is linked from the manual's summary.
    ///
    /// The generated document and the MCP catalogue are both drift-tested; this is
    /// the same guarantee for the hand-written pages, so a new `ToSchema` type
    /// cannot ship with working JSON and no page a reader can find.
    #[test]
    fn every_published_schema_has_a_linked_manual_page() {
        let (schemas, summary_path) = manual_paths();
        let summary = std::fs::read_to_string(&summary_path)
            .unwrap_or_else(|err| panic!("read {}: {err}", summary_path.display()));

        let document = crate::ApiDoc::openapi();
        let components = document
            .components
            .expect("the document carries components")
            .schemas;
        assert!(
            components.len() > 100,
            "the document publishes the whole schema set: {}",
            components.len()
        );

        let mut missing_pages: Vec<String> = Vec::new();
        let mut missing_links: Vec<String> = Vec::new();
        for name in components.keys() {
            if !schemas.join(format!("{name}.md")).is_file() {
                missing_pages.push(name.clone());
                continue;
            }
            if !summary.contains(&format!("(./endpoints/schemas/{name}.md)")) {
                missing_links.push(name.clone());
            }
        }
        missing_pages.sort();

        let mut expected: Vec<String> = KNOWN_UNPAGED
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        expected.sort();
        assert_eq!(
            missing_pages, expected,
            "a newly published schema needs a page (and a paid debt needs its entry removed)"
        );
        assert!(
            missing_links.is_empty(),
            "these schema pages are not linked from SUMMARY.md: {missing_links:?}"
        );
    }

    /// Every page in the schema directory either describes a published component
    /// or is one of the pinned leftovers: a renamed or deleted type may not leave
    /// an orphan behind unnoticed.
    #[test]
    fn every_manual_schema_page_describes_a_published_component() {
        let (schemas, summary_path) = manual_paths();
        let summary = std::fs::read_to_string(&summary_path)
            .unwrap_or_else(|err| panic!("read {}: {err}", summary_path.display()));
        let document = crate::ApiDoc::openapi();
        let components = document
            .components
            .expect("the document carries components")
            .schemas;

        let entries = std::fs::read_dir(&schemas)
            .unwrap_or_else(|err| panic!("read {}: {err}", schemas.display()));
        let mut orphans: Vec<String> = Vec::new();
        for entry in entries {
            let path = entry.expect("read a schema page entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .expect("a schema page has a UTF-8 stem");
            if stem == "intro" {
                continue;
            }
            assert!(
                summary.contains(&format!("(./endpoints/schemas/{stem}.md)")),
                "{} is not linked from SUMMARY.md",
                path.display()
            );
            if !components.contains_key(stem) {
                orphans.push(stem.to_string());
            }
        }
        orphans.sort();
        let mut expected: Vec<String> = KNOWN_ORPHANS
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        expected.sort();
        assert_eq!(
            orphans, expected,
            "a schema page for a type the API no longer publishes must be deleted or pinned"
        );
    }
}
