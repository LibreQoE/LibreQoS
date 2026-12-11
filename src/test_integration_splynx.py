import importlib
import csv
import io
import sys
import types
import unittest
from unittest import mock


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


class TestIntegrationSplynxFupRates(unittest.TestCase):
    def test_fup_compiler_maps_service_ids(self):
        with mock.patch.object(
            integrationSplynx,
            "splynx_request",
            return_value=[
                {
                    "service_id": 93,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                }
            ],
        ):
            rows = integrationSplynx.getFupCompiler({})

        self.assertIn("93", rows)
        self.assertEqual(rows["93"]["current_download_speed"], 4000)

    def test_fup_compiler_falls_back_on_request_error(self):
        with mock.patch.object(
            integrationSplynx,
            "splynx_request",
            side_effect=RuntimeError("403 Forbidden"),
        ):
            rows = integrationSplynx.getFupCompiler({})

        self.assertEqual(rows, {})

    def test_fup_compiler_falls_back_on_unexpected_response(self):
        with mock.patch.object(
            integrationSplynx,
            "splynx_request",
            return_value={"error": "Forbidden"},
        ):
            rows = integrationSplynx.getFupCompiler({})

        self.assertEqual(rows, {})

    def test_build_fup_rate_overrides_reduces_rate(self):
        download, upload = integrationSplynx.buildFupRateOverrides(
            [{"id": 93, "status": "active", "tariff_id": 32}],
            {
                "93": {
                    "service_id": 93,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                }
            },
            {32: 8000.0},
            {32: 1000.0},
        )

        self.assertAlmostEqual(download["93"], 4.0)
        self.assertAlmostEqual(upload["93"], 0.5)

    def test_build_fup_rate_overrides_keeps_equal_base_rate(self):
        download, upload = integrationSplynx.buildFupRateOverrides(
            [{"id": 93, "status": "active", "tariff_id": 32}],
            {
                "93": {
                    "service_id": 93,
                    "current_download_speed": 8000,
                    "current_upload_speed": 1000,
                }
            },
            {32: 8000.0},
            {32: 1000.0},
        )

        self.assertEqual(download, {})
        self.assertEqual(upload, {})

    def test_build_fup_rate_overrides_keeps_cap_increase(self):
        download, upload = integrationSplynx.buildFupRateOverrides(
            [{"id": 93, "status": "active", "tariff_id": 32}],
            {
                "93": {
                    "service_id": 93,
                    "current_download_speed": 10000,
                    "current_upload_speed": 1200,
                }
            },
            {32: 8000.0},
            {32: 1000.0},
        )

        self.assertAlmostEqual(download["93"], 10.0)
        self.assertAlmostEqual(upload["93"], 1.2)

    def test_build_fup_rate_overrides_skips_blocked_and_inactive(self):
        download, upload = integrationSplynx.buildFupRateOverrides(
            [
                {"id": 93, "status": "active", "tariff_id": 32},
                {"id": 94, "status": "active", "tariff_id": 32},
                {"id": 95, "status": "stopped", "tariff_id": 32},
            ],
            {
                "93": {
                    "service_id": 93,
                    "blocked": 1,
                    "current_download_speed": 0,
                    "current_upload_speed": 0,
                },
                "94": {
                    "service_id": 94,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                },
                "95": {
                    "service_id": 95,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                },
            },
            {32: 8000.0},
            {32: 1000.0},
        )

        self.assertNotIn("93", download)
        self.assertNotIn("95", download)
        self.assertIn("94", download)

    def test_build_fup_rate_overrides_skips_malformed_row(self):
        download, upload = integrationSplynx.buildFupRateOverrides(
            [
                {"id": 93, "status": "active", "tariff_id": 32},
                {"id": 94, "status": "active", "tariff_id": 32},
                {"id": 96, "status": "active", "tariff_id": 32},
            ],
            {
                "93": {
                    "service_id": 93,
                    "blocked": "true",
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                },
                "94": {
                    "service_id": 94,
                    "current_download_speed": "fast",
                    "current_upload_speed": 500,
                },
                "96": {"service_id": 96},
            },
            {32: 8000.0},
            {32: 1000.0},
        )

        self.assertEqual(download, {})
        self.assertEqual(upload, {})

    def test_create_client_and_device_uses_fup_override(self):
        net = integrationCommon.NetworkGraph()
        integrationSplynx.createClientAndDevice(
            net,
            serviceItem={
                "id": 93,
                "customer_id": 29547,
                "tariff_id": 32,
                "mac": "2CC81BBDC9AB",
            },
            cust_id_to_name={29547: "Customer"},
            downloadForTariffID={32: 8.0},
            uploadForTariffID={32: 1.0},
            parent_node_id=None,
            ipv4_list=["192.0.2.1"],
            ipv6_list=[],
            downloadForServiceID={"93": 4.0},
            uploadForServiceID={"93": 0.5},
        )

        self.assertEqual(net.nodes[1].downloadMbps, 4.0)
        self.assertEqual(net.nodes[1].uploadMbps, 0.5)

    def test_online_fallback_uses_fup_override(self):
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
                    "ipv4": "192.0.2.1",
                    "ipv6": "",
                }
            ],
            cust_id_to_name={29547: "Customer"},
            downloadForTariffID={32: 8.0},
            uploadForTariffID={32: 1.0},
            allocated_ipv4s={},
            allocated_ipv6s={},
            parent_selector=lambda service: "ap_1",
            device_by_service_id={},
            downloadForServiceID={"93": 4.0},
            uploadForServiceID={"93": 0.5},
        )

        self.assertEqual(matched, 1)
        self.assertEqual(net.nodes[1].downloadMbps, 4.0)
        self.assertEqual(net.nodes[1].uploadMbps, 0.5)

    def _run_flat_pipeline(
        self, tariff, services, fup, customers=None, online=None, return_all=False
    ):
        if customers is None:
            customers = [{"id": 29547, "name": "Customer"}]
        if online is None:
            online = []

        def fake_request(target, headers):
            if target == "admin/tariffs/internet":
                return tariff
            if target == "admin/customers/customer":
                return customers
            if target == "admin/customers/customers-online":
                return online
            if target.startswith("admin/customers/customer/0/internet-services"):
                return services
            if target == "admin/fup/compiler":
                return fup
            raise AssertionError(f"unexpected Splynx target: {target}")

        captured = {}

        def capture(self, source, compile_mode):
            captured["nodes"] = list(self.nodes)

        with mock.patch.object(
            integrationSplynx, "splynx_request", side_effect=fake_request
        ), mock.patch.object(
            integrationCommon.NetworkGraph, "materializeCompiledTopology", capture
        ):
            integrationSplynx.run_splynx_pipeline("flat")

        if return_all:
            return captured["nodes"]
        return [
            node
            for node in captured["nodes"]
            if node.type == integrationCommon.NodeType.client
        ]

    @staticmethod
    def _service(service_id, ipv4, tariff_id=32, customer_id=29547):
        return {
            "id": service_id,
            "customer_id": customer_id,
            "tariff_id": tariff_id,
            "status": "active",
            "mac": "2CC81BBDC9AB",
            "ipv4": ipv4,
            "ipv6": "",
        }

    def test_pipeline_uses_fup_compiler_rate(self):
        clients = self._run_flat_pipeline(
            tariff=[{"id": 32, "speed_download": 8000, "speed_upload": 1000}],
            services=[self._service(93, "192.0.2.1/32")],
            fup=[
                {
                    "service_id": 93,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                    "blocked": 0,
                }
            ],
        )

        self.assertEqual(len(clients), 1)
        self.assertAlmostEqual(clients[0].downloadMbps, 4.0)
        self.assertAlmostEqual(clients[0].uploadMbps, 0.5)

    def test_pipeline_preserves_burst_when_fup_rate_equals_base(self):
        clients = self._run_flat_pipeline(
            tariff=[
                {
                    "id": 32,
                    "speed_download": 8000,
                    "speed_upload": 1000,
                    "burst_limit_fixed_down": 12000,
                    "burst_limit_fixed_up": 1500,
                }
            ],
            services=[self._service(93, "192.0.2.1/32")],
            fup=[
                {
                    "service_id": 93,
                    "current_download_speed": 8000,
                    "current_upload_speed": 1000,
                    "blocked": 0,
                }
            ],
        )

        self.assertEqual(len(clients), 1)
        self.assertAlmostEqual(clients[0].downloadMbps, 12.0)
        self.assertAlmostEqual(clients[0].uploadMbps, 1.5)

    def test_pipeline_fup_reduction_wins_over_burst(self):
        clients = self._run_flat_pipeline(
            tariff=[
                {
                    "id": 32,
                    "speed_download": 8000,
                    "speed_upload": 1000,
                    "burst_limit_fixed_down": 12000,
                    "burst_limit_fixed_up": 1500,
                }
            ],
            services=[self._service(93, "192.0.2.1/32")],
            fup=[
                {
                    "service_id": 93,
                    "current_download_speed": 4000,
                    "current_upload_speed": 500,
                    "blocked": 0,
                }
            ],
        )

        self.assertEqual(len(clients), 1)
        self.assertAlmostEqual(clients[0].downloadMbps, 4.0)
        self.assertAlmostEqual(clients[0].uploadMbps, 0.5)

    def test_filter_drops_services_owned_by_suspended_customers(self):
        kept, dropped = integrationSplynx.filter_services_for_shapeable_customers(
            allServices=[
                {"id": 1, "customer_id": 10},
                {"id": 2, "customer_id": 11},
                {"id": 3, "customer_id": 12},
                {"id": 4, "customer_id": 99},
            ],
            customers=[
                {"id": 10, "status": "blocked"},
                {"id": 11, "status": "disabled"},
                {"id": 12, "status": "active"},
            ],
        )

        self.assertEqual([service["id"] for service in kept], [3, 4])
        self.assertEqual(dropped, 2)

    def test_pipeline_excludes_blocked_customer_before_ip_allocation(self):
        nodes = self._run_flat_pipeline(
            tariff=[{"id": 32, "speed_download": 8000, "speed_upload": 1000}],
            services=[
                self._service(90, "10.200.105.253", customer_id=1),
                self._service(93, "10.200.105.253", customer_id=2),
            ],
            fup=[],
            customers=[
                {"id": 1, "name": "Suspended", "status": "blocked"},
                {"id": 2, "name": "Live", "status": "active"},
            ],
            return_all=True,
        )

        clients = [
            node for node in nodes
            if node.type == integrationCommon.NodeType.client
        ]
        devices = [
            node for node in nodes
            if node.type == integrationCommon.NodeType.device
        ]
        self.assertEqual([client.id for client in clients], [93])
        self.assertEqual([device.ipv4 for device in devices], [["10.200.105.253"]])

    def test_pipeline_excludes_blocked_customer_from_online_fallback(self):
        nodes = self._run_flat_pipeline(
            tariff=[{"id": 32, "speed_download": 8000, "speed_upload": 1000}],
            services=[
                self._service(90, "", customer_id=1),
                self._service(93, "", customer_id=2),
            ],
            fup=[],
            customers=[
                {"id": 1, "name": "Suspended", "status": "blocked"},
                {"id": 2, "name": "Live", "status": "active"},
            ],
            online=[
                {"service_id": 90, "ipv4": "10.200.99.56", "ipv6": ""},
                {"service_id": 93, "ipv4": "10.200.99.56", "ipv6": ""},
            ],
            return_all=True,
        )

        clients = [
            node for node in nodes
            if node.type == integrationCommon.NodeType.client
        ]
        devices = [
            node for node in nodes
            if node.type == integrationCommon.NodeType.device
        ]
        self.assertEqual([client.id for client in clients], [93])
        self.assertEqual([device.ipv4 for device in devices], [["10.200.99.56"]])

    def test_online_fallback_skips_ips_already_allocated(self):
        net = integrationCommon.NetworkGraph()
        matched = integrationSplynx.create_devices_from_online_for_unhandled_services(
            net,
            allServices=[
                {
                    "id": 93,
                    "customer_id": 29547,
                    "status": "active",
                    "tariff_id": 32,
                    "mac": "",
                }
            ],
            service_ids_handled=[],
            customersOnline=[
                {"service_id": 93, "ipv4": "192.0.2.1", "ipv6": ""}
            ],
            cust_id_to_name={29547: "Customer"},
            downloadForTariffID={32: 8.0},
            uploadForTariffID={32: 1.0},
            allocated_ipv4s={"192.0.2.1": True},
            allocated_ipv6s={},
            parent_selector=lambda service: "ap_1",
        )

        devices = [
            node for node in net.nodes
            if node.type == integrationCommon.NodeType.device
        ]
        self.assertEqual(matched, 0)
        self.assertEqual(devices, [])

    def test_online_fallback_deduplicates_across_services(self):
        net = integrationCommon.NetworkGraph()
        matched = integrationSplynx.create_devices_from_online_for_unhandled_services(
            net,
            allServices=[
                {
                    "id": 93,
                    "customer_id": 29547,
                    "status": "active",
                    "tariff_id": 32,
                    "mac": "",
                },
                {
                    "id": 94,
                    "customer_id": 29547,
                    "status": "active",
                    "tariff_id": 32,
                    "mac": "",
                },
            ],
            service_ids_handled=[],
            customersOnline=[
                {"service_id": 93, "ipv4": "192.0.2.1", "ipv6": ""},
                {"service_id": 94, "ipv4": "192.0.2.1", "ipv6": ""},
            ],
            cust_id_to_name={29547: "Customer"},
            downloadForTariffID={32: 8.0},
            uploadForTariffID={32: 1.0},
            allocated_ipv4s={},
            allocated_ipv6s={},
            parent_selector=lambda service: "ap_1",
        )

        devices = [
            node for node in net.nodes
            if node.type == integrationCommon.NodeType.device
        ]
        self.assertEqual(matched, 1)
        self.assertEqual(len(devices), 1)
        self.assertEqual(devices[0].ipv4, ["192.0.2.1"])


if __name__ == "__main__":
    unittest.main()
