from pythonCheck import checkPythonVersion
checkPythonVersion()
import base64
import re
import requests
from urllib.parse import urlsplit, urlunsplit

from liblqos_python import (
	generated_pn_download_mbps,
	generated_pn_upload_mbps,
	find_ipv6_using_mikrotik,
	powercode_api_key,
	powercode_api_url,
	upstream_bandwidth_capacity_download_mbps,
	upstream_bandwidth_capacity_upload_mbps,
)
if find_ipv6_using_mikrotik() == True:
	from mikrotikFindIPv6 import pullMikrotikIPv6
from integrationCommon import NetworkGraph, NetworkNode, NodeType, apply_client_bandwidth_multiplier
from urllib3.exceptions import InsecureRequestWarning

POWERCODE_DEFAULT_PORT = 444
PRESEEM_PATH = "/api/preseem/index.php"
UAPI_EQUIPMENT_PATH = "/uapi/equipment/Equipments"
UAPI_SITES_PATH = "/uapi/network/Sites"

# Powercode equipment "type" values that carry a subscriber circuit. Keep the
# historical list to avoid changing which devices are shaped; the detailed
# equipment_type from the REST API is only used to discover the AP/site chain.
ACCEPTABLE_EQUIPMENT_TYPES = {
	"Customer Owned Equipment",
	"Managed Routers",
	"Router",
	"CPE",
}

_AP_PATTERN = re.compile(r"\baccess\s+point\b|\bap\b", re.IGNORECASE)


def powercodeBaseUrl() -> str:
	"""Return the Powercode host root, always with the API port.

	Operators historically set ``powercode_api_url`` to a bare host (the old
	code appended ``:444/api/preseem/index.php``). Accept a bare host, a host
	with a port, or a URL with a path, and normalise it to the API root.
	"""
	raw = (powercode_api_url() or "").strip().rstrip("/")
	if not raw:
		raise ValueError("powercode_api_url is not configured")
	if "://" not in raw:
		raw = "https://" + raw
	parts = urlsplit(raw)
	if not parts.netloc:
		raise ValueError(f"powercode_api_url is invalid: {raw!r}")
	netloc = parts.netloc
	if parts.port is None:
		netloc = f"{netloc}:{POWERCODE_DEFAULT_PORT}"
	return urlunsplit((parts.scheme or "https", netloc, "", "", ""))


def _preseemRequest(action: str):
	headers = {'Content-Type': 'application/x-www-form-urlencoded'}
	data = {
		'apiKey': powercode_api_key(),
		'action': action,
	}
	# The Preseem-compatibility endpoint historically uses a self-signed
	# certificate on some Powercode installs; keep verification off there.
	response = requests.post(
		powercodeBaseUrl() + PRESEEM_PATH,
		data=data,
		headers=headers,
		verify=False,
		timeout=30,
	)
	response.raise_for_status()
	return response.json()


def _uapiHeaders() -> dict:
	key = powercode_api_key() or ""
	token = base64.b64encode(key.encode("utf-8")).decode("ascii")
	return {
		"Authorization": f"Basic {token}",
		"Accept": "application/json",
	}


def _uapiGet(path: str):
	response = requests.get(
		powercodeBaseUrl() + path,
		headers=_uapiHeaders(),
		timeout=60,
	)
	response.raise_for_status()
	return response.json()


def getCustomerInfo():
	return _preseemRequest('list_customers')


def getListServices():
	servicesDict = {}
	for service in _preseemRequest('list_services'):
		rate_down = service.get('rate_down')
		rate_up = service.get('rate_up')
		if not rate_down or not rate_up:
			continue
		# The Preseem payload has used both integer and string service IDs.
		# Normalise to a string so lookups from equipment.service_id work.
		servicesDict[str(service['id'])] = {
			'downloadMbps': apply_client_bandwidth_multiplier(int(float(rate_down)) / 1000),
			'uploadMbps': apply_client_bandwidth_multiplier(int(float(rate_up)) / 1000),
		}
	return servicesDict


def _equipmentScore(row: dict) -> tuple:
	return (
		1 if row.get('site_id') not in (None, '', 0) else 0,
		1 if row.get('parent_equipment_id') not in (None, '', 0) else 0,
	)


def getEquipmentHierarchy() -> dict:
	"""Bulk equipment rows, keyed by equipment id.

	The bulk endpoint is the only reliable way to read site_id and
	parent_equipment_id; the single-equipment endpoint currently returns 500
	on some Powercode installs.
	"""
	payload = _uapiGet(UAPI_EQUIPMENT_PATH) or {}
	rows = ((payload.get('Response') or {}).get('equipment')) or []
	equipment = {}
	for row in rows:
		try:
			equipment_id = int(row['id'])
		except (KeyError, TypeError, ValueError):
			continue
		existing = equipment.get(equipment_id)
		# Duplicate ids exist in the wild. Prefer the row carrying the most
		# hierarchy information, then keep the first for determinism.
		if existing is None or _equipmentScore(row) > _equipmentScore(existing):
			equipment[equipment_id] = row
	return equipment


def getSites() -> dict:
	payload = _uapiGet(UAPI_SITES_PATH) or {}
	rows = ((payload.get('Response') or {}).get('sites')) or []
	sites = {}
	for row in rows:
		try:
			sites[int(row['id'])] = row
		except (KeyError, TypeError, ValueError):
			continue
	return sites


def _isAccessPoint(row: dict) -> bool:
	equipment_type = str(row.get('equipment_type') or '').strip()
	return bool(_AP_PATTERN.search(equipment_type))


def _walkToAccessPoint(equipment_id, hierarchy: dict):
	seen = set()
	try:
		current_id = int(equipment_id)
	except (TypeError, ValueError):
		return None
	while current_id not in seen:
		seen.add(current_id)
		current = hierarchy.get(current_id)
		if current is None:
			return None
		if _isAccessPoint(current):
			return current
		parent_id = current.get('parent_equipment_id')
		if parent_id in (None, '', 0):
			return None
		try:
			current_id = int(parent_id)
		except (TypeError, ValueError):
			return None
	return None


def _equipmentSortKey(row: dict) -> int:
	try:
		return int(row.get('id') or 0)
	except (TypeError, ValueError):
		return 0


def _resolveAccessPoint(customer_equipment, acceptable_equipment, hierarchy: dict):
	"""Find the AP serving a customer's circuit.

	Prefer an AP discovered through a device we actually shape, then fall back
	to any of the customer's equipment. Sorting by equipment id keeps the
	result deterministic for the small number of multi-AP circuits.
	"""
	for equipment_rows in (acceptable_equipment, customer_equipment):
		for equipment in sorted(equipment_rows, key=_equipmentSortKey):
			ap = _walkToAccessPoint(equipment.get('id'), hierarchy)
			if ap is not None:
				return ap
	return None


def _intOrNone(value):
	try:
		return int(value)
	except (TypeError, ValueError):
		return None


def _uniqueDisplayName(name, used_names: set, fallback: str) -> str:
	candidate = str(name or '').strip() or fallback
	if candidate not in used_names:
		used_names.add(candidate)
		return candidate
	suffix = 2
	while f"{candidate} ({suffix})" in used_names:
		suffix += 1
	candidate = f"{candidate} ({suffix})"
	used_names.add(candidate)
	return candidate


def _passThroughRateMbps() -> tuple:
	"""Rate for topology-only site/AP nodes.

	Powercode does not return per-AP or per-site bandwidth in these
	endpoints. Use the largest configured capacity so an intermediate node
	never becomes an accidental bottleneck; real AP caps come from polling or
	operator overrides.
	"""
	download = max(
		int(upstream_bandwidth_capacity_download_mbps()),
		int(generated_pn_download_mbps()),
		1,
	)
	upload = max(
		int(upstream_bandwidth_capacity_upload_mbps()),
		int(generated_pn_upload_mbps()),
		1,
	)
	return download, upload


def _deviceNodeId(customer_id: str, equipment_id) -> str:
	return f"c_{customer_id}_s__d_{equipment_id}"


def _loadTopology() -> tuple:
	hierarchy = {}
	sites = {}
	try:
		hierarchy = getEquipmentHierarchy()
		print(f"Loaded {len(hierarchy)} equipment records from the Powercode REST API")
	except Exception as exc:
		print(f"Powercode REST equipment lookup failed; AP/site associations will be skipped: {exc}")
	try:
		sites = getSites()
		print(f"Loaded {len(sites)} network sites from the Powercode REST API")
	except Exception as exc:
		print(f"Powercode REST site lookup failed; APs will be attached at the root: {exc}")
	return hierarchy, sites


def _selectCustomerName(customer: dict, customer_id: str) -> str:
	name = str(customer.get('name') or '').strip()
	if name:
		return name
	name = str(customer.get('company_name') or '').strip()
	return name or customer_id


def _customerIsImportable(customer: dict) -> bool:
	customer_id = str(customer.get('id', '')).strip()
	if not customer_id or customer_id == '1':
		return False
	return customer.get('status') == 'Active'


def createShaper():
	net = NetworkGraph()
	requests.packages.urllib3.disable_warnings(category=InsecureRequestWarning)
	print("Fetching data from Powercode")

	customerInfo = getCustomerInfo()
	allServices = getListServices()
	equipmentHierarchy, sites = _loadTopology()

	customerRecords = []
	seenCustomerIds = set()
	for customer in customerInfo:
		if not _customerIsImportable(customer):
			continue
		customer_id = str(customer.get('id', '')).strip()
		if customer_id in seenCustomerIds:
			continue
		seenCustomerIds.add(customer_id)

		customer_equipment = customer.get('equipment') or []
		acceptable_equipment = []
		download = None
		upload = None
		for equipment in customer_equipment:
			if equipment.get('type') not in ACCEPTABLE_EQUIPMENT_TYPES:
				continue
			service = allServices.get(str(equipment.get('service_id')))
			if service is None:
				continue
			acceptable_equipment.append(equipment)
			# Preserve the historical last-service-wins behaviour for circuits
			# that carry more than one shaped device.
			download = service['downloadMbps']
			upload = service['uploadMbps']

		if not acceptable_equipment:
			continue

		customerRecords.append({
			'id': customer_id,
			'name': _selectCustomerName(customer, customer_id),
			'devices': acceptable_equipment,
			'equipment': customer_equipment,
			'download': download,
			'upload': upload,
			'ap': _resolveAccessPoint(customer_equipment, acceptable_equipment, equipmentHierarchy),
		})

	# Only materialise the infrastructure nodes that actually carry a circuit.
	usedSites = {}
	usedAps = {}
	for record in customerRecords:
		ap = record['ap']
		if not ap:
			continue
		ap_id = _intOrNone(ap.get('id'))
		if ap_id is None:
			continue
		usedAps[ap_id] = ap
		site_id = _intOrNone(ap.get('site_id'))
		if site_id is not None and site_id in sites:
			usedSites[site_id] = sites[site_id]

	site_rate_down, site_rate_up = _passThroughRateMbps()

	site_node_ids = {}
	site_names = set()
	for site_id in sorted(usedSites):
		site = usedSites[site_id]
		node_id = f"pc_site_{site_id}"
		site_node_ids[site_id] = node_id
		net.addRawNode(NetworkNode(
			id=node_id,
			displayName=_uniqueDisplayName(site.get('name'), site_names, f"Site {site_id}"),
			parentId="",
			type=NodeType.site,
			download=site_rate_down,
			upload=site_rate_up,
			# Powercode does not supply a real site rate. Mark it as an
			# integration default so AP polling may replace it (lqos-74t.209).
			rateIsDefault=True,
			networkJsonId=f"powercode:site:{site_id}",
			latitude=site.get('latitude'),
			longitude=site.get('longitude'),
		))

	ap_node_ids = {}
	ap_names = set()
	for ap_id in sorted(usedAps):
		ap = usedAps[ap_id]
		site_id = _intOrNone(ap.get('site_id'))
		node_id = f"pc_ap_{ap_id}"
		ap_node_ids[ap_id] = node_id
		net.addRawNode(NetworkNode(
			id=node_id,
			displayName=_uniqueDisplayName(ap.get('name'), ap_names, f"AP {ap_id}"),
			parentId=site_node_ids.get(site_id, ""),
			type=NodeType.ap,
			download=site_rate_down,
			upload=site_rate_up,
			# Same as the site: a placeholder until polling/operator override
			# supplies a measured capacity.
			rateIsDefault=True,
			networkJsonId=f"powercode:ap:{ap_id}",
		))

	resolved_with_ap = 0
	for record in customerRecords:
		ap = record['ap']
		parent_id = ""
		if ap:
			parent_id = ap_node_ids.get(_intOrNone(ap.get('id')), "")
			if parent_id:
				resolved_with_ap += 1

		net.addRawNode(NetworkNode(
			type=NodeType.client,
			id=record['id'],
			displayName=record['name'],
			parentId=parent_id,
			address='',
			customerName=record['name'],
			download=record['download'],
			upload=record['upload'],
		))
		for equipment in record['devices']:
			net.addRawNode(NetworkNode(
				id=_deviceNodeId(record['id'], equipment.get('id')),
				displayName=str(equipment.get('name') or ''),
				type=NodeType.device,
				parentId=record['id'],
				mac=str(equipment.get('mac_address') or ''),
				ipv4=[str(equipment.get('ip_address') or '')],
				ipv6=[],
			))

	print(f"Imported {len(customerRecords)} customers")
	if equipmentHierarchy:
		print(f"Resolved {resolved_with_ap}/{len(customerRecords)} customers to an access point")
		print(f"Linked {len(usedSites)} sites and {len(usedAps)} access points")
	net.prepareTree()
	net.materializeCompiledTopology("python/powercode", "full")


def importFromPowercode():
	#createNetworkJSON()
	createShaper()


if __name__ == '__main__':
	importFromPowercode()
