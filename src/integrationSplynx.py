
from pythonCheck import checkPythonVersion
checkPythonVersion()

import requests
import warnings
import os
import csv
from liblqos_python import exclude_sites, find_ipv6_using_mikrotik, migrate_legacy_site_bandwidth_csv, \
	overrides_network_adjustments_materialized, splynx_api_key, splynx_api_secret, splynx_api_url, splynx_strategy

from integrationCommon import apply_client_bandwidth_multiplier, isIpv4Permitted
import base64
from requests.auth import HTTPBasicAuth
if find_ipv6_using_mikrotik() == True:
	from mikrotikFindIPv6 import pullMikrotikIPv6  
from integrationCommon import NetworkGraph, NetworkNode, NodeType
import os
import csv

def parse_gps_pair(value):
	"""
	Parse a Splynx `gps` string in `lat,lon` form.
	Returns `(latitude, longitude)` or `(None, None)` for malformed data.
	"""
	if value is None:
		return (None, None)
	text = str(value).strip()
	if not text:
		return (None, None)
	parts = [part.strip() for part in text.split(',')]
	if len(parts) != 2:
		return (None, None)
	try:
		latitude = float(parts[0])
		longitude = float(parts[1])
	except (TypeError, ValueError):
		return (None, None)
	if latitude < -90 or latitude > 90 or longitude < -180 or longitude > 180:
		return (None, None)
	return (latitude, longitude)

def build_online_ip_maps(customersOnline):
	"""
	Build maps of service_id -> [ipv4], [ipv6] from customers-online payload.
	"""
	ipv4sForService = {}
	ipv6sForService = {}
	for customerJson in customersOnline:
		ipv4 = customerJson.get('ipv4', '')
		ipv6 = customerJson.get('ipv6', '')
		service_id = customerJson.get('service_id')
		if service_id is None:
			continue
		# Only add non-empty IPv4
		if ipv4 and str(ipv4).strip():
			temp = ipv4sForService.get(service_id, [])
			if ipv4 not in temp:
				temp.append(ipv4)
			ipv4sForService[service_id] = temp
		# Only add non-empty IPv6
		if ipv6 and str(ipv6).strip():
			temp = ipv6sForService.get(service_id, [])
			if ipv6 not in temp:
				temp.append(ipv6)
				ipv6sForService[service_id] = temp
	return ipv4sForService, ipv6sForService


SUSPENDED_CUSTOMER_STATUSES = {"blocked", "disabled"}


def filter_services_for_shapeable_customers(allServices, customers):
	"""
	Drop services whose owning customer is blocked or disabled.

	Splynx can leave an internet service at status 'active' when the customer
	account is blocked. Such a service still carries its old IP, so it must not
	take part in first-wins IP allocation.
	"""
	suspended_ids = {
		customer.get("id")
		for customer in customers
		if str(customer.get("status") or "").strip().lower()
		in SUSPENDED_CUSTOMER_STATUSES
	}
	kept = [
		service for service in allServices
		if service.get("customer_id") not in suspended_ids
	]
	return kept, len(allServices) - len(kept)


def stable_splynx_device_id(service_id, equipment_id=None):
	"""
	Build a deterministic device ID for Splynx-generated shaped devices.

	For the current importer model, each service maps to a single device row, so the
	service ID is the stable identity. The optional equipment_id parameter is reserved
	for a future equipment-aware importer mode.
	"""
	base_id = f"splynx_service_{service_id}"
	if equipment_id is None:
		return base_id
	return f"{base_id}_equipment_{equipment_id}"


def normalize_splynx_graph_id(value):
	"""
	Normalize upstream Splynx IDs into one graph-stable string form.
	"""
	if value in (None, "", 0, "0"):
		return None
	return str(value)


def normalize_splynx_display_name(value, fallback):
	"""
	Normalize upstream Splynx display names while preserving operator text.
	"""
	name = " ".join(str(value or "").split())
	if name:
		return name
	return str(fallback)


def disambiguate_duplicate_hardware_names(hardware_names):
	"""
	Append Splynx hardware IDs only when display names collide.
	"""
	normalized_names = {
		hardware_id: normalize_splynx_display_name(display_name, hardware_id)
		for hardware_id, display_name in hardware_names.items()
	}
	names_by_display = {}
	for hardware_id, display_name in normalized_names.items():
		names_by_display.setdefault(display_name, []).append(hardware_id)

	unique_names = dict(normalized_names)
	for display_name, hardware_ids in names_by_display.items():
		if len(hardware_ids) < 2:
			continue
		for hardware_id in hardware_ids:
			unique_names[hardware_id] = f"{display_name} ({hardware_id})"
	return unique_names


def bandwidth_for_node_name(siteBandwidth, display_name, fallback_name=None):
	"""
	Return bandwidth settings for the displayed node name or its original Splynx name.
	"""
	download, upload, _is_default = bandwidth_for_node_name_with_source(
		siteBandwidth, display_name, fallback_name
	)
	return download, upload


def bandwidth_for_node_name_with_source(siteBandwidth, display_name, fallback_name=None):
	"""
	Like bandwidth_for_node_name, plus whether the value is the 10000/10000
	FALLBACK (no operator override). lqos-74t.209: a fallback is exported as an
	integration default, so AP polling may replace it; an override - even a
	genuine 10000 - is an operator rate.
	"""
	for name in (display_name, fallback_name):
		if name in siteBandwidth:
			return siteBandwidth[name]["download"], siteBandwidth[name]["upload"], False
	return 10000, 10000, True


def supplement_existing_devices_with_online_ips(net, allServices, service_ids_handled, customersOnline, cust_id_to_name, allocated_ipv4s, allocated_ipv6s, device_by_service_id=None):
	"""
	For services already handled (devices created from static IPs), supplement missing
	IPv4/IPv6 from customers-online maps.
	Returns the number of services supplemented.
	"""
	ipv4sForService, ipv6sForService = build_online_ip_maps(customersOnline)
	matched_via_supplementation = 0
	for serviceItem in allServices:
		if serviceItem['id'] in service_ids_handled and serviceItem.get('status') == 'active':
			customer_id = serviceItem.get('customer_id')
			customer_name = cust_id_to_name.get(customer_id, str(customer_id))
			# Use index if provided; else scan nodes
			node = None
			if device_by_service_id and serviceItem['id'] in device_by_service_id:
				node = device_by_service_id[serviceItem['id']]
			else:
				for n in net.nodes:
					if (n.type == NodeType.device and n.displayName == customer_name and n.id >= 200000):
						node = n
						break
			if node is not None:
					needs_supplement = False
					supplemented_ipv4 = []
					supplemented_ipv6 = []
					# IPv4
					if ((not node.ipv4) or len(node.ipv4) == 0 or (len(node.ipv4) == 1 and not str(node.ipv4[0]).strip())) and serviceItem['id'] in ipv4sForService:
						for ipv4 in ipv4sForService[serviceItem['id']]:
							if ipv4 and str(ipv4).strip() and ipv4 not in allocated_ipv4s:
								supplemented_ipv4.append(ipv4)
								allocated_ipv4s[ipv4] = True
								needs_supplement = True
					# IPv6
					if ((not node.ipv6) or len(node.ipv6) == 0 or (len(node.ipv6) == 1 and not str(node.ipv6[0]).strip())) and serviceItem['id'] in ipv6sForService:
						for ipv6 in ipv6sForService[serviceItem['id']]:
							if ipv6 and str(ipv6).strip() and ipv6 not in allocated_ipv6s:
								supplemented_ipv6.append(ipv6)
								allocated_ipv6s[ipv6] = True
								needs_supplement = True
					if needs_supplement:
						if supplemented_ipv4:
							node.ipv4 = supplemented_ipv4
						if supplemented_ipv6:
							node.ipv6 = supplemented_ipv6
						matched_via_supplementation += 1
	return matched_via_supplementation

def create_devices_from_online_for_unhandled_services(net, allServices, service_ids_handled, customersOnline, cust_id_to_name, downloadForTariffID, uploadForTariffID, allocated_ipv4s, allocated_ipv6s, parent_selector=None, device_by_service_id=None, downloadForServiceID=None, uploadForServiceID=None):
	"""
	For services that didn't produce devices via static IPs, create devices for those
	with online IPs. Optionally select a parent node via parent_selector(serviceItem).
	Returns the number of services created via this alternate method.
	"""
	ipv4sForService, ipv6sForService = build_online_ip_maps(customersOnline)
	matched_via_alternate_method = 0
	for service in allServices:
		if service['id'] not in service_ids_handled and service.get('status') == 'active':
			customer_id = service.get('customer_id', service['id'])
			customer_name = cust_id_to_name.get(customer_id, str(customer_id))
			ipv4 = [
				ip for ip in ipv4sForService.get(service['id'], [])
				if ip and str(ip).strip() and ip not in allocated_ipv4s
			]
			ipv6 = [
				ip for ip in ipv6sForService.get(service['id'], [])
				if ip and str(ip).strip() and ip not in allocated_ipv6s
			]
			duplicate_ipv4 = [
				ip for ip in ipv4sForService.get(service['id'], [])
				if ip and str(ip).strip() and ip in allocated_ipv4s
			]
			duplicate_ipv6 = [
				ip for ip in ipv6sForService.get(service['id'], [])
				if ip and str(ip).strip() and ip in allocated_ipv6s
			]
			if duplicate_ipv4 or duplicate_ipv6:
				print(
					f"Client {customer_name} had duplicate online IP(s) "
					f"{', '.join(duplicate_ipv4 + duplicate_ipv6)}. IP omitted."
				)
			if not ipv4 and not ipv6:
				continue
			# Speeds: a FUP/CAP-adjusted service override wins over the tariff.
			service_download = serviceRate(service, downloadForServiceID, downloadForTariffID)
			service_upload = serviceRate(service, uploadForServiceID, uploadForTariffID)
			circuit_id = service['id']
			# Determine parent for the client circuit (AP/Site) if selector provided
			parent_id = None
			if parent_selector is not None:
				try:
					parent_id = parent_selector(service)
				except Exception:
					parent_id = None
			# Create customer circuit node
				customer = NetworkNode(
					type=NodeType.client,
					id=circuit_id,
					parentId=parent_id,
					displayName=customer_name,
				address=customer_name,
				customerName=customer_name,
					download=service_download,
					upload=service_upload
				)
				net.addRawNode(customer)
				# Create device node under the client circuit
				device = NetworkNode(
					id=stable_splynx_device_id(service['id']),
					displayName=customer_name,
					type=NodeType.device,
					parentId=circuit_id,
					mac=service.get('mac', ''),
					ipv4=ipv4,
					ipv6=ipv6
				)
				net.addRawNode(device)
				for ip in ipv4:
					allocated_ipv4s[ip] = True
				for ip in ipv6:
					allocated_ipv6s[ip] = True
				if device_by_service_id is not None:
					device_by_service_id[service['id']] = device
				service_ids_handled.append(service['id'])
				matched_via_alternate_method += 1
	return matched_via_alternate_method

def has_network_sites_in_monitoring(network_sites, monitoring):
	"""
	Return True when Splynx network sites are present and monitoring devices
	actually reference them.
	"""
	if not network_sites:
		return False
	for dev in monitoring:
		if dev.get('network_site_id') not in (None, 0, "0", ""):
			return True
	return False


def strategy_uses_network_sites_topology(strategy_name: str, network_sites, monitoring):
	"""
	Only ap_site should flatten infrastructure onto Splynx Network Sites.

	full mode is expected to preserve the richer monitoring parent hierarchy.
	"""
	return strategy_name == 'ap_site' and has_network_sites_in_monitoring(network_sites, monitoring)


def run_splynx_pipeline(strategy_name: str):
	"""
	Unified pipeline to fetch data, build infrastructure, create static clients,
	supplement with customers-online, and finalize outputs.
	"""
	net = NetworkGraph()
	print(f"Using {strategy_name.upper()} strategy - unified pipeline")
	print("Fetching data from Splynx")
	headers = buildHeaders()
	print("Fetching tariffs from Splynx")
	tariff, downloadForTariffID, uploadForTariffID = getTariffs(headers)
	print("Fetching all customers from Splynx")
	customers = getCustomers(headers)
	print("Fetching online customers from Splynx")
	customersOnline = getCustomersOnline(headers)

	ipForRouter = {}
	nameForRouterID = {}
	routerIdList = []
	sectorForRouter = {}
	monitoring = []
	network_sites = []
	siteBandwidth = buildSiteBandwidths()
	allServices = []
	access_device_ids = set()

	if strategy_name in ("ap_only", "ap_site", "full"):
		print("Fetching routers from Splynx")
		ipForRouter, nameForRouterID, routerIdList = getRouters(headers)
		print("Fetching sectors from Splynx")
		sectorForRouter = getSectors(headers)
		print("Fetching services from Splynx")
		allServices = getAllServices(headers)
		print("Fetching hardware monitoring from Splynx")
		monitoring = getMonitoring(headers)
		print("Fetching network sites from Splynx")
		network_sites = getNetworkSites(headers)
		if not isinstance(network_sites, list):
			print("Warning: network sites response was not a list. Falling back to legacy topology.")
			network_sites = []
	else:
		print("Fetching services from Splynx")
		allServices = getAllServices(headers)

	allServices, suspended_service_count = filter_services_for_shapeable_customers(
		allServices, customers
	)
	if suspended_service_count:
		print(
			f"Excluded {suspended_service_count} service(s) owned by "
			"blocked/disabled customers"
		)

	print("Fetching FUP compiler from Splynx")
	fupByServiceID = getFupCompiler(headers)

	print("Successfully fetched data from Splynx")
	# Precompute access_device IDs from services to improve AP detection
	for service in allServices:
		ad = normalize_splynx_graph_id(service.get('access_device'))
		if ad is not None:
			access_device_ids.add(ad)
	# Build basic customer map
	cust_id_to_name = {c['id']: c['name'] for c in customers}

	# Build FUP/CAP-aware service rate overrides.
	baseDownloadForTariffID, baseUploadForTariffID = buildBaseTariffRates(tariff)
	downloadForServiceID, uploadForServiceID = buildFupRateOverrides(
		allServices,
		fupByServiceID,
		baseDownloadForTariffID,
		baseUploadForTariffID,
	)
	print(
		f"FUP compiler rows: {len(fupByServiceID)} | service rate overrides: "
		f"{len(downloadForServiceID)} down, {len(uploadForServiceID)} up"
	)

	# Build hardware maps for parent selection
	hardware_name = {}
	hardware_raw_name = {}
	hardware_parent = {}
	hardware_type = {}
	hardware_name_extended = {}
	hardware_bandwidth_names = {}
	ap_nodes = {}
	if monitoring:
		for dev in monitoring:
			dev_id = normalize_splynx_graph_id(dev.get('id'))
			if dev_id is None:
				continue
			raw_dev_name = dev.get('title') or dev.get('name') or dev.get('address') or dev.get('ip')
			hardware_raw_name[dev_id] = str(raw_dev_name) if raw_dev_name else str(dev_id)
			dev_name = normalize_splynx_display_name(
				raw_dev_name,
				dev_id,
			)
			hardware_name[dev_id] = dev_name
			parent_id = normalize_splynx_graph_id(dev.get('parent_id'))
			if parent_id is not None:
				hardware_parent[dev_id] = parent_id
			# Determine AP vs Site: prefer access_device flag, fall back to legacy type
			is_ap = False
			if 'access_device' in dev:
				is_ap = dev['access_device'] in (1, True, "1", "true", "True")
			elif 'type' in dev:
				is_ap = (dev['type'] == 5)
			# If services reference this device as an access_device, treat as AP
			if not is_ap and dev_id in access_device_ids:
				is_ap = True
			if is_ap:
				hardware_type[dev_id] = 'AP'
				ap_nodes[dev_id] = dev
			else:
				hardware_type[dev_id] = 'Site'
		for dev in monitoring:
			dev_id = normalize_splynx_graph_id(dev.get('id'))
			if dev_id is None:
				continue
			dev_title = hardware_name.get(dev_id, str(dev_id))
			raw_dev_title = hardware_raw_name.get(dev_id, str(dev_id))
			if 'parent_id' in dev and dev_id in hardware_parent and hardware_parent[dev_id] in hardware_name:
				hardware_name_extended[dev_id] = normalize_splynx_display_name(
					hardware_name[hardware_parent[dev_id]] + "_" + dev_title,
					dev_id,
				)
				hardware_bandwidth_names[dev_id] = (
					hardware_raw_name.get(hardware_parent[dev_id], str(hardware_parent[dev_id]))
					+ "_"
					+ raw_dev_title
				)
			if dev_id not in hardware_name_extended:
				hardware_name_extended[dev_id] = dev_title
				hardware_bandwidth_names[dev_id] = raw_dev_title
		hardware_name_extended = disambiguate_duplicate_hardware_names(hardware_name_extended)

	# Network sites mappings (new Splynx model)
	site_id_to_node_id = {}
	site_id_to_name = {}
	site_id_to_bandwidth_name = {}
	site_id_to_address = {}
	site_id_to_coords = {}
	if network_sites:
		for site in network_sites:
			site_id = site.get('id')
			if site_id is None:
				continue
			node_id = f"ns_{site_id}"
			raw_name = site.get('title') or site.get('description')
			name = normalize_splynx_display_name(raw_name, site_id)
			address = site.get('address') or name
			site_id_to_node_id[site_id] = node_id
			site_id_to_name[site_id] = name
			site_id_to_bandwidth_name[site_id] = str(raw_name) if raw_name else str(site_id)
			site_id_to_address[site_id] = address
			site_id_to_coords[site_id] = parse_gps_pair(site.get('gps'))
		site_id_to_name = disambiguate_duplicate_hardware_names(site_id_to_name)

	def ap_node_id(raw_id):
		return f"ap_{raw_id}"

	use_network_sites = strategy_uses_network_sites_topology(
		strategy_name,
		network_sites,
		monitoring,
	)

	# Infrastructure builder
	def build_infrastructure():
		if strategy_name == 'flat':
			return
		# Prefer network sites only for ap_site. full mode should preserve the
		# richer monitoring parent hierarchy instead of flattening to site -> AP.
		if use_network_sites:
			print(f"Creating site and AP infrastructure using Network Sites ({len(network_sites)} sites)")
			for site_id, node_id in site_id_to_node_id.items():
				nodeName = site_id_to_name.get(site_id, str(site_id))
				address = site_id_to_address.get(site_id, nodeName)
				download, upload, rate_is_default = bandwidth_for_node_name_with_source(
					siteBandwidth,
					nodeName,
					site_id_to_bandwidth_name.get(site_id),
				)
				node = NetworkNode(id=node_id, displayName=nodeName, type=NodeType.site,
					parentId=None, download=download, upload=upload, rateIsDefault=rate_is_default, address=address,
					networkJsonId=f"splynx:network_site:{site_id}",
					latitude=site_id_to_coords.get(site_id, (None, None))[0],
					longitude=site_id_to_coords.get(site_id, (None, None))[1])
				net.addRawNode(node)
			created_ap = 0
			for ap_id, ap_device in ap_nodes.items():
				nodeName = hardware_name_extended.get(ap_id, hardware_name.get(ap_id, str(ap_id)))
				download, upload, rate_is_default = bandwidth_for_node_name_with_source(
					siteBandwidth,
					nodeName,
					hardware_bandwidth_names.get(ap_id),
				)
				parent_id = None
				site_id = ap_device.get('network_site_id')
				if site_id in site_id_to_node_id:
					parent_id = site_id_to_node_id[site_id]
				latitude, longitude = parse_gps_pair(ap_device.get('gps'))
				node = NetworkNode(id=ap_node_id(ap_id), displayName=nodeName, type=NodeType.ap,
					parentId=parent_id, download=download, upload=upload, rateIsDefault=rate_is_default, address=None,
					networkJsonId=f"splynx:ap:{ap_id}",
					latitude=latitude, longitude=longitude)
				net.addRawNode(node)
				attachSplynxDeviceRef(net, node, ap_device.get('ip'))
				created_ap += 1
			print(f"Created {created_ap} AP nodes (Network Sites mode)")
			return
		if strategy_name == 'ap_only':
			print(f"Creating {len(ap_nodes)} AP nodes")
			for ap_id, ap_device in ap_nodes.items():
				nodeName = hardware_name_extended.get(ap_id, hardware_name.get(ap_id, str(ap_id)))
				download, upload, rate_is_default = bandwidth_for_node_name_with_source(
					siteBandwidth,
					nodeName,
					hardware_bandwidth_names.get(ap_id),
				)
				latitude, longitude = parse_gps_pair(ap_device.get('gps'))
				node = NetworkNode(id=ap_id, displayName=nodeName, type=NodeType.ap, parentId=None, download=download, upload=upload, rateIsDefault=rate_is_default, address=None, networkJsonId=f"splynx:ap:{ap_id}", latitude=latitude, longitude=longitude)
				net.addRawNode(node)
				attachSplynxDeviceRef(net, node, ap_device.get('ip'))
			return
		# ap_site and full
		print("Creating site and AP infrastructure")
		createInfrastructureNodes(net, monitoring, hardware_name, hardware_parent, hardware_type, siteBandwidth, hardware_name_extended, hardware_bandwidth_names)

	# Parent selector per strategy
	def select_parent(serviceItem):
		if strategy_name == 'flat':
			return None
		parent_node_id, _ = findBestParentNode(serviceItem, hardware_name, ipForRouter, sectorForRouter)
		if use_network_sites and parent_node_id is not None:
			# In Network Sites mode, AP IDs are prefixed to avoid collisions
			if parent_node_id in ap_nodes:
				return ap_node_id(parent_node_id)
			return None
		if strategy_name == 'ap_only':
			return parent_node_id if (parent_node_id in ap_nodes) else None
		return parent_node_id

	# Run pipeline
	build_infrastructure()
	allocated_ipv4s = {}
	allocated_ipv6s = {}
	service_ids_handled = []
	device_by_service_id = {}
	static_created = 0
	for serviceItem in allServices:
		if serviceItem.get('status') == 'active':
			ipv4_list, ipv6_list = extractServiceIPs(serviceItem, cust_id_to_name, allocated_ipv4s, allocated_ipv6s)
			if ipv4_list or ipv6_list:
				parent_node_id = select_parent(serviceItem)
				circuit_id = createClientAndDevice(
					net, serviceItem, cust_id_to_name, downloadForTariffID, uploadForTariffID, parent_node_id, ipv4_list, ipv6_list,
					downloadForServiceID=downloadForServiceID,
					uploadForServiceID=uploadForServiceID,
				)
				service_ids_handled.append(serviceItem['id'])
				# Last added node is the device
				if net.nodes:
					device_by_service_id[serviceItem['id']] = net.nodes[-1]
				static_created += 1

	# Supplement and fallback using customers-online
	matched_via_supplementation = supplement_existing_devices_with_online_ips(
		net, allServices, service_ids_handled, customersOnline, cust_id_to_name, allocated_ipv4s, allocated_ipv6s, device_by_service_id=device_by_service_id
	)
	matched_via_alternate_method = create_devices_from_online_for_unhandled_services(
		net, allServices, service_ids_handled, customersOnline, cust_id_to_name,
		downloadForTariffID, uploadForTariffID, allocated_ipv4s, allocated_ipv6s,
		parent_selector=select_parent, device_by_service_id=device_by_service_id,
		downloadForServiceID=downloadForServiceID,
		uploadForServiceID=uploadForServiceID,
	)

	# Counters
	print(f"Services (active): {sum(1 for s in allServices if s.get('status')=='active')} | Online sessions: {len(customersOnline)}")
	print(f"Static devices: {static_created} | Supplemented: {matched_via_supplementation} | Fallback-created: {matched_via_alternate_method}")
	print(f"Total client entries: {len(service_ids_handled)}")

	# Finalize
	net.prepareTree()
	net.materializeCompiledTopology("python/splynx", splynx_strategy())

def buildHeaders():
	"""
	Build authorization headers for Splynx API requests using API key and secret.
	"""
	credentials = splynx_api_key() + ':' + splynx_api_secret()
	credentials = base64.b64encode(credentials.encode()).decode()
	return {'Authorization': "Basic %s" % credentials}

def splynx_request(target, headers):
	"""
	Send a GET request to the Splynx API and return the JSON response.
	"""
	base_url = splynx_api_url().strip()
	url = base_url + "/api/2.0/" + target
	verify_tls = True
	if base_url.lower().startswith("http://"):
		verify_tls = False
		warnings.filterwarnings("ignore", message="Unverified HTTPS request")
		print("Warning: splynx_api_url uses http://; TLS verification disabled for redirected HTTPS requests.")
	r = requests.get(url, headers=headers, timeout=120, verify=verify_tls)
	return r.json()

def getTariffs(headers):
	"""
	Retrieve tariff data from Splynx API and calculate download/upload speeds for each tariff.
	"""
	data = splynx_request("admin/tariffs/internet", headers)
	downloadForTariffID = {}
	uploadForTariffID = {}
	try:
		for tariff in data:
			tariffID = tariff['id']
			speed_download = float(tariff['speed_download']) / 1000
			speed_upload = float(tariff['speed_upload']) / 1000
			if ('burst_limit_fixed_down' in tariff) and ('burst_limit_fixed_up' in tariff):
				burstable_down = float(tariff['burst_limit_fixed_down']) / 1000
				burstable_up = float(tariff['burst_limit_fixed_up']) / 1000
				if burstable_down > speed_download:
					speed_download = burstable_down
				if burstable_up > speed_upload:
					speed_upload = burstable_up
			downloadForTariffID[tariffID] = apply_client_bandwidth_multiplier(speed_download)
			uploadForTariffID[tariffID] = apply_client_bandwidth_multiplier(speed_upload)
	except:
		print("Error, bad data returned from Splynx:")
		print(data)
	return (data, downloadForTariffID, uploadForTariffID)

def buildBaseTariffRates(tariffs):
	"""
	Return raw tariff plan rates in Kbps, keyed by tariff ID.
	"""
	downloadForTariffID = {}
	uploadForTariffID = {}
	for tariff in tariffs:
		try:
			downloadForTariffID[tariff['id']] = float(tariff['speed_download'])
			uploadForTariffID[tariff['id']] = float(tariff['speed_upload'])
		except (KeyError, TypeError, ValueError):
			continue
	return downloadForTariffID, uploadForTariffID

def getFupCompiler(headers):
	"""
	Retrieve Splynx FUP compiler rows keyed by service ID.

	`current_download_speed` and `current_upload_speed` are the effective rates
	after Splynx applies, in priority order, overrides, CAP top-ups, FUP rules
	and the base tariff. They are reported in Kbps. Contract:
	https://api-doc.splynx.com/release-6.0.json (FUPCompilerResponse).
	"""
	try:
		data = splynx_request("admin/fup/compiler", headers)
	except Exception as e:
		print(f"Warning: unable to fetch Splynx FUP compiler; FUP rates will not be applied: {e}")
		return {}
	if not isinstance(data, list):
		print("Warning: Splynx FUP compiler returned an unexpected response; FUP rates will not be applied.")
		return {}
	fupByServiceID = {}
	for row in data:
		if not isinstance(row, dict):
			continue
		serviceID = normalize_splynx_graph_id(row.get('service_id'))
		if serviceID is not None:
			fupByServiceID[serviceID] = row
	return fupByServiceID

def buildFupRateOverrides(allServices, fupByServiceID, baseDownloadForTariffID, baseUploadForTariffID):
	"""
	Build per-service shaped-rate overrides from the Splynx FUP compiler.

	Only services whose effective compiler rate differs from the base tariff are
	overridden. Equal rates keep the existing tariff/burst calculation, so plans
	without an active FUP rule are unchanged.
	"""
	downloadForServiceID = {}
	uploadForServiceID = {}
	for service in allServices:
		if service.get('status') != 'active':
			continue
		serviceID = normalize_splynx_graph_id(service.get('id'))
		compiler = fupByServiceID.get(serviceID)
		if compiler is None:
			continue
		if 'current_download_speed' not in compiler and 'current_upload_speed' not in compiler:
			print(f"Warning: Splynx FUP compiler row for service {serviceID} has no current rates; using the tariff rate.")
			continue
		try:
			blocked = int(compiler.get('blocked') or 0)
			currentDownload = float(compiler.get('current_download_speed') or 0)
			currentUpload = float(compiler.get('current_upload_speed') or 0)
		except (TypeError, ValueError):
			print(f"Warning: Splynx FUP compiler returned invalid rates for service {serviceID}; using the tariff rate.")
			continue
		# A blocked FUP service reports no usable rate. Do not feed zero into
		# the shaping path (it clamps to 1 Mbps); block handling is separate.
		if blocked == 1:
			print(f"Warning: Splynx reports service {serviceID} as FUP-blocked; keeping the tariff rate because block handling is not implemented.")
			continue
		tariffID = service.get('tariff_id')
		baseDownload = baseDownloadForTariffID.get(tariffID)
		baseUpload = baseUploadForTariffID.get(tariffID)
		# Splynx reports whole Kbps; exact comparison is intentional.
		if currentDownload > 0 and baseDownload is not None and currentDownload != baseDownload:
			downloadForServiceID[serviceID] = apply_client_bandwidth_multiplier(currentDownload / 1000.0)
		if currentUpload > 0 and baseUpload is not None and currentUpload != baseUpload:
			uploadForServiceID[serviceID] = apply_client_bandwidth_multiplier(currentUpload / 1000.0)
	return downloadForServiceID, uploadForServiceID

def serviceRate(service, serviceOverrides, tariffRates):
	"""
	Return a service override when present, otherwise the tariff rate.
	"""
	serviceID = normalize_splynx_graph_id(service.get('id'))
	if serviceOverrides and serviceID in serviceOverrides:
		return serviceOverrides[serviceID]
	return tariffRates[service['tariff_id']]

def buildSiteBandwidths():
	"""
	Build a dictionary of site bandwidths from operator overrides, with a legacy CSV fallback.
	"""
	siteBandwidth = {}
	try:
		migrate_legacy_site_bandwidth_csv("integrationSplynxBandwidths.csv")
	except Exception as e:
		warnings.warn(
			f"Unable to migrate legacy Splynx bandwidth overrides into lqos_overrides.json: {e}",
			stacklevel=2,
		)

	try:
		for adjustment in overrides_network_adjustments_materialized():
			if adjustment.get('type') != 'adjust_site_speed':
				continue
			name = adjustment.get('site_name', '')
			if not name:
				continue
			download = adjustment.get('download_bandwidth_mbps')
			upload = adjustment.get('upload_bandwidth_mbps')
			if download is None and upload is None:
				continue
			current = siteBandwidth.get(name, {"download": 10000, "upload": 10000})
			if download is not None:
				current["download"] = int(float(download))
			if upload is not None:
				current["upload"] = int(float(upload))
			siteBandwidth[name] = current
	except Exception as e:
		warnings.warn(
			f"Unable to load site bandwidth overrides from lqos_overrides.json: {e}",
			stacklevel=2,
		)

	if os.path.isfile("integrationSplynxBandwidths.csv"):
		with open('integrationSplynxBandwidths.csv') as csv_file:
			csv_reader = csv.reader(csv_file, delimiter=',')
			next(csv_reader)
			for row in csv_reader:
				name, download, upload = row
				download = int(float(download))
				upload = int(float(upload))
				siteBandwidth[name] = {"download": download, "upload": upload}
	return siteBandwidth

def getCustomers(headers):
	"""
	Retrieve all customer data from Splynx API.
	"""
	return splynx_request("admin/customers/customer", headers)

def getCustomersOnline(headers):
	"""
	Retrieve data of currently online customers from Splynx API.
	"""
	return splynx_request("admin/customers/customers-online", headers)

def getRouters(headers):
	"""
	Retrieve router data from Splynx API and build dictionaries for router IPs and names.
	"""
	data = splynx_request("admin/networking/routers", headers)
	routerIdList = []
	ipForRouter = {}
	nameForRouterID = {}
	for router in data:
		routerID = normalize_splynx_graph_id(router.get('id'))
		if routerID is None:
			continue
		if routerID not in routerIdList:
			routerIdList.append(routerID)
		ipForRouter[routerID] = router['ip']
		nameForRouterID[routerID] = router['title']
	print("Router IPs found: " + str(len(ipForRouter)))
	return (ipForRouter, nameForRouterID, routerIdList)

def getSectors(headers):
	"""
	Retrieve sector data from Splynx API and build a dictionary mapping routers to their sectors.
	"""
	data = splynx_request("admin/networking/routers-sectors", headers)
	sectorForRouter = {}
	for sector in data:
		routerID = normalize_splynx_graph_id(sector.get('router_id'))
		if routerID is None:
			continue
		if routerID not in sectorForRouter:
			newList = []
			newList.append(sector)
			sectorForRouter[routerID] = newList
		else:
			newList = sectorForRouter[routerID]
			newList.append(sector)
			sectorForRouter[routerID] = newList
			
	print("Router Sectors found: " + str(len(sectorForRouter)))
	return sectorForRouter

def combineAddress(json):
	"""
	Combine address fields into a single string. If address fields are empty, use ID and name.
	"""
	if 'street_1' in json:
		if json["street_1"] == "" and json["city"] == "" and json["zip_code"] == "":
			return str(json["name"])
		else:
			return json["street_1"] + " " + json["city"] + " " + json["zip_code"]
	else:
		return str(json["name"])

def getAllServices(headers):
	"""
	Retrieve all active internet services from Splynx API.
	"""
	return splynx_request("admin/customers/customer/0/internet-services?main_attributes%5Bstatus%5D=active", headers)

def getAllIPs(headers):
	"""
	Retrieve all used IPv4 and IPv6 addresses from Splynx API and map them to customer IDs.
	"""
	ipv4ByCustomerID = {}
	ipv6ByCustomerID = {}
	allIPv4 = splynx_request("admin/networking/ipv4-ip?main_attributes%5Bis_used%5D=1", headers)
	allIPv6 = splynx_request("admin/networking/ipv6-ip", headers)
	for ipv4 in allIPv4:
		if ipv4['customer_id'] not in ipv4ByCustomerID:
			ipv4ByCustomerID[ipv4['customer_id']] = []
		temp = ipv4ByCustomerID[ipv4['customer_id']]
		temp.append(ipv4['ip'])
		ipv4ByCustomerID[ipv4['customer_id']] = temp
	for ipv6 in allIPv6:
		if ipv6['is_used'] == 1:
			if ipv6['customer_id'] not in ipv6ByCustomerID:
				ipv6ByCustomerID[ipv6['customer_id']] = []
			temp = ipv6ByCustomerID[ipv6['customer_id']]
			temp.append(ipv6['ip'])
			ipv6ByCustomerID[ipv6['customer_id']] = temp
	return (ipv4ByCustomerID, ipv6ByCustomerID)

def getMonitoring(headers):
	return splynx_request("admin/networking/monitoring", headers)

def getNetworkSites(headers):
	"""
	Retrieve network sites data from Splynx API for better topology mapping.
	"""
	return splynx_request("admin/networking/network-sites", headers)

def extractServiceIPs(serviceItem, cust_id_to_name, allocated_ipv4s, allocated_ipv6s):
	"""
	Extract IPv4 and IPv6 addresses from service item, handling duplicates.
	"""
	ipv4_list = []
	ipv6_list = []
	
	# Add primary IPv4
	if serviceItem['ipv4'] != '':
		if serviceItem['ipv4'] not in allocated_ipv4s:
			ipv4_list.append(serviceItem['ipv4'])
			allocated_ipv4s[serviceItem['ipv4']] = True
		else:
			print("Client " + cust_id_to_name[serviceItem['customer_id']] + " had duplicate IP of " + serviceItem['ipv4'] + ". IP omitted.")
	
	# Add IPv4 routes (additional IPs/subnets)
	if 'ipv4_route' in serviceItem and serviceItem['ipv4_route']:
		for ipv4_route in serviceItem['ipv4_route'].split(', '):
			if ipv4_route and ipv4_route.strip():
				if ipv4_route not in allocated_ipv4s:
					ipv4_list.append(ipv4_route)
					allocated_ipv4s[ipv4_route] = True
				else:
					print("Client " + cust_id_to_name[serviceItem['customer_id']] + " had duplicate IPv4 route of " + ipv4_route + ". IP omitted.")
	
	# Add primary IPv6
	if serviceItem['ipv6'] != '':
		if serviceItem['ipv6'] not in allocated_ipv6s:
			ipv6_list.append(serviceItem['ipv6'])
			allocated_ipv6s[serviceItem['ipv6']] = True
		else:
			print("Client " + cust_id_to_name[serviceItem['customer_id']] + " had duplicate IP of " + serviceItem['ipv6'] + ". IP omitted.")
	
	# Add IPv6 delegated prefixes
	if 'ipv6_delegated' in serviceItem and serviceItem['ipv6_delegated']:
		for ipv6_delegation in serviceItem['ipv6_delegated'].split(', '):
			if ipv6_delegation and ipv6_delegation.strip():
				if ipv6_delegation not in allocated_ipv6s:
					ipv6_list.append(ipv6_delegation)
					allocated_ipv6s[ipv6_delegation] = True
				else:
					print("Client " + cust_id_to_name[serviceItem['customer_id']] + " had duplicate IPv6 delegation of " + ipv6_delegation + ". IP omitted.")
	
	return ipv4_list, ipv6_list

def createClientAndDevice(net, serviceItem, cust_id_to_name, downloadForTariffID, uploadForTariffID, parent_node_id, ipv4_list, ipv6_list, downloadForServiceID=None, uploadForServiceID=None):
	"""
	Create client and device nodes for a service.
	"""
	customer_id = serviceItem['customer_id']
	customer_name = cust_id_to_name.get(customer_id, str(customer_id))
	
	# Get service bandwidth. A FUP/CAP-adjusted service override wins over the tariff.
	service_download = serviceRate(serviceItem, downloadForServiceID, downloadForTariffID)
	service_upload = serviceRate(serviceItem, uploadForServiceID, uploadForTariffID)
	
	# Use service ID as unique circuit ID to prevent merging services with different speed plans
	circuit_id = serviceItem['id']
	
	# Create the customer circuit node for each service
	customer = NetworkNode(
		type=NodeType.client,
		id=circuit_id,
		parentId=parent_node_id,
		displayName=customer_name,
		address=customer_name,
		customerName=customer_name,
		download=service_download,
		upload=service_upload
	)
	net.addRawNode(customer)
	
	# Always create a device for each service
	device = NetworkNode(
		id=stable_splynx_device_id(serviceItem['id']),
		displayName=customer_name,
		type=NodeType.device,
		parentId=circuit_id,
		mac=serviceItem['mac'],
		ipv4=ipv4_list,
		ipv6=ipv6_list
	)
	net.addRawNode(device)
	
	return circuit_id

def attachSplynxDeviceRef(net, node, mgmt_ip):
	return net.attachDeviceRef(node, mgmt_ip=mgmt_ip, vendor_hint='splynx')


def createInfrastructureNodes(net, monitoring, hardware_name, hardware_parent, hardware_type, siteBandwidth, hardware_name_extended, hardware_bandwidth_names=None):
	"""
	Create site and AP nodes from monitoring data.
	"""
	monitoring_gps = {}
	monitoring_ips = {}
	for dev in monitoring:
		dev_id = normalize_splynx_graph_id(dev.get('id'))
		if dev_id is not None:
			monitoring_gps[dev_id] = parse_gps_pair(dev.get('gps'))
			monitoring_ips[dev_id] = dev.get('ip')
	for device_num in hardware_name:
		parent_id = None
		if device_num in hardware_parent.keys():
			parent_id = normalize_splynx_graph_id(hardware_parent[device_num])
		nodeName = hardware_name_extended[device_num]
		download, upload, rate_is_default = bandwidth_for_node_name_with_source(
			siteBandwidth,
			nodeName,
			(hardware_bandwidth_names or {}).get(device_num),
		)
		nodeType = hardware_type[device_num]
		latitude, longitude = monitoring_gps.get(device_num, (None, None))
		if nodeType == 'AP':
			node = NetworkNode(id=device_num, displayName=nodeName, type=NodeType.ap,
				parentId=parent_id, download=download, upload=upload, rateIsDefault=rate_is_default, address=None,
				networkJsonId=f"splynx:ap:{device_num}", latitude=latitude, longitude=longitude)
		else:
			node = NetworkNode(id=device_num, displayName=nodeName, type=NodeType.site,
				parentId=parent_id, download=download, upload=upload, rateIsDefault=rate_is_default, address=None,
				networkJsonId=f"splynx:site:{device_num}", latitude=latitude, longitude=longitude)
		net.addRawNode(node)
		if nodeType == 'AP':
			attachSplynxDeviceRef(net, node, monitoring_ips.get(device_num))

def findBestParentNode(serviceItem, hardware_name, ipForRouter, sectorForRouter):
	"""
	Find the best parent node for a service using multiple methods.
	Returns tuple: (parent_node_id, assignment_method)
	"""
	parent_node_id = None
	assignment_method = 'none'
	
	# Method 1: Direct access_device assignment (highest priority)
	access_device = normalize_splynx_graph_id(serviceItem.get('access_device'))
	if access_device is not None:
		if access_device in hardware_name:
			parent_node_id = access_device
			assignment_method = 'access_device'
			return parent_node_id, assignment_method
	
	# Method 2: Router ID assignment
	router_id = normalize_splynx_graph_id(serviceItem.get('router_id'))
	if router_id is not None:
		if router_id in hardware_name:
			parent_node_id = router_id
			assignment_method = 'router_id'
			return parent_node_id, assignment_method
		# Check if router has sectors
		if router_id in sectorForRouter:
			sectors = sectorForRouter[router_id]
			if sectors and len(sectors) > 0:
				# Use first sector as parent
				sector = sectors[0]
				sector_id = normalize_splynx_graph_id(sector.get('id'))
				if sector_id is not None and sector_id in hardware_name:
					parent_node_id = sector_id
					assignment_method = 'sector_id'
					return parent_node_id, assignment_method
	
	return parent_node_id, assignment_method

def createShaper():
	"""
	Main function to route to appropriate strategy based on configuration.
	"""
	try:
		strategy = splynx_strategy().lower()
		print(f"Using Splynx strategy: {strategy}")
		# Unified pipeline for all strategies
		if strategy in ("flat", "ap_only", "ap_site", "full"):
			run_splynx_pipeline(strategy)
		else:
			print(f"Unknown strategy '{strategy}', defaulting to ap_only")
			run_splynx_pipeline('ap_only')
	except Exception as e:
		print(f"Error reading strategy config, defaulting to ap_only: {e}")
		run_splynx_pipeline('ap_only')

def importFromSplynx():
	"""
	Entry point for the script to initiate the Splynx data import and shaper creation process.
	"""
	createShaper()

# Strategy wrappers (single-source): call unified pipeline
def createShaperApOnly():
	return run_splynx_pipeline('ap_only')

def createShaperApSite():
	return run_splynx_pipeline('ap_site')

def createShaperFull():
	return run_splynx_pipeline('full')

def createShaperFlat():
	return run_splynx_pipeline('flat')

if __name__ == '__main__':
	importFromSplynx()
