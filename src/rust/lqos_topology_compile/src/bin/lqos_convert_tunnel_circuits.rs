//! lqos-74t.207.5: one-shot converter from the retired `tunnel_circuits.json`
//! to `libreqos_network.json` (match mode `vxlan+ip`).
//!
//! Usage: `lqos_convert_tunnel_circuits <tunnel_circuits.json> [--out <path>]`
//! (default output: stdout).
//!
//! Each `parent_site` becomes a site node, each entry a circuit (commit = ceil =
//! the plan) keyed by its VNI. VLAN matching is retired, so the old `vlan` is
//! NOT carried: the output lists every circuit with an EMPTY `prefixes` list and
//! the converter exits 2 to say "add each subscriber's IPs/CIDRs before
//! installing" — the reader rejects an empty `prefixes` list, so an unedited
//! conversion can never be installed by accident.

use lqos_config::TunnelCircuitsFile;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn convert(file: &TunnelCircuitsFile) -> Value {
    let mut sites: BTreeMap<String, String> = BTreeMap::new();
    for entry in &file.circuits {
        sites.entry(entry.parent_site.clone()).or_insert_with(|| {
            entry
                .site_display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| entry.parent_site.clone())
        });
    }
    let topology: Vec<Value> = sites
        .iter()
        .map(|(id, name)| json!({ "id": id, "type": "site", "name": name }))
        .collect();
    let circuits: Vec<Value> = file
        .circuits
        .iter()
        .map(|entry| {
            let mut circuit = json!({
                "id": entry.subscriber_id,
                "parent": entry.parent_site,
                "plan": {
                    "commit_down_mbps": entry.plan_down_mbps as f64,
                    "commit_up_mbps": entry.plan_up_mbps as f64,
                    "ceil_down_mbps": entry.plan_down_mbps as f64,
                    "ceil_up_mbps": entry.plan_up_mbps as f64,
                },
                "match": { "vni": entry.vni, "prefixes": [] },
            });
            if let Some(name) = entry.display_name.as_ref().filter(|n| !n.trim().is_empty()) {
                circuit["display_name"] = json!(name);
            }
            circuit
        })
        .collect();
    json!({
        "schema_version": 2,
        "match": { "mode": "vxlan+ip" },
        "topology": topology,
        "circuits": circuits,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(input) = args.first() else {
        eprintln!("usage: lqos_convert_tunnel_circuits <tunnel_circuits.json> [--out <path>]");
        std::process::exit(64);
    };
    let out = args
        .iter()
        .position(|arg| arg == "--out")
        .and_then(|index| args.get(index + 1));
    let raw = match std::fs::read(input) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("cannot read {input}: {error}");
            std::process::exit(66);
        }
    };
    let file = match TunnelCircuitsFile::parse_and_validate(&raw) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("{input} is not a valid tunnel_circuits.json: {error}");
            std::process::exit(65);
        }
    };
    let text = serde_json::to_string_pretty(&convert(&file)).expect("serializable");
    match out {
        Some(path) => {
            if let Err(error) = std::fs::write(path, format!("{text}\n")) {
                eprintln!("cannot write {path}: {error}");
                std::process::exit(73);
            }
        }
        None => println!("{text}"),
    }
    eprintln!(
        "converted {} circuit(s) in {} site(s). VLAN matching is retired: add each \
         subscriber's IPs/CIDRs to match.prefixes (in the web editor or by hand) before \
         installing the file as libreqos_network.json.",
        file.circuits.len(),
        file.site_names().len()
    );
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::convert;
    use lqos_config::TunnelCircuitsFile;

    #[test]
    fn sites_and_circuits_carry_over_with_empty_prefixes() {
        let raw = br#"{
            "schema_version": 1,
            "circuits": [
                { "vni": 14400, "vlan": 400, "subscriber_id": "unit-1000", "display_name": "Unit 1000",
                  "parent_site": "demo-lab", "site_display_name": "Demo Lab",
                  "plan_down_mbps": 100, "plan_up_mbps": 50 },
                { "vni": 14401, "vlan": 401, "subscriber_id": "unit-1001",
                  "parent_site": "demo-lab", "plan_down_mbps": 200, "plan_up_mbps": 20 }
            ]
        }"#;
        let file = TunnelCircuitsFile::parse_and_validate(raw).unwrap();
        let out = convert(&file);
        assert_eq!(out["match"]["mode"], "vxlan+ip");
        assert_eq!(out["topology"].as_array().unwrap().len(), 1);
        assert_eq!(out["topology"][0]["name"], "Demo Lab");
        let first = &out["circuits"][0];
        assert_eq!(first["id"], "unit-1000");
        assert_eq!(first["display_name"], "Unit 1000");
        assert_eq!(first["match"]["vni"], 14400);
        assert!(first["match"].get("vlan").is_none(), "VLAN matching is retired");
        assert_eq!(first["plan"]["ceil_up_mbps"], 50.0);
        // An unedited conversion must not install: empty prefixes are rejected.
        let text = serde_json::to_string(&out).unwrap();
        assert!(crate::parse(&text).is_err());
        // Once prefixes are added it is a valid vxlan+ip world.
        let mut edited = out.clone();
        edited["circuits"][0]["match"]["prefixes"] = serde_json::json!(["10.1.1.0/24"]);
        edited["circuits"][1]["match"]["prefixes"] = serde_json::json!(["10.1.2.0/24"]);
        assert!(crate::parse(&serde_json::to_string(&edited).unwrap()).is_ok());
    }
}

#[cfg(test)]
fn parse(text: &str) -> Result<(), String> {
    lqos_topology_compile::parse_libreqos_network(text)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
