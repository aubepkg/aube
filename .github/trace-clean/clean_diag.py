# Summarize one aube --diag file from a clean install. Prints one key=value line.
import json, sys
ev = []
for line in open(sys.argv[1]):
    try:
        ev.append(json.loads(line))
    except ValueError:
        pass
def ends(cat, name):
    return [e["t"] for e in ev if e.get("cat") == cat and e.get("name") == name]
def first(cat, name, key="t"):
    for e in ev:
        if e.get("cat") == cat and e.get("name") == name:
            return e[key]
    return None
total = first("install", "total", "dur") or 0
resolve_end = first("install", "resolve_end") or 0
spawn = first("install", "materialize_spawn") or resolve_end
primer = len(ends("resolver", "packument_primer_hit"))
network = len(ends("resolver", "packument_network_hit"))
pk_bytes = sum((e.get("meta") or {}).get("bytes", 0) for e in ev
               if e.get("cat") == "registry" and e.get("name") == "http_body_read")
tars = [e for e in ev if e.get("cat") == "fetch" and e.get("name") == "tarball"]
tar_end = max((e["t"] for e in tars), default=resolve_end)
osv = [e for e in ev if e.get("cat") == "registry" and e.get("name", "").startswith("osv")]
osv_end = max((e["t"] for e in osv), default=spawn)
osv_start = min((e["t"] - e["dur"] for e in osv), default=spawn)
bloom = sum(e["dur"] for e in osv if e["name"] == "osv_bloom_prefilter")
live = sum(e["dur"] for e in osv if e["name"] == "osv_live_check")
early = sum(e["dur"] for e in osv if e["name"] == "osv_early_check")
early_n = sum(1 for e in osv if e["name"] == "osv_early_check")
last_early = max((e["t"] - e["dur"] for e in osv if e["name"] == "osv_early_check"), default=0)
early_pairs = sum((e.get("meta") or {}).get("pairs", 0) for e in osv if e["name"] == "osv_early_check")
fetch_await = first("install", "phase_fetch_await", "dur") or 0
exposed = max(0.0, osv_end - max(spawn, tar_end))
print(f"total={total:.0f} resolve={resolve_end:.0f} primer={primer} network={network} "
      f"pk_mb={pk_bytes/1e6:.1f} tarballs={len(tars)} tar_tail={tar_end-resolve_end:.0f} "
      f"osv_start={osv_start:.0f} osv_end={osv_end:.0f} bloom={bloom:.0f} early={early:.0f} early_n={early_n} early_pairs={early_pairs} last_early_start={last_early:.0f} live={live:.0f} "
      f"osv_exposed={exposed:.0f} fetch_await={fetch_await:.0f} osv_spans={'+'.join(e['name'] for e in osv)}")
