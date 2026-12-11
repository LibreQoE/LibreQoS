//! `GET /identify`: rank the node's circuits and sites for a free-text query.
//!
//! Two daemon-owned inputs answer the question. The shaped-device snapshot is
//! the circuit catalog the shaper itself uses — circuit id, display name, hash
//! and IP prefixes — and the operator view's flat node list is the logical site
//! and AP directory. `lqosd` hands both over through
//! [`ApiState::identify_inventory`]; this module reads no config, no CSV and no
//! artifact of its own, so the ranking is pure and a test ranks a supplied
//! inventory without a running node.
//!
//! A hash is a join convenience, never an identity: it is the signed `i64` the
//! build's standard hasher produces, so it is NOT stable across Rust releases.
//! `id` is authoritative — persist an id, never a hash.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::net::IpAddr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use lqos_config::{ConfigShapedDevices, ShapedDevice};
use lqos_utils::{XdpIpAddress, hash_to_i64, normalize_circuit_id_key};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::ApiState;

/// Characters a name prefix or substring match requires.
///
/// A two-character query matches most of a real catalog, which is a list, not a
/// ranking; those tiers start at three. Exact tiers are unaffected.
const MIN_NAME_MATCH_CHARS: usize = 3;

/// Longest accepted query, in Unicode scalar values.
const MAX_QUERY_CHARS: usize = 256;

/// Candidates returned when the request names no `limit`.
const DEFAULT_LIMIT: u32 = 20;

/// Largest `limit` a request may name.
const MAX_LIMIT: u32 = 50;

/// One ranked circuit or site.
#[derive(Serialize, ToSchema, Debug, PartialEq, Eq)]
pub struct IdentifyMatch {
    /// `circuit` or `site`.
    #[serde(rename = "type")]
    pub match_type: String,
    /// The circuit id, or the site's stable node id.
    pub id: String,
    /// Signed hash of the id, for joining against a hash-keyed surface. Not
    /// stable across builds and not an identity: use `id`.
    pub hash: i64,
    /// The display name.
    pub name: String,
    /// Why the row matched, best tier first: `circuit_id`, `site_id`, `ip`,
    /// `name`, `name_prefix` or `name_substring`.
    #[serde(rename = "match")]
    pub match_kind: String,
}

/// The daemon-owned inventory `/identify` searches.
///
/// The daemon assembles it from the inputs it already runs: the shaped-device
/// snapshot the dataplane shapes from, and the operator view it publishes.
pub struct IdentifyInventory {
    /// The circuit catalog, including the IP prefixes the exact-IP tier
    /// resolves by longest-prefix match.
    pub circuits: Arc<ConfigShapedDevices>,
    /// Logical sites and APs from the operator view, already free of the
    /// synthetic root. A node the view published without a stable id is
    /// identified by its display name.
    pub sites: Vec<IdentifySite>,
}

/// One logical site or access point, as the operator view publishes it.
pub struct IdentifySite {
    /// The operator view's stable node id (`libreqos:…:node:…`), when the
    /// source supplied one.
    pub id: String,
    /// The deduped display name.
    pub name: String,
}

/// The request parameters of `GET /identify`.
#[derive(Deserialize)]
pub struct IdentifyQuery {
    /// The free-text query: a circuit id, an IP address, or a name fragment.
    query: Option<String>,
    /// Maximum candidates to return, 1..=50 (default 20).
    limit: Option<u32>,
}

#[utoipa::path(
    get,
    path = "/identify",
    summary = "Rank circuits and sites for a free-text query",
    description = "Resolve a free-text string to ranked circuit and site candidates. The tiers are, best first: an exact circuit id (case- and surrounding-whitespace-insensitive), an exact site id (the stable node id an earlier call returned; the same normalization), an exact IP address resolved by longest-prefix match against the shaped devices, an exact display name, a display-name prefix, and a display-name substring (the last two need at least three characters; names compare Unicode-lowercased). Every candidate appears once, at its best tier, and ties break on the folded name, then the type, then the id, so the answer never depends on the order the catalog happens to be stored in. A circuit carried under two differently-cased ids is two candidates. `hash` is a signed 64-bit join convenience taken from the circuit catalog (a site hashes its stable node id); it is not stable across builds and `id` is authoritative. An empty or not-yet-loaded inventory answers an empty list; unreadable backing data answers 500 rather than a fabricated empty list.",
    responses(
        (status = 200, description = "Ranked candidates, best match first; an empty array when nothing matches.", body = Vec<IdentifyMatch>),
        (status = 400, description = "Return 400 Bad Request when the query is empty or longer than 256 characters, or the limit is outside 1..=50.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the inventory cannot be read.", body = String),
    ),
    tag = "Topology & Files",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("query" = String, Query, description = "Circuit id, site id, IP address, or display-name fragment to rank.", example = "tower"),
        ("limit" = Option<u32>, Query, description = "Maximum candidates to return, 1..=50. Defaults to 20.", example = 20, minimum = 1, maximum = 50),
    ),
)]
pub async fn identify(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<IdentifyQuery>,
) -> Result<Json<Vec<IdentifyMatch>>, (StatusCode, String)> {
    let query = params.query.unwrap_or_default();
    let query = query.trim();
    if query.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "query must not be empty".to_string(),
        ));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("query must be at most {MAX_QUERY_CHARS} characters"),
        ));
    }
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("limit must be in 1..={MAX_LIMIT}"),
        ));
    }

    // The daemon's callback reaches the filesystem (its config, then the operator
    // view it parses), so it runs on the blocking pool rather than stalling a
    // runtime worker: the MCP tool that shares this handler is client-repeatable.
    // Both a failed load and a failed task answer 500 — never an empty ranking.
    let loader = Arc::clone(&state);
    let loaded = tokio::task::spawn_blocking(move || loader.identify_inventory())
        .await
        .map_err(|join_error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Identify inventory unavailable: the loader failed: {join_error}"),
            )
        })?;
    let inventory = loaded.map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Identify inventory unavailable: {err}"),
        )
    })?;

    Ok(Json(rank(&inventory, query, limit as usize)))
}

/// The tiers, best first. The variant order IS the ranking contract.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchTier {
    CircuitId,
    SiteId,
    Ip,
    Name,
    NamePrefix,
    NameSubstring,
}

impl MatchTier {
    /// The tier as the wire names it.
    fn label(self) -> &'static str {
        match self {
            Self::CircuitId => "circuit_id",
            Self::SiteId => "site_id",
            Self::Ip => "ip",
            Self::Name => "name",
            Self::NamePrefix => "name_prefix",
            Self::NameSubstring => "name_substring",
        }
    }
}

/// The query, folded once for every tier that compares it.
struct FoldedQuery {
    /// The whole query, Unicode-lowercased, for the name tiers.
    folded: String,
    /// [`normalize_circuit_id_key`]'s spelling, for both exact-id tiers: a
    /// circuit id and a site's stable node id compare the same way.
    canonical: String,
    /// The circuit an IP query resolves to by longest-prefix match.
    ip_circuit: Option<String>,
    /// Whether the query is long enough to prefix- or substring-match.
    matches_name_fragments: bool,
}

impl FoldedQuery {
    fn new(query: &str, circuits: &ConfigShapedDevices) -> Self {
        let folded = query.to_lowercase();
        let matches_name_fragments = folded.chars().count() >= MIN_NAME_MATCH_CHARS;
        let ip_circuit = query
            .parse::<IpAddr>()
            .ok()
            .and_then(|ip| circuits.get_circuit_id_and_name_from_ip(&XdpIpAddress::from(ip)))
            .map(|(circuit_id, _name)| circuit_id);
        Self {
            canonical: normalize_circuit_id_key(query),
            ip_circuit,
            matches_name_fragments,
            folded,
        }
    }

    /// The best name tier `folded_name` matches at, exact tiers first.
    fn name_tier(&self, folded_name: &str) -> Option<MatchTier> {
        if folded_name == self.folded {
            return Some(MatchTier::Name);
        }
        if !self.matches_name_fragments {
            return None;
        }
        if folded_name.starts_with(&self.folded) {
            return Some(MatchTier::NamePrefix);
        }
        folded_name
            .contains(&self.folded)
            .then_some(MatchTier::NameSubstring)
    }
}

/// One candidate after de-duplication, with the tier it matched at.
struct Candidate {
    tier: MatchTier,
    /// The wire value: `circuit` or `site`.
    match_type: &'static str,
    id: String,
    name: String,
    folded_name: String,
    hash: i64,
}

impl Candidate {
    /// Whether this candidate outranks `other` when both describe the same
    /// `(type, id)`: the better tier wins, then the smaller folded name.
    fn outranks(&self, other: &Self) -> bool {
        (self.tier, &self.folded_name) < (other.tier, &other.folded_name)
    }

    /// The candidate's tie-break key: tier, folded name, type, id.
    fn rank_key(&self) -> (MatchTier, &str, &str, &str) {
        (
            self.tier,
            self.folded_name.as_str(),
            self.match_type,
            self.id.as_str(),
        )
    }

    fn into_match(self) -> IdentifyMatch {
        IdentifyMatch {
            match_type: self.match_type.to_string(),
            id: self.id,
            hash: self.hash,
            name: self.name,
            match_kind: self.tier.label().to_string(),
        }
    }
}

/// Ranks `inventory` against `query`, best tier first, at most `limit` rows.
///
/// Pure: the caller supplies the inventory. Two inputs with the same contents
/// and a different row order produce the same answer, because every choice
/// (a circuit's display name, a de-duplication winner, the final order) is made
/// on values, never on position.
fn rank(inventory: &IdentifyInventory, query: &str, limit: usize) -> Vec<IdentifyMatch> {
    let folded = FoldedQuery::new(query, &inventory.circuits);

    // `(type, id)` is a candidate's identity. Two circuit ids that differ only
    // in case normalize to one key but stay two identities, so neither is lost.
    let mut candidates: BTreeMap<(&'static str, String), Candidate> = BTreeMap::new();
    for circuit in circuit_candidates(&inventory.circuits) {
        let Some(tier) = circuit.tier(&folded) else {
            continue;
        };
        insert(
            &mut candidates,
            Candidate {
                tier,
                match_type: "circuit",
                id: circuit.id,
                name: circuit.name,
                folded_name: circuit.folded_name,
                hash: circuit.hash,
            },
        );
    }
    for site in &inventory.sites {
        let site = SiteCandidate::from_site(site);
        let Some(tier) = site.tier(&folded) else {
            continue;
        };
        insert(
            &mut candidates,
            Candidate {
                tier,
                match_type: "site",
                id: site.identity,
                name: site.name,
                folded_name: site.folded_name,
                hash: site.hash,
            },
        );
    }

    let mut ranked: Vec<Candidate> = candidates.into_values().collect();
    ranked.sort_by(|a, b| a.rank_key().cmp(&b.rank_key()));
    ranked
        .into_iter()
        .take(limit)
        .map(Candidate::into_match)
        .collect()
}

/// Adds `candidate`, keeping the better one when its `(type, id)` is claimed.
fn insert(candidates: &mut BTreeMap<(&'static str, String), Candidate>, candidate: Candidate) {
    match candidates.entry((candidate.match_type, candidate.id.clone())) {
        Entry::Vacant(slot) => {
            slot.insert(candidate);
        }
        Entry::Occupied(mut slot) => {
            // The same site id can arrive twice from a malformed operator view;
            // the answer keeps the better-ranked copy instead of both.
            if candidate.outranks(slot.get()) {
                slot.insert(candidate);
            }
        }
    }
}

/// A circuit as the ranking sees it: one row per circuit id, however many
/// devices it carries.
struct CircuitCandidate {
    id: String,
    name: String,
    folded_name: String,
    hash: i64,
}

impl CircuitCandidate {
    /// The best tier this circuit matches at, or `None`.
    fn tier(&self, query: &FoldedQuery) -> Option<MatchTier> {
        if normalize_circuit_id_key(&self.id) == query.canonical {
            return Some(MatchTier::CircuitId);
        }
        if query.ip_circuit.as_deref() == Some(self.id.as_str()) {
            return Some(MatchTier::Ip);
        }
        query.name_tier(&self.folded_name)
    }
}

/// Collapses the catalog's device rows into one candidate per circuit id.
fn circuit_candidates(circuits: &ConfigShapedDevices) -> Vec<CircuitCandidate> {
    let mut by_id: BTreeMap<String, CircuitCandidate> = BTreeMap::new();
    for device in &circuits.devices {
        if device.circuit_id.trim().is_empty() {
            continue;
        }
        let folded_name = device.circuit_name.to_lowercase();
        match by_id.entry(device.circuit_id.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(CircuitCandidate {
                    id: device.circuit_id.clone(),
                    name: device.circuit_name.clone(),
                    folded_name,
                    hash: circuit_hash(device),
                });
            }
            Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                // Rows for one circuit id normally agree on the name. When they
                // do not, the smallest folded name wins so the answer does not
                // depend on CSV row order.
                if (&folded_name, &device.circuit_name) < (&existing.folded_name, &existing.name) {
                    existing.name = device.circuit_name.clone();
                    existing.folded_name = folded_name;
                }
                if existing.hash == 0 {
                    existing.hash = circuit_hash(device);
                }
            }
        }
    }
    by_id.into_values().collect()
}

/// A circuit's hash, for a client that already joins on hashes.
///
/// The catalog's own `circuit_hash` is derived from the circuit id, so it is
/// the same value on every row of the circuit. A snapshot that never refreshed
/// its hashes (the deserialization path skips them) falls back to the hash the
/// id produces, which is what `refresh_hashes` would have written.
fn circuit_hash(device: &ShapedDevice) -> i64 {
    if device.circuit_hash != 0 {
        device.circuit_hash
    } else {
        hash_to_i64(&device.circuit_id)
    }
}

/// A site as the ranking sees it, with its identity resolved.
struct SiteCandidate {
    /// The stable node id, or the display name when the view published no id.
    identity: String,
    /// The folded stable node id, when the view published one. `None` keeps a
    /// nameless site out of the exact-id tier, so its name still matches at the
    /// name tiers only.
    folded_id: Option<String>,
    name: String,
    folded_name: String,
    hash: i64,
}

impl SiteCandidate {
    fn from_site(site: &IdentifySite) -> Self {
        let id = site.id.trim();
        let name = site.name.trim().to_string();
        let identity = if id.is_empty() {
            name.clone()
        } else {
            id.to_string()
        };
        Self {
            hash: hash_to_i64(&identity),
            folded_id: (!id.is_empty()).then(|| normalize_circuit_id_key(id)),
            folded_name: name.to_lowercase(),
            identity,
            name,
        }
    }

    /// The best tier this site matches at: its stable id first, then the name
    /// tiers.
    fn tier(&self, query: &FoldedQuery) -> Option<MatchTier> {
        if self.folded_id.as_deref() == Some(query.canonical.as_str()) {
            return Some(MatchTier::SiteId);
        }
        query.name_tier(&self.folded_name)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    /// A device row: one circuit member with the given IPv4 prefixes.
    fn device(circuit_id: &str, circuit_name: &str, ipv4: &[(&str, u32)]) -> ShapedDevice {
        ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: circuit_name.to_string(),
            ipv4: ipv4
                .iter()
                .map(|(ip, prefix)| (ip.parse::<Ipv4Addr>().expect("test IPv4"), *prefix))
                .collect(),
            ..ShapedDevice::default()
        }
    }

    /// An inventory over the given device rows and `(id, name)` sites.
    fn inventory(devices: Vec<ShapedDevice>, sites: &[(&str, &str)]) -> IdentifyInventory {
        let mut circuits = ConfigShapedDevices::default();
        circuits.replace_with_new_data(devices);
        IdentifyInventory {
            circuits: Arc::new(circuits),
            sites: sites
                .iter()
                .map(|(id, name)| IdentifySite {
                    id: id.to_string(),
                    name: name.to_string(),
                })
                .collect(),
        }
    }

    /// `(type, id, tier)` per row: what the ranking decided, without the
    /// hashes that carry no ordering meaning.
    fn shape(matches: &[IdentifyMatch]) -> Vec<(&str, &str, &str)> {
        matches
            .iter()
            .map(|row| {
                (
                    row.match_type.as_str(),
                    row.id.as_str(),
                    row.match_kind.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn ranking_does_not_depend_on_row_order() {
        let devices = vec![
            device("circ-b", "Tower B", &[("10.0.0.0", 24)]),
            device("circ-a", "Tower A", &[("10.0.1.0", 24)]),
            // A second row for circ-a: the circuit is one candidate.
            device("circ-a", "Tower A", &[]),
            device("circ-c", "North Tower", &[]),
        ];
        let sites = [
            ("libreqos:test:node:1", "Tower A"),
            ("libreqos:test:node:2", "Tower Z"),
        ];
        let forward = inventory(devices.clone(), &sites);

        let mut reversed = devices;
        reversed.reverse();
        let mut reversed_sites = sites;
        reversed_sites.reverse();
        let backward = inventory(reversed, &reversed_sites);

        for query in ["Tower", "tower a", "circ-a", "10.0.1.9"] {
            assert_eq!(
                rank(&forward, query, 20),
                rank(&backward, query, 20),
                "{query:?} must rank identical inventories identically"
            );
        }
    }

    #[test]
    fn tiers_rank_id_then_ip_then_exact_name_then_prefix_then_substring() {
        let inventory = inventory(
            vec![
                device("circ-a", "North Ridge", &[]),
                device("circ-b", "Northern Line", &[]),
                device("circ-c", "Far North Link", &[]),
                device("circ-ip", "Uplink", &[("10.9.8.0", 24)]),
            ],
            &[("libreqos:test:node:1", "north")],
        );

        // One query exercises three tiers: the site's name IS the query, both
        // "North…" names prefix it (folded order: "north ridge" < "northern
        // line"), and "Far North Link" only contains it.
        assert_eq!(
            shape(&rank(&inventory, "north", 20)),
            vec![
                ("site", "libreqos:test:node:1", "name"),
                ("circuit", "circ-a", "name_prefix"),
                ("circuit", "circ-b", "name_prefix"),
                ("circuit", "circ-c", "name_substring"),
            ]
        );
        assert_eq!(
            shape(&rank(&inventory, "circ-ip", 20)),
            vec![("circuit", "circ-ip", "circuit_id")]
        );
        // The longest-prefix match answers the member's address, not a text hit.
        assert_eq!(
            shape(&rank(&inventory, "10.9.8.200", 20)),
            vec![("circuit", "circ-ip", "ip")]
        );
    }

    #[test]
    fn a_short_query_only_matches_exact_tiers() {
        let inventory = inventory(
            vec![
                device("ab", "ab", &[]),
                device("abc", "abc", &[]),
                device("circ-xyz", "zzab", &[]),
            ],
            &[],
        );

        // "ab" is an exact id and an exact name, and too short to be a prefix or
        // a substring: the two fragment tiers are closed.
        assert_eq!(
            shape(&rank(&inventory, "ab", 20)),
            vec![("circuit", "ab", "circuit_id")]
        );
        // Three characters reopen the fragment tiers.
        assert_eq!(
            shape(&rank(&inventory, "abc", 20)),
            vec![("circuit", "abc", "circuit_id")]
        );
        // A two-character fragment below the minimum matches nothing, while the
        // same name's three-character fragment is a substring hit.
        assert!(rank(&inventory, "za", 20).is_empty());
        assert_eq!(
            shape(&rank(&inventory, "zab", 20)),
            vec![("circuit", "circ-xyz", "name_substring")]
        );
    }

    #[test]
    fn case_colliding_circuit_ids_are_two_candidates() {
        let inventory = inventory(
            vec![
                device("ACME-1", "Acme One", &[]),
                device("acme-1", "Acme Two", &[]),
            ],
            &[],
        );

        let matches = rank(&inventory, "acme-1", 20);
        assert_eq!(
            shape(&matches),
            vec![
                ("circuit", "ACME-1", "circuit_id"),
                ("circuit", "acme-1", "circuit_id"),
            ],
            "one normalized key must not swallow a differently-cased circuit id"
        );
        assert_eq!(matches[0].hash, hash_to_i64("ACME-1"));
        assert_eq!(matches[1].hash, hash_to_i64("acme-1"));
    }

    #[test]
    fn a_name_shared_by_a_circuit_and_a_site_returns_both() {
        let inventory = inventory(
            vec![device("circ-1", "Tower A", &[])],
            &[("libreqos:test:node:9", "Tower A")],
        );

        assert_eq!(
            shape(&rank(&inventory, "tower a", 20)),
            vec![
                ("circuit", "circ-1", "name"),
                ("site", "libreqos:test:node:9", "name"),
            ],
            "the type is the first tie-break after the folded name"
        );
    }

    #[test]
    fn duplicate_rows_collapse_and_limit_truncates() {
        let inventory = inventory(
            vec![
                device("circ-1", "Tower One", &[("10.1.0.1", 32)]),
                device("circ-1", "Tower One", &[("10.1.0.2", 32)]),
                device("circ-2", "Tower Two", &[]),
                device("circ-3", "Tower Three", &[]),
            ],
            &[],
        );

        assert_eq!(
            shape(&rank(&inventory, "Tower", 20)),
            vec![
                ("circuit", "circ-1", "name_prefix"),
                ("circuit", "circ-3", "name_prefix"),
                ("circuit", "circ-2", "name_prefix"),
            ],
            "two device rows are one circuit"
        );
        assert_eq!(
            shape(&rank(&inventory, "Tower", 2)),
            vec![
                ("circuit", "circ-1", "name_prefix"),
                ("circuit", "circ-3", "name_prefix"),
            ],
            "the limit applies after de-duplication, not before"
        );
    }

    #[test]
    fn a_circuit_keeps_the_catalogs_hash() {
        let mut circuits = ConfigShapedDevices::default();
        circuits.replace_with_new_data(vec![device("circ-1", "Tower One", &[])]);
        let catalog_hash = circuits.devices[0].circuit_hash;
        assert_eq!(catalog_hash, hash_to_i64("circ-1"));

        // A snapshot that never refreshed its hashes carries zero, which is the
        // one case the id's own hash stands in for.
        circuits.devices[0].circuit_hash = 0;
        let inventory = IdentifyInventory {
            circuits: Arc::new(circuits),
            sites: Vec::new(),
        };
        assert_eq!(rank(&inventory, "circ-1", 20)[0].hash, catalog_hash);
    }

    #[test]
    fn a_site_hashes_its_stable_id() {
        let inventory = inventory(
            Vec::new(),
            &[(
                "libreqos:legacy-network-json:node:fc12ff8270a70366",
                "Tower A",
            )],
        );

        let matches = rank(&inventory, "Tower A", 20);
        assert_eq!(
            matches[0].hash,
            hash_to_i64("libreqos:legacy-network-json:node:fc12ff8270a70366")
        );
        assert_eq!(
            matches[0].id,
            "libreqos:legacy-network-json:node:fc12ff8270a70366"
        );
    }

    #[test]
    fn a_site_resolves_by_its_stable_id() {
        let site_id = "libreqos:test:node:7";
        let inventory = inventory(Vec::new(), &[(site_id, "Ridge Site")]);

        let matches = rank(&inventory, site_id, 20);
        assert_eq!(shape(&matches), vec![("site", site_id, "site_id")]);
        assert_eq!(matches[0].hash, hash_to_i64(site_id));

        // The id tier trims and ASCII-lowercases, the same rule a circuit id
        // follows, so a client can paste back any spelling it was given.
        for variant in ["  LIBREQOS:TEST:NODE:7  ", "Libreqos:Test:Node:7"] {
            assert_eq!(
                shape(&rank(&inventory, variant, 20)),
                vec![("site", site_id, "site_id")],
                "{variant:?} must resolve the site id"
            );
        }
    }

    #[test]
    fn a_site_id_outranks_a_name_that_starts_with_it() {
        let inventory = inventory(
            Vec::new(),
            &[
                ("libreqos:test:node:7", "Ridge Site"),
                ("libreqos:test:node:8", "libreqos:test:node:7 uplink"),
            ],
        );

        assert_eq!(
            shape(&rank(&inventory, "libreqos:test:node:7", 20)),
            vec![
                ("site", "libreqos:test:node:7", "site_id"),
                ("site", "libreqos:test:node:8", "name_prefix"),
            ],
            "the exact id must outrank another node whose name merely starts with it"
        );
    }

    #[test]
    fn an_unknown_site_id_answers_nothing() {
        let inventory = inventory(Vec::new(), &[("libreqos:test:node:7", "Ridge Site")]);

        assert!(rank(&inventory, "libreqos:test:node:99", 20).is_empty());
    }

    #[test]
    fn a_site_without_a_stable_id_is_identified_by_its_name() {
        let inventory = inventory(Vec::new(), &[("", "Tower A")]);

        let matches = rank(&inventory, "Tower A", 20);
        assert_eq!(matches[0].id, "Tower A");
        assert_eq!(matches[0].hash, hash_to_i64("Tower A"));
    }

    #[test]
    fn nothing_matching_answers_an_empty_list() {
        let inventory = inventory(vec![device("circ-1", "Tower One", &[])], &[]);
        assert!(rank(&inventory, "no-such-thing", 20).is_empty());
    }
}
