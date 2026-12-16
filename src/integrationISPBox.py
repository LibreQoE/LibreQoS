#!/usr/bin/env python3
"""
ISPBox → LibreQoS integration
Reads sites, access points and circuits from the ISPBox LibreQoS export.
"""
from pythonCheck import checkPythonVersion
checkPythonVersion()

from liblqos_python import (
    exclude_sites,
    integration_common_use_mikrotik_ipv6,
    ispbox_api_key,
    ispbox_api_url,
    ispbox_timeout_secs,
)

import json
import logging
from typing import Dict, List, Optional, Set, Tuple
from urllib.parse import urlparse

import requests
from requests.adapters import HTTPAdapter
from urllib3.util.retry import Retry

from integrationCommon import NetworkGraph, NetworkNode, NodeType, apply_client_bandwidth_multiplier

LOG = logging.getLogger("ispbox_integration")


def _validate_api_url(api_url: str) -> str:
    cleaned = str(api_url or "").strip()
    parsed = urlparse(cleaned)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError("ISPBox API URL must be a valid http:// or https:// URL")
    return cleaned


def _build_session() -> requests.Session:
    retry = Retry(
        total=3,
        backoff_factor=1,
        status_forcelist=[429, 500, 502, 503, 504],
        allowed_methods=["GET"],
    )
    adapter = HTTPAdapter(max_retries=retry)

    session = requests.Session()
    api_key = str(ispbox_api_key() or "").strip()
    if api_key:
        session.headers.update({"Authorization": f"Bearer {api_key}"})
    session.mount("http://", adapter)
    session.mount("https://", adapter)
    return session


def fetch_ispbox_data() -> Tuple[List[dict], List[dict]]:
    api_url = _validate_api_url(ispbox_api_url())
    timeout = max(5, int(ispbox_timeout_secs()))

    with _build_session() as session:
        response = session.get(api_url, timeout=timeout)
        response.raise_for_status()
        payload = response.json()

    if not isinstance(payload, dict):
        raise ValueError(f"ISPBox export must be a JSON object, got {type(payload).__name__}")

    raw_nodes = payload.get("nodes")
    raw_circuits = payload.get("circuits")
    if raw_nodes is None:
        raw_nodes = []
    if raw_circuits is None:
        raw_circuits = []
    if not isinstance(raw_nodes, list) or not isinstance(raw_circuits, list):
        raise ValueError("ISPBox export 'nodes' and 'circuits' fields must be JSON arrays")

    nodes = [item for item in raw_nodes if isinstance(item, dict)]
    circuits = [item for item in raw_circuits if isinstance(item, dict)]
    LOG.info("[ISPBox] Fetched %d nodes and %d circuits", len(nodes), len(circuits))
    return nodes, circuits


def _positive_rate(value) -> Optional[float]:
    try:
        rate = float(value)
    except (TypeError, ValueError):
        return None
    if rate <= 0:
        return None
    return rate


def _node_rate(value) -> Optional[float]:
    return _positive_rate(value)


def _circuit_rate(value) -> Optional[float]:
    rate = _positive_rate(value)
    if rate is None:
        return None
    return apply_client_bandwidth_multiplier(rate)


def _ip_list(values) -> List[str]:
    if values in (None, ""):
        return []
    if isinstance(values, (list, tuple, set)):
        parts = values
    else:
        parts = str(values).split(",")
    result: List[str] = []
    seen: Set[str] = set()
    for value in parts:
        entry = str(value).strip()
        if entry and entry not in seen:
            seen.add(entry)
            result.append(entry)
    return result


def _optional_str(value) -> Optional[str]:
    if value is None:
        return None
    text = str(value).strip()
    return text or None


def _build_exclusion_set(nodes: List[dict]) -> Set[str]:
    # exclude_sites matches node names; everything below an excluded node goes too.
    names = {entry.lower().strip() for entry in exclude_sites() if entry}
    excluded = {
        str(node.get("id") or "").strip()
        for node in nodes
        if str(node.get("name") or "").lower().strip() in names
    }
    excluded.discard("")
    changed = True
    while changed:
        changed = False
        for node in nodes:
            node_id = str(node.get("id") or "").strip()
            parent_id = str(node.get("parent_id") or "").strip()
            if node_id and node_id not in excluded and parent_id in excluded:
                excluded.add(node_id)
                changed = True
    return excluded


def _order_nodes_topologically(nodes: List[dict], excluded: Set[str]) -> List[dict]:
    """Return valid non-excluded nodes with parents ordered before children."""
    by_id: Dict[str, dict] = {}
    order: List[str] = []
    for node in nodes:
        node_id = str(node.get("id") or "").strip()
        if not node_id or node_id in excluded:
            continue
        if node_id in by_id:
            LOG.warning("[ISPBox] Skipping duplicate node id %s", node_id)
            continue
        by_id[node_id] = node
        order.append(node_id)

    # Prefer sites before access points when parents are otherwise independent.
    order.sort(key=lambda nid: 0 if by_id[nid].get("type") == "site" else 1)

    ordered: List[dict] = []
    state: Dict[str, int] = {}  # 1 = visiting, 2 = visited

    def visit(nid: str) -> None:
        if state.get(nid) == 2:
            return
        if state.get(nid) == 1:
            LOG.warning("[ISPBox] Detected parent cycle involving node %s", nid)
            return
        state[nid] = 1
        parent_id = str(by_id[nid].get("parent_id") or "").strip()
        if parent_id and parent_id != nid and parent_id in by_id:
            visit(parent_id)
        state[nid] = 2
        ordered.append(by_id[nid])

    for nid in order:
        visit(nid)
    return ordered


def createShaper() -> NetworkGraph:
    LOG.info("[ISPBox] Starting sync")
    if integration_common_use_mikrotik_ipv6():
        LOG.info("[ISPBox] Mikrotik IPv6 enrichment enabled")
    nodes, circuits = fetch_ispbox_data()
    excluded = _build_exclusion_set(nodes)
    net = NetworkGraph()
    added: Set[str] = set()

    for node in _order_nodes_topologically(nodes, excluded):
        node_id = str(node.get("id") or "").strip()
        parent_id = str(node.get("parent_id") or "").strip()
        graph_node = NetworkNode(
            id=node_id,
            displayName=str(node.get("name") or node_id),
            type=NodeType.ap if node.get("type") == "ap" else NodeType.site,
            parentId=parent_id if parent_id in added else "",
            download=_node_rate(node.get("download_mbps")),
            upload=_node_rate(node.get("upload_mbps")),
            networkJsonId=node_id,
            latitude=node.get("latitude"),
            longitude=node.get("longitude"),
        )
        net.addRawNode(graph_node)
        added.add(node_id)

        mgmt_ip = _optional_str(node.get("mgmt_ip"))
        vendor_hint = _optional_str(node.get("vendor") or node.get("vendor_hint"))
        model = _optional_str(node.get("model"))
        family_hint = _optional_str(node.get("family_hint"))
        if any((mgmt_ip, vendor_hint, model, family_hint)):
            net.attachDeviceRef(
                graph_node,
                mgmt_ip=mgmt_ip,
                vendor_hint=vendor_hint,
                model=model,
                family_hint=family_hint,
            )

    seen_circuits: Set[str] = set()
    skipped_missing_id = 0
    for circuit in circuits:
        circuit_id = str(circuit.get("circuit_id") or "").strip()
        if not circuit_id:
            skipped_missing_id += 1
            continue
        if circuit_id in seen_circuits:
            LOG.warning("[ISPBox] Skipping duplicate circuit_id %s", circuit_id)
            continue

        parent_id = str(circuit.get("parent_node_id") or "").strip()
        if parent_id in excluded:
            continue

        download = _circuit_rate(circuit.get("download_mbps"))
        upload = _circuit_rate(circuit.get("upload_mbps"))
        if download is None or upload is None:
            LOG.warning("[ISPBox] Skipping circuit %s: no plan rate", circuit_id)
            continue

        # Customers on a dynamic pool have no address while they are offline.
        ipv4 = _ip_list(circuit.get("ipv4"))
        ipv6 = _ip_list(circuit.get("ipv6"))
        if not ipv4 and not ipv6:
            continue

        seen_circuits.add(circuit_id)
        name = str(circuit.get("name") or circuit_id)
        customer_name = str(circuit.get("client_name") or name)
        net.addRawNode(
            NetworkNode(
                id=circuit_id,
                displayName=name,
                type=NodeType.client,
                parentId=parent_id if parent_id in added else "",
                address=str(circuit.get("address") or ""),
                customerName=customer_name,
                download=download,
                upload=upload,
            )
        )
        net.addRawNode(
            NetworkNode(
                id=f"{circuit_id}_device",
                displayName=f"{name}_device",
                type=NodeType.device,
                parentId=circuit_id,
                mac=str(circuit.get("mac") or "").strip(),
                ipv4=ipv4,
                ipv6=ipv6,
            )
        )

    if skipped_missing_id:
        LOG.warning("[ISPBox] Skipped %d circuit(s) without circuit_id", skipped_missing_id)

    LOG.info("[ISPBox] Built graph with %d nodes", len(net.nodes))
    net.prepareTree()
    if integration_common_use_mikrotik_ipv6() and isinstance(net.ipv4ToIPv6, str):
        try:
            net.ipv4ToIPv6 = json.loads(net.ipv4ToIPv6)
        except json.JSONDecodeError as err:
            LOG.warning("[ISPBox] Unable to parse Mikrotik IPv6 map: %s", err)

    net.materializeCompiledTopology("python/ispbox", "full")
    LOG.info("[ISPBox] Topology import artifacts updated")
    for error in net.getErrors():
        LOG.error("[ISPBox] %s", error)
    return net


def importFromISPBox() -> None:
    try:
        createShaper()
    except Exception:
        LOG.exception("[ISPBox] Import failed")
        raise


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    importFromISPBox()
