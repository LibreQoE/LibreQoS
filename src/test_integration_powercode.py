import csv
import importlib
import io
import sys
import types
import unittest
from unittest import mock


def install_powercode_stubs():
    lqlib = types.ModuleType("liblqos_python")
    lqlib.allowed_subnets = lambda: ["0.0.0.0/0"]
    lqlib.ignore_subnets = lambda: []
    lqlib.generated_pn_download_mbps = lambda: 1000
    lqlib.generated_pn_upload_mbps = lambda: 1000
    lqlib.circuit_name_use_address = lambda: False
    lqlib.upstream_bandwidth_capacity_download_mbps = lambda: 100000
    lqlib.upstream_bandwidth_capacity_upload_mbps = lambda: 100000
    lqlib.find_ipv6_using_mikrotik = lambda: False
    lqlib.migrate_legacy_site_bandwidth_csv = lambda *_args, **_kwargs: None
    lqlib.overrides_network_adjustments_materialized = lambda: []
    lqlib.exclude_sites = lambda: []
    lqlib.bandwidth_overhead_factor = lambda: 1.0
    lqlib.committed_bandwidth_multiplier = lambda: 1.0
    lqlib.exception_cpes = lambda: []
    lqlib.promote_to_root_list = lambda: []
    lqlib.client_bandwidth_multiplier = lambda: 1.0
    lqlib.get_libreqos_directory = lambda: "/opt/libreqos/src"
    lqlib.write_compiled_topology_from_python_graph_payload = lambda *_args, **_kwargs: None
    lqlib.powercode_api_key = lambda: "test-key"
    lqlib.powercode_api_url = lambda: "https://powercode.example.com"
    sys.modules["liblqos_python"] = lqlib


install_powercode_stubs()
integrationPowercode = importlib.import_module("integrationPowercode")
integrationCommon = importlib.import_module("integrationCommon")


def _customers():
    return [
        {
            "id": 101,
            "name": "Alice",
            "status": "Active",
            "equipment": [
                {
                    "id": 1,
                    "type": "CPE",
                    "name": "Alice CPE",
                    "ip_address": "10.0.0.1",
                    "mac_address": "aa:bb:cc:dd:ee:01",
                    "service_id": 10,
                    "parent_id": 100,
                },
            ],
        },
        {
            "id": 102,
            "name": "Bob",
            "status": "Active",
            "equipment": [
                {
                    "id": 2,
                    "type": "CPE",
                    "name": "Bob CPE",
                    "ip_address": "10.0.0.2",
                    "mac_address": "aa:bb:cc:dd:ee:02",
                    "service_id": 10,
                    "parent_id": None,
                },
            ],
        },
        {
            "id": 103,
            "name": "Inactive",
            "status": "Not Active",
            "equipment": [
                {
                    "id": 3,
                    "type": "CPE",
                    "name": "Inactive CPE",
                    "ip_address": "10.0.0.3",
                    "mac_address": "aa:bb:cc:dd:ee:03",
                    "service_id": 10,
                    "parent_id": 100,
                },
            ],
        },
    ]


def _hierarchy():
    return {
        1: {
            "id": 1,
            "equipment_type": "ePMP CPE",
            "parent_equipment_id": 100,
            "site_id": None,
        },
        2: {
            "id": 2,
            "equipment_type": "ePMP CPE",
            "parent_equipment_id": None,
            "site_id": None,
        },
        100: {
            "id": 100,
            "name": "Tower A AP",
            "equipment_type": "ePMP Access Point",
            "parent_equipment_id": None,
            "site_id": 5,
        },
    }


def _sites():
    return {
        5: {
            "id": 5,
            "name": "Tower A",
            "site_type": "Tower",
            "latitude": 33.5,
            "longitude": -117.0,
        }
    }


def capture_graph(customers, services, hierarchy, sites, topology_error=None):
    captured = {}

    def fake_materialize(self, source, mode):
        captured["nodes"] = list(self.nodes)
        captured["source"] = source
        captured["mode"] = mode
        captured["csv"], captured["anchors"] = self.buildShapedDevicesArtifacts()
        captured["network_json"] = self.buildNetworkJson()

    patches = [
        mock.patch.object(integrationPowercode, "getCustomerInfo", return_value=customers),
        mock.patch.object(integrationPowercode, "getListServices", return_value=services),
        mock.patch.object(
            integrationCommon.NetworkGraph,
            "materializeCompiledTopology",
            fake_materialize,
        ),
    ]
    if topology_error is not None:
        patches.append(
            mock.patch.object(
                integrationPowercode,
                "getEquipmentHierarchy",
                side_effect=topology_error,
            )
        )
        patches.append(
            mock.patch.object(
                integrationPowercode,
                "getSites",
                side_effect=topology_error,
            )
        )
    else:
        patches.append(
            mock.patch.object(
                integrationPowercode,
                "getEquipmentHierarchy",
                return_value=hierarchy,
            )
        )
        patches.append(
            mock.patch.object(integrationPowercode, "getSites", return_value=sites)
        )

    for patcher in patches:
        patcher.start()
    try:
        integrationPowercode.createShaper()
    finally:
        for patcher in reversed(patches):
            patcher.stop()
    return captured


class TestPowercodeTopology(unittest.TestCase):
    def setUp(self):
        self.customers = _customers()
        self.services = {"10": {"downloadMbps": 100.0, "uploadMbps": 20.0}}
        self.hierarchy = _hierarchy()
        self.sites = _sites()

    @staticmethod
    def _by_id(nodes):
        return {node.id: node for node in nodes}

    def test_builds_site_ap_client_device_chain(self):
        graph = capture_graph(
            self.customers, self.services, self.hierarchy, self.sites
        )
        nodes = self._by_id(graph["nodes"])

        self.assertEqual(graph["source"], "python/powercode")
        self.assertEqual(graph["mode"], "full")

        site = nodes["pc_site_5"]
        self.assertEqual(site.type, integrationCommon.NodeType.site)
        self.assertEqual(site.parentId, "")
        self.assertEqual(site.networkJsonId, "powercode:site:5")
        self.assertEqual(site.latitude, 33.5)
        self.assertEqual(site.longitude, -117.0)

        ap = nodes["pc_ap_100"]
        self.assertEqual(ap.type, integrationCommon.NodeType.ap)
        self.assertEqual(ap.parentId, "pc_site_5")
        self.assertEqual(ap.networkJsonId, "powercode:ap:100")
        # lqos-74t.209: site/AP rates are placeholders, so AP polling may
        # replace them; the circuit rate is a real CRM rate.
        self.assertTrue(getattr(site, "rateIsDefault", True))
        self.assertTrue(getattr(ap, "rateIsDefault", True))

        alice = nodes["101"]
        self.assertEqual(alice.type, integrationCommon.NodeType.client)
        self.assertEqual(alice.parentId, "pc_ap_100")
        self.assertEqual(alice.downloadMbps, 100.0)
        self.assertEqual(alice.uploadMbps, 20.0)
        self.assertFalse(getattr(alice, "rateIsDefault", False))

        bob = nodes["102"]
        self.assertIn(bob.parentId, ("", getattr(integrationCommon, "ROOT_SITE_ID", "")))

        device = nodes["c_101_s__d_1"]
        self.assertEqual(device.type, integrationCommon.NodeType.device)
        self.assertEqual(device.parentId, "101")
        self.assertEqual(device.mac, "aa:bb:cc:dd:ee:01")

        self.assertNotIn("103", nodes)

    def test_shaped_devices_inherit_ap_parent(self):
        graph = capture_graph(
            self.customers, self.services, self.hierarchy, self.sites
        )
        rows = list(csv.DictReader(io.StringIO(graph["csv"])))
        by_circuit = {row["Circuit ID"]: row for row in rows}

        self.assertEqual(len(rows), 2)
        self.assertEqual(by_circuit["101"]["Parent Node"], "Tower A AP")
        self.assertEqual(by_circuit["101"]["Parent Node ID"], "powercode:ap:100")
        self.assertEqual(by_circuit["101"]["Download Max"], "100.0")
        self.assertEqual(by_circuit["101"]["Download Min"], "98.0")
        self.assertEqual(
            by_circuit["102"]["Parent Node"],
            getattr(integrationCommon, "ROOT_SITE_NAME", ""),
        )
        self.assertEqual(
            by_circuit["102"]["Parent Node ID"],
            getattr(integrationCommon, "ROOT_SITE_ID", ""),
        )

    def test_network_json_contains_site_and_ap(self):
        graph = capture_graph(
            self.customers, self.services, self.hierarchy, self.sites
        )
        tower = graph["network_json"]["Tower A"]
        self.assertEqual(tower["type"], "site")
        self.assertEqual(tower["id"], "powercode:site:5")
        self.assertIn("Tower A AP", tower["children"])
        ap = tower["children"]["Tower A AP"]
        self.assertEqual(ap["type"], "ap")
        self.assertEqual(ap["id"], "powercode:ap:100")

    def test_flat_fallback_when_topology_api_unavailable(self):
        graph = capture_graph(
            self.customers,
            self.services,
            self.hierarchy,
            self.sites,
            topology_error=RuntimeError("REST unavailable"),
        )
        nodes = self._by_id(graph["nodes"])
        self.assertNotIn("pc_site_5", nodes)
        self.assertNotIn("pc_ap_100", nodes)
        root_id = getattr(integrationCommon, "ROOT_SITE_ID", "")
        self.assertIn(nodes["101"].parentId, ("", root_id))
        self.assertIn(nodes["102"].parentId, ("", root_id))

    def test_resolves_ap_through_relay_equipment(self):
        hierarchy = {
            1: {
                "id": 1,
                "equipment_type": "ePMP CPE",
                "parent_equipment_id": 2,
            },
            2: {
                "id": 2,
                "equipment_type": "ePMP CPE",
                "parent_equipment_id": 100,
            },
            100: {
                "id": 100,
                "equipment_type": "ePMP Access Point",
                "parent_equipment_id": None,
                "site_id": 5,
            },
        }
        graph = capture_graph(self.customers, self.services, hierarchy, self.sites)
        nodes = self._by_id(graph["nodes"])
        self.assertEqual(nodes["101"].parentId, "pc_ap_100")

    def test_list_services_normalises_string_ids(self):
        with mock.patch.object(
            integrationPowercode,
            "_preseemRequest",
            return_value=[
                {"id": "10", "rate_down": "100000", "rate_up": "20000"},
            ],
        ):
            services = integrationPowercode.getListServices()
        self.assertEqual(
            services,
            {"10": {"downloadMbps": 100.0, "uploadMbps": 20.0}},
        )

    def test_equipment_hierarchy_dedupes_and_prefers_site(self):
        payload = {
            "Response": {
                "equipment": [
                    {
                        "id": 11,
                        "site_id": None,
                        "parent_equipment_id": 12,
                        "equipment_type": "Access Point",
                    },
                    {
                        "id": 11,
                        "site_id": 3,
                        "parent_equipment_id": 1898,
                        "equipment_type": "Access Point",
                    },
                ]
            }
        }
        with mock.patch.object(
            integrationPowercode, "_uapiGet", return_value=payload
        ):
            equipment = integrationPowercode.getEquipmentHierarchy()
        self.assertEqual(set(equipment), {11})
        self.assertEqual(equipment[11]["site_id"], 3)

    def test_base_url_normalises_host_port_and_path(self):
        cases = {
            "https://powercode.example.com": "https://powercode.example.com:444",
            "https://powercode.example.com/": "https://powercode.example.com:444",
            "https://powercode.example.com:444": "https://powercode.example.com:444",
            "powercode.example.com": "https://powercode.example.com:444",
            "https://powercode.example.com/api/v1/": "https://powercode.example.com:444",
        }
        for raw, expected in cases.items():
            with mock.patch.object(
                integrationPowercode, "powercode_api_url", return_value=raw
            ):
                self.assertEqual(integrationPowercode.powercodeBaseUrl(), expected)


if __name__ == "__main__":
    unittest.main()
