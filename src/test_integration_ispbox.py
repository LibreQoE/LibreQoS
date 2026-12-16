import sys
import types
import unittest
from unittest.mock import MagicMock, patch


WRITTEN_TOPOLOGIES = []


def install_ispbox_stubs():
    lqlib = types.ModuleType("liblqos_python")
    lqlib.allowed_subnets = lambda: ["0.0.0.0/0", "::/0"]
    lqlib.ignore_subnets = lambda: []
    lqlib.generated_pn_download_mbps = lambda: 1000
    lqlib.generated_pn_upload_mbps = lambda: 1000
    lqlib.circuit_name_use_address = lambda: False
    lqlib.upstream_bandwidth_capacity_download_mbps = lambda: 10000
    lqlib.upstream_bandwidth_capacity_upload_mbps = lambda: 10000
    lqlib.find_ipv6_using_mikrotik = lambda: False
    lqlib.integration_common_use_mikrotik_ipv6 = lambda: False
    lqlib.exclude_sites = lambda: []
    lqlib.bandwidth_overhead_factor = lambda: 1.0
    lqlib.committed_bandwidth_multiplier = lambda: 1.0
    lqlib.exception_cpes = lambda: []
    lqlib.promote_to_root_list = lambda: []
    lqlib.client_bandwidth_multiplier = lambda: 1.0
    lqlib.write_compiled_topology_from_python_graph_payload = (
        lambda *args, **kwargs: WRITTEN_TOPOLOGIES.append(args)
    )
    lqlib.get_libreqos_directory = lambda: "/tmp/libreqos"  # nosec B108
    lqlib.ispbox_api_url = lambda: "https://example.ispbox.net/api/v1/libreqos"
    lqlib.ispbox_api_key = lambda: "test-key"
    lqlib.ispbox_timeout_secs = lambda: 30
    sys.modules["liblqos_python"] = lqlib


install_ispbox_stubs()
sys.modules.pop("integrationCommon", None)
sys.modules.pop("integrationISPBox", None)

import integrationISPBox


SAMPLE_EXPORT = {
    "nodes": [
        {
            "id": "ispbox:site:1",
            "name": "Hill Site",
            "type": "site",
            "parent_id": None,
            "download_mbps": 1000,
            "upload_mbps": 1000,
            "latitude": 37.1,
            "longitude": -95.5,
        },
        {
            "id": "ispbox:ap:2",
            "name": "Hill AP North",
            "type": "ap",
            "parent_id": "ispbox:site:1",
            "download_mbps": 300,
            "upload_mbps": 300,
            "latitude": 37.1,
            "longitude": -95.5,
        },
        {
            "id": "ispbox:router:3",
            "name": "Valley Router",
            "type": "site",
            "parent_id": None,
            "download_mbps": None,
            "upload_mbps": None,
            "latitude": None,
            "longitude": None,
        },
    ],
    "circuits": [
        {
            "circuit_id": "10",
            "name": "Ann Lee - Home 100",
            "client_name": "Ann Lee",
            "address": "1 Main St",
            "parent_node_id": "ispbox:ap:2",
            "download_mbps": 100,
            "upload_mbps": 20,
            "ipv4": ["100.64.0.10"],
            "ipv6": ["2001:db8:10::/56"],
            "mac": "AA:BB:CC:DD:EE:FF",
        },
        {
            "circuit_id": "11",
            "name": "Bo Kim - Home 50",
            "client_name": "Bo Kim",
            "address": "",
            "parent_node_id": "ispbox:router:3",
            "download_mbps": 50,
            "upload_mbps": 10,
            "ipv4": ["100.64.5.5", "100.64.5.5"],
            "ipv6": [],
            "mac": None,
        },
        {
            "circuit_id": "12",
            "name": "Cy Diaz - Home 50",
            "client_name": "Cy Diaz",
            "address": "",
            "parent_node_id": "ispbox:router:3",
            "download_mbps": 50,
            "upload_mbps": 10,
            "ipv4": [],
            "ipv6": [],
            "mac": None,
        },
        {
            "circuit_id": "13",
            "name": "Dee Fox - No plan",
            "client_name": "Dee Fox",
            "address": "",
            "parent_node_id": "ispbox:router:3",
            "download_mbps": 0,
            "upload_mbps": 0,
            "ipv4": ["100.64.5.6"],
            "ipv6": [],
            "mac": None,
        },
    ],
}


def build_graph(export):
    WRITTEN_TOPOLOGIES.clear()
    response = MagicMock()
    response.json.return_value = export
    session = MagicMock()
    session.__enter__.return_value = session
    session.get.return_value = response
    with patch.object(integrationISPBox, "_build_session", return_value=session):
        net = integrationISPBox.createShaper()
    return net, session


def node_by_id(net, node_id):
    return next(node for node in net.nodes if node.id == node_id)


class IntegrationISPBoxTests(unittest.TestCase):
    def test_fetches_the_configured_url_and_closes_session(self):
        _, session = build_graph(SAMPLE_EXPORT)
        session.get.assert_called_once_with(
            "https://example.ispbox.net/api/v1/libreqos", timeout=30
        )
        session.__exit__.assert_called_once()

    def test_builds_site_and_ap_tree(self):
        net, _ = build_graph(SAMPLE_EXPORT)
        network_json = net.buildNetworkJson()
        self.assertIn("Hill Site", network_json)
        self.assertIn("Hill AP North", network_json["Hill Site"]["children"])
        self.assertEqual(node_by_id(net, "ispbox:ap:2").parentId, "ispbox:site:1")
        self.assertTrue(node_by_id(net, "ispbox:router:3").rateIsDefault)

    def test_circuit_gets_plan_rate_and_device_addresses(self):
        net, _ = build_graph(SAMPLE_EXPORT)
        circuit = node_by_id(net, "10")
        self.assertEqual((circuit.downloadMbps, circuit.uploadMbps), (100, 20))
        device = node_by_id(net, "10_device")
        self.assertEqual(device.ipv4, ["100.64.0.10"])
        self.assertEqual(device.ipv6, ["2001:db8:10::/56"])
        self.assertEqual(device.mac, "AA:BB:CC:DD:EE:FF")
        self.assertEqual(node_by_id(net, "11_device").ipv4, ["100.64.5.5"])
        self.assertEqual(len(WRITTEN_TOPOLOGIES), 1)

    def test_client_bandwidth_multiplier_applies_only_to_circuits_not_sites_or_aps(self):
        with patch("integrationCommon.client_bandwidth_multiplier", return_value=1.2):
            net, _ = build_graph(SAMPLE_EXPORT)
        site = node_by_id(net, "ispbox:site:1")
        ap = node_by_id(net, "ispbox:ap:2")
        circuit = node_by_id(net, "10")
        self.assertEqual((site.downloadMbps, site.uploadMbps), (1000.0, 1000.0))
        self.assertEqual((ap.downloadMbps, ap.uploadMbps), (300.0, 300.0))
        self.assertAlmostEqual(circuit.downloadMbps, 120.0)
        self.assertAlmostEqual(circuit.uploadMbps, 24.0)

    def test_handles_out_of_order_multilevel_site_hierarchy(self):
        nested_export = {
            "nodes": [
                {
                    "id": "ispbox:ap:3",
                    "name": "Leaf AP",
                    "type": "ap",
                    "parent_id": "ispbox:site:2",
                    "download_mbps": 200,
                    "upload_mbps": 200,
                },
                {
                    "id": "ispbox:site:2",
                    "name": "Child Tower",
                    "type": "site",
                    "parent_id": "ispbox:site:1",
                    "download_mbps": 500,
                    "upload_mbps": 500,
                },
                {
                    "id": "ispbox:site:1",
                    "name": "Core Site",
                    "type": "site",
                    "parent_id": None,
                    "download_mbps": 2000,
                    "upload_mbps": 2000,
                },
            ],
            "circuits": [],
        }
        net, _ = build_graph(nested_export)
        self.assertEqual(node_by_id(net, "ispbox:site:2").parentId, "ispbox:site:1")
        self.assertEqual(node_by_id(net, "ispbox:ap:3").parentId, "ispbox:site:2")

    def test_breaks_parent_cycles_without_hanging(self):
        cyclic_export = {
            "nodes": [
                {
                    "id": "ispbox:site:a",
                    "name": "Site A",
                    "type": "site",
                    "parent_id": "ispbox:site:b",
                    "download_mbps": 500,
                    "upload_mbps": 500,
                },
                {
                    "id": "ispbox:site:b",
                    "name": "Site B",
                    "type": "site",
                    "parent_id": "ispbox:site:a",
                    "download_mbps": 500,
                    "upload_mbps": 500,
                },
            ],
            "circuits": [],
        }
        net, _ = build_graph(cyclic_export)
        ids = {node.id for node in net.nodes}
        self.assertIn("ispbox:site:a", ids)
        self.assertIn("ispbox:site:b", ids)

    def test_attaches_optional_device_ref_when_ap_metadata_present(self):
        export = {
            "nodes": [
                {
                    "id": "ispbox:ap:9",
                    "name": "North Sector",
                    "type": "ap",
                    "parent_id": None,
                    "download_mbps": 300,
                    "upload_mbps": 300,
                    "mgmt_ip": "10.20.30.40",
                    "vendor": "Ubiquiti",
                    "model": "LTU Rocket",
                }
            ],
            "circuits": [],
        }
        net, _ = build_graph(export)
        ap = node_by_id(net, "ispbox:ap:9")
        self.assertIsNotNone(ap.device_ref)
        self.assertEqual(ap.device_ref.node_id, "ispbox:ap:9")
        self.assertEqual(ap.device_ref.mgmt_ip, "10.20.30.40")
        self.assertEqual(ap.device_ref.vendor_hint, "Ubiquiti")
        self.assertEqual(ap.device_ref.model, "LTU Rocket")

    def test_optional_device_fields_tolerate_nulls_and_attach_per_node(self):
        export = {
            "nodes": [
                {
                    "id": "ispbox:site:1",
                    "name": "North Tower",
                    "type": "site",
                    "parent_id": None,
                    "download_mbps": 10000,
                    "upload_mbps": 10000,
                    "mgmt_ip": None,
                    "vendor": None,
                    "model": None,
                },
                {
                    "id": "ispbox:ap:2",
                    "name": "AP North Sector A",
                    "type": "ap",
                    "parent_id": "ispbox:site:1",
                    "download_mbps": 450,
                    "upload_mbps": 450,
                    "mgmt_ip": "10.20.1.21",
                    "vendor": "Ubiquiti",
                    "model": "Rocket 5AC Prism",
                },
                {
                    "id": "ispbox:ap:3",
                    "name": "Splitter North A",
                    "type": "ap",
                    "parent_id": "ispbox:site:1",
                    "download_mbps": 2500,
                    "upload_mbps": 2500,
                    "mgmt_ip": None,
                    "vendor": None,
                    "model": None,
                },
                {
                    "id": "ispbox:ap:4",
                    "name": "AP Partial Metadata",
                    "type": "ap",
                    "parent_id": "ispbox:site:1",
                    "download_mbps": 300,
                    "upload_mbps": 300,
                    "mgmt_ip": None,
                    "vendor": "Cambium",
                    "model": None,
                },
            ],
            "circuits": [],
        }
        net, _ = build_graph(export)
        self.assertIsNone(node_by_id(net, "ispbox:site:1").device_ref)
        self.assertIsNone(node_by_id(net, "ispbox:ap:3").device_ref)
        full_ref = node_by_id(net, "ispbox:ap:2").device_ref
        self.assertEqual(full_ref.mgmt_ip, "10.20.1.21")
        self.assertEqual(full_ref.vendor_hint, "Ubiquiti")
        self.assertEqual(full_ref.model, "Rocket 5AC Prism")
        partial_ref = node_by_id(net, "ispbox:ap:4").device_ref
        self.assertIsNone(partial_ref.mgmt_ip)
        self.assertEqual(partial_ref.vendor_hint, "Cambium")
        self.assertIsNone(partial_ref.model)

        network_json = net.buildNetworkJson()
        children = network_json["North Tower"]["children"]
        self.assertNotIn("device_ref", children["Splitter North A"])
        self.assertEqual(
            children["AP North Sector A"]["device_ref"],
            {
                "node_id": "ispbox:ap:2",
                "mgmt_ip": "10.20.1.21",
                "vendor_hint": "Ubiquiti",
                "model": "Rocket 5AC Prism",
            },
        )
        self.assertEqual(
            children["AP Partial Metadata"]["device_ref"],
            {"node_id": "ispbox:ap:4", "vendor_hint": "Cambium"},
        )

    def test_shared_client_services_and_multi_ip_lists_are_preserved(self):
        export = {
            "nodes": [
                {
                    "id": "ispbox:site:1",
                    "name": "North Tower",
                    "type": "site",
                    "parent_id": None,
                    "download_mbps": 1000,
                    "upload_mbps": 1000,
                }
            ],
            "circuits": [
                {
                    "circuit_id": "200",
                    "name": "Fiber 500",
                    "client_id": 77,
                    "client_name": None,
                    "address": None,
                    "parent_node_id": "ispbox:site:1",
                    "download_mbps": 500,
                    "upload_mbps": 120,
                    "ipv4": ["10.108.20.184", "10.108.20.185"],
                    "ipv6": ["2001:db8:20::/56", "2001:db8:21::/56"],
                    "mac": "02:DE:00:00:AE:9C",
                },
                {
                    "circuit_id": "201",
                    "name": "Wireless 80",
                    "client_id": 77,
                    "client_name": None,
                    "address": None,
                    "parent_node_id": "ispbox:site:1",
                    "download_mbps": 80,
                    "upload_mbps": 25,
                    "ipv4": ["10.108.84.106"],
                    "ipv6": [],
                    "mac": "02:DE:00:32:60:9C",
                },
            ],
        }
        net, _ = build_graph(export)
        self.assertEqual(node_by_id(net, "200_device").ipv4, ["10.108.20.184", "10.108.20.185"])
        self.assertEqual(
            node_by_id(net, "200_device").ipv6,
            ["2001:db8:20::/56", "2001:db8:21::/56"],
        )
        self.assertEqual(node_by_id(net, "201_device").ipv4, ["10.108.84.106"])
        self.assertEqual(node_by_id(net, "200").parentId, "ispbox:site:1")
        self.assertEqual(node_by_id(net, "201").parentId, "ispbox:site:1")

    def test_skips_circuits_without_address_or_plan_rate(self):
        net, _ = build_graph(SAMPLE_EXPORT)
        ids = [node.id for node in net.nodes]
        self.assertNotIn("12", ids)
        self.assertNotIn("13", ids)

    def test_skips_duplicate_circuit_ids(self):
        dup_export = {
            "nodes": SAMPLE_EXPORT["nodes"],
            "circuits": [
                SAMPLE_EXPORT["circuits"][0],
                dict(SAMPLE_EXPORT["circuits"][0], ipv4=["100.64.0.99"]),
            ],
        }
        net, _ = build_graph(dup_export)
        matching = [node for node in net.nodes if node.id == "10"]
        self.assertEqual(len(matching), 1)
        self.assertEqual(node_by_id(net, "10_device").ipv4, ["100.64.0.10"])

    def test_excluded_site_drops_everything_below_it(self):
        with patch.object(integrationISPBox, "exclude_sites", return_value=["Hill Site"]):
            net, _ = build_graph(SAMPLE_EXPORT)
        ids = [node.id for node in net.nodes]
        self.assertNotIn("ispbox:ap:2", ids)
        self.assertNotIn("10", ids)
        self.assertIn("11", ids)

    def test_rejects_invalid_api_url_and_malformed_payload(self):
        with patch.object(integrationISPBox, "ispbox_api_url", return_value="not-a-url"):
            with self.assertRaises(ValueError):
                integrationISPBox.fetch_ispbox_data()
        with self.assertRaises(ValueError):
            build_graph(["not", "an", "object"])
        with self.assertRaises(ValueError):
            build_graph({"nodes": "bad", "circuits": []})


if __name__ == "__main__":
    unittest.main()
