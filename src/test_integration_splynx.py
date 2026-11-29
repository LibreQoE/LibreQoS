import importlib
import csv
import io
import sys
import types
import unittest


def install_splynx_stubs():
    lqlib = types.ModuleType("liblqos_python")
    lqlib.allowed_subnets = lambda: ["0.0.0.0/0"]
    lqlib.ignore_subnets = lambda: []
    lqlib.generated_pn_download_mbps = lambda: 1000
    lqlib.generated_pn_upload_mbps = lambda: 1000
    lqlib.circuit_name_use_address = lambda: False
    lqlib.upstream_bandwidth_capacity_download_mbps = lambda: 1000
    lqlib.upstream_bandwidth_capacity_upload_mbps = lambda: 1000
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
    lqlib.splynx_api_key = lambda: ""
    lqlib.splynx_api_secret = lambda: ""
    lqlib.splynx_api_url = lambda: "http://example.invalid"
    lqlib.splynx_strategy = lambda: "flat"
    sys.modules["liblqos_python"] = lqlib


install_splynx_stubs()
integrationSplynx = importlib.import_module("integrationSplynx")
integrationCommon = importlib.import_module("integrationCommon")


class TestIntegrationSplynxStableIds(unittest.TestCase):
    def test_stable_splynx_device_id_uses_service_id(self):
        self.assertEqual(
            integrationSplynx.stable_splynx_device_id(93),
            "splynx_service_93",
        )

    def test_stable_splynx_device_id_supports_future_equipment_suffix(self):
        self.assertEqual(
            integrationSplynx.stable_splynx_device_id(93, "5045"),
            "splynx_service_93_equipment_5045",
        )

    def test_create_client_and_device_uses_stable_device_id(self):
        net = integrationCommon.NetworkGraph()
        circuit_id = integrationSplynx.createClientAndDevice(
            net,
            serviceItem={
                "id": 93,
                "customer_id": 29547,
                "tariff_id": 32,
                "mac": "2CC81BBDC9AB, 00E04C687E6A",
            },
            cust_id_to_name={29547: "Charles Massey and Alex Soto"},
            downloadForTariffID={32: 330.0},
            uploadForTariffID={32: 330.0},
            parent_node_id="ap_244",
            ipv4_list=["66.185.224.210", "66.185.224.210/32"],
            ipv6_list=[],
        )

        self.assertEqual(circuit_id, 93)
        self.assertEqual(len(net.nodes), 3)
        client = net.nodes[1]
        device = net.nodes[2]
        self.assertEqual(client.id, 93)
        self.assertEqual(device.id, "splynx_service_93")
        self.assertEqual(device.parentId, 93)
        self.assertEqual(device.ipv4, ["66.185.224.210", "66.185.224.210/32"])

    def test_online_fallback_uses_stable_device_id(self):
        net = integrationCommon.NetworkGraph()
        matched = integrationSplynx.create_devices_from_online_for_unhandled_services(
            net,
            allServices=[
                {
                    "id": 93,
                    "customer_id": 29547,
                    "status": "active",
                    "tariff_id": 32,
                    "mac": "2CC81BBDC9AB",
                }
            ],
            service_ids_handled=[],
            customersOnline=[
                {
                    "service_id": 93,
                    "ipv4": "66.185.224.210",
                    "ipv6": "",
                }
            ],
            cust_id_to_name={29547: "Charles Massey and Alex Soto"},
            downloadForTariffID={32: 330.0},
            uploadForTariffID={32: 330.0},
            allocated_ipv4s={},
            allocated_ipv6s={},
            parent_selector=lambda service: "ap_244",
            device_by_service_id={},
        )

        self.assertEqual(matched, 1)
        self.assertEqual(len(net.nodes), 3)
        self.assertEqual(net.nodes[2].id, "splynx_service_93")
        self.assertEqual(net.nodes[2].ipv4, ["66.185.224.210"])

    def test_ap_site_prefers_network_sites_topology_when_present(self):
        self.assertTrue(
            integrationSplynx.strategy_uses_network_sites_topology(
                "ap_site",
                [{"id": 1, "title": "Site A"}],
                [{"id": 5, "network_site_id": 1}],
            )
        )

    def test_full_preserves_monitoring_hierarchy_even_with_network_sites(self):
        self.assertFalse(
            integrationSplynx.strategy_uses_network_sites_topology(
                "full",
                [{"id": 1, "title": "Site A"}],
                [{"id": 5, "network_site_id": 1}],
            )
        )

    def test_unresolved_splynx_parent_exports_empty_parent_node(self):
        net = integrationCommon.NetworkGraph()
        integrationSplynx.createClientAndDevice(
            net,
            serviceItem={
                "id": 93,
                "customer_id": 29547,
                "tariff_id": 32,
                "mac": "2CC81BBDC9AB",
            },
            cust_id_to_name={29547: "Charles Massey and Alex Soto"},
            downloadForTariffID={32: 330.0},
            uploadForTariffID={32: 330.0},
            parent_node_id=None,
            ipv4_list=["66.185.224.210"],
            ipv6_list=[],
        )

        net.prepareTree()
        shaped_devices_csv, circuit_anchors = net.buildShapedDevicesArtifacts()
        rows = list(csv.DictReader(io.StringIO(shaped_devices_csv)))

        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["Parent Node"], "")
        self.assertEqual(rows[0]["Parent Node ID"], "")
        self.assertEqual(circuit_anchors["anchors"], [])

    def test_create_infrastructure_nodes_normalizes_parent_ids(self):
        net = integrationCommon.NetworkGraph()
        integrationSplynx.createInfrastructureNodes(
            net,
            monitoring=[
                {"id": 1, "gps": None},
                {"id": "2", "gps": None},
            ],
            hardware_name={"1": "Parent Site", "2": "Child AP"},
            hardware_parent={"2": 1},
            hardware_type={"1": "Site", "2": "AP"},
            siteBandwidth={},
            hardware_name_extended={"1": "Parent Site", "2": "Child AP"},
        )

        net.prepareTree()

        parent = next(node for node in net.nodes if node.id == "1")
        child = next(node for node in net.nodes if node.id == "2")
        self.assertEqual(parent.parentIndex, 0)
        self.assertEqual(child.parentId, "1")
        self.assertEqual(child.parentIndex, net.findNodeIndexById("1"))

    def test_duplicate_hardware_names_are_disambiguated_by_id(self):
        names = integrationSplynx.disambiguate_duplicate_hardware_names({
            "1122": " Telkom-Braeview-Sec-South  ",
            "1980": "Telkom-Braeview-Sec-South",
            "2000": "Unique AP",
        })

        self.assertEqual(names["1122"], "Telkom-Braeview-Sec-South (1122)")
        self.assertEqual(names["1980"], "Telkom-Braeview-Sec-South (1980)")
        self.assertEqual(names["2000"], "Unique AP")

    def test_display_name_normalization_collapses_internal_whitespace(self):
        self.assertEqual(
            integrationSplynx.normalize_splynx_display_name("Tower   South\tSector", "1"),
            "Tower South Sector",
        )

    def test_missing_override_is_flagged_as_an_integration_default(self):
        # lqos-74t.209: the 10000/10000 fallback is a default, not a rate.
        self.assertEqual(
            integrationSplynx.bandwidth_for_node_name_with_source({}, "AP 1"),
            (10000, 10000, True),
        )

    def test_an_operator_10g_override_is_not_a_default(self):
        # A genuine 10G operator rate stays an operator rate (no literal check).
        self.assertEqual(
            integrationSplynx.bandwidth_for_node_name_with_source(
                {"AP 1": {"download": 10000, "upload": 10000}}, "AP 1"
            ),
            (10000, 10000, False),
        )

    def test_network_json_marks_only_defaulted_nodes(self):
        common = integrationCommon
        graph = common.NetworkGraph()
        graph.addRawNode(common.NetworkNode(id="s1", displayName="Site", type=common.NodeType.site,
            download=10000, upload=10000, rateIsDefault=True, networkJsonId="s1"))
        graph.addRawNode(common.NetworkNode(id="ap1", displayName="AP Default", parentId="s1",
            type=common.NodeType.ap, networkJsonId="ap1"))
        graph.addRawNode(common.NetworkNode(id="ap2", displayName="AP Operator", parentId="s1",
            type=common.NodeType.ap, download=10000, upload=10000, networkJsonId="ap2"))
        graph.prepareTree()
        tree = graph.buildNetworkJson()
        site = tree["Site"]
        self.assertEqual(site.get("rateSource"), "integration_default")
        self.assertEqual(site["children"]["AP Default"].get("rateSource"), "integration_default")
        self.assertNotIn("rateSource", site["children"]["AP Operator"])

    def test_disambiguated_name_can_use_original_bandwidth_key(self):
        download, upload = integrationSplynx.bandwidth_for_node_name(
            {
                "Telkom-Braeview-Sec-South": {
                    "download": 500,
                    "upload": 200,
                }
            },
            "Telkom-Braeview-Sec-South (1122)",
            "Telkom-Braeview-Sec-South",
        )

        self.assertEqual(download, 500)
        self.assertEqual(upload, 200)

    def test_bandwidth_lookup_preserves_exact_upstream_name_fallback(self):
        download, upload = integrationSplynx.bandwidth_for_node_name(
            {
                " Sentech Brixton_Sentech - Brixton - Tarana - Sec - South ": {
                    "download": 800,
                    "upload": 300,
                }
            },
            "Sentech Brixton_Sentech - Brixton - Tarana - Sec - South",
            " Sentech Brixton_Sentech - Brixton - Tarana - Sec - South ",
        )

        self.assertEqual(download, 800)
        self.assertEqual(upload, 300)

    def test_duplicate_infrastructure_names_both_export_to_network_json(self):
        net = integrationCommon.NetworkGraph()
        hardware_name_extended = integrationSplynx.disambiguate_duplicate_hardware_names({
            "1122": "Telkom-Braeview-Sec-South",
            "1980": "Telkom-Braeview-Sec-South",
        })
        integrationSplynx.createInfrastructureNodes(
            net,
            monitoring=[
                {"id": "1122", "gps": None},
                {"id": "1980", "gps": None},
            ],
            hardware_name={
                "1122": "Telkom-Braeview-Sec-South",
                "1980": "Telkom-Braeview-Sec-South",
            },
            hardware_parent={},
            hardware_type={"1122": "AP", "1980": "AP"},
            siteBandwidth={},
            hardware_name_extended=hardware_name_extended,
            hardware_bandwidth_names={
                "1122": "Telkom-Braeview-Sec-South",
                "1980": "Telkom-Braeview-Sec-South",
            },
        )

        net.prepareTree()
        network_json = net.buildNetworkJson()

        self.assertIn("Telkom-Braeview-Sec-South (1122)", network_json)
        self.assertIn("Telkom-Braeview-Sec-South (1980)", network_json)
        self.assertEqual(
            network_json["Telkom-Braeview-Sec-South (1122)"]["id"],
            "splynx:ap:1122",
        )
        self.assertEqual(
            network_json["Telkom-Braeview-Sec-South (1980)"]["id"],
            "splynx:ap:1980",
        )

    def test_duplicate_infrastructure_names_preserve_shaped_device_parent_ids(self):
        net = integrationCommon.NetworkGraph()
        hardware_name_extended = integrationSplynx.disambiguate_duplicate_hardware_names({
            "1122": "Telkom-Braeview-Sec-South",
            "1980": "Telkom-Braeview-Sec-South",
        })
        integrationSplynx.createInfrastructureNodes(
            net,
            monitoring=[
                {"id": "1122", "gps": None},
                {"id": "1980", "gps": None},
            ],
            hardware_name={
                "1122": "Telkom-Braeview-Sec-South",
                "1980": "Telkom-Braeview-Sec-South",
            },
            hardware_parent={},
            hardware_type={"1122": "AP", "1980": "AP"},
            siteBandwidth={},
            hardware_name_extended=hardware_name_extended,
            hardware_bandwidth_names={
                "1122": "Telkom-Braeview-Sec-South",
                "1980": "Telkom-Braeview-Sec-South",
            },
        )
        integrationSplynx.createClientAndDevice(
            net,
            serviceItem={
                "id": 1968,
                "customer_id": 1,
                "tariff_id": 1,
                "mac": "",
            },
            cust_id_to_name={1: "Octofin"},
            downloadForTariffID={1: 100},
            uploadForTariffID={1: 50},
            parent_node_id="1122",
            ipv4_list=["192.0.2.1"],
            ipv6_list=[],
        )
        integrationSplynx.createClientAndDevice(
            net,
            serviceItem={
                "id": 35055,
                "customer_id": 2,
                "tariff_id": 1,
                "mac": "",
            },
            cust_id_to_name={2: "Second Circuit"},
            downloadForTariffID={1: 100},
            uploadForTariffID={1: 50},
            parent_node_id="1980",
            ipv4_list=["192.0.2.2"],
            ipv6_list=[],
        )

        net.prepareTree()
        shaped_devices_csv, _circuit_anchors = net.buildShapedDevicesArtifacts()
        rows = {
            row["Circuit ID"]: row
            for row in csv.DictReader(io.StringIO(shaped_devices_csv))
        }

        self.assertEqual(rows["1968"]["Parent Node"], "Telkom-Braeview-Sec-South (1122)")
        self.assertEqual(rows["1968"]["Parent Node ID"], "splynx:ap:1122")
        self.assertEqual(rows["35055"]["Parent Node"], "Telkom-Braeview-Sec-South (1980)")
        self.assertEqual(rows["35055"]["Parent Node ID"], "splynx:ap:1980")

    def test_find_best_parent_node_normalizes_service_and_sector_ids(self):
        parent_node_id, assignment_method = integrationSplynx.findBestParentNode(
            {"router_id": 10, "access_device": 0},
            hardware_name={"10": "Router A", "20": "Sector A"},
            ipForRouter={"10": "192.0.2.1"},
            sectorForRouter={"10": [{"id": 20}]},
        )
        self.assertEqual(parent_node_id, "10")
        self.assertEqual(assignment_method, "router_id")

        parent_node_id, assignment_method = integrationSplynx.findBestParentNode(
            {"router_id": 30, "access_device": 0},
            hardware_name={"20": "Sector A"},
            ipForRouter={"30": "192.0.2.2"},
            sectorForRouter={"30": [{"id": 20}]},
        )
        self.assertEqual(parent_node_id, "20")
        self.assertEqual(assignment_method, "sector_id")


if __name__ == "__main__":
    unittest.main()
