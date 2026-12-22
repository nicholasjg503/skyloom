#!/usr/bin/env python3
"""End-to-end test of a running server, using only the standard library.

usage: e2e.py <skyloom binary> <folder with a dozen overlapping photos>
"""
import http.client, io, json, math, os, struct, subprocess, sys, tempfile, time, uuid, zipfile

exe, photos = sys.argv[1:3]
tmp = tempfile.mkdtemp(prefix="skyloom-e2e-")


def serve():
    global srv, port
    srv = subprocess.Popen([exe, "serve", "--data", tmp + "/data", "--listen", "127.0.0.1:0"], stdout=subprocess.PIPE, text=True)
    port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])


serve()
passed = 0


def call(method, path, body=None, token=None, headers=None, raw=False):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    h = dict(headers or {})
    if token:
        h["Authorization"] = "JWT " + token
    if isinstance(body, (dict, list)):
        body = json.dumps(body)
        h.setdefault("Content-Type", "application/json")
    c.request(method, path, body, h)
    r = c.getresponse()
    b = r.read()
    c.close()
    if raw:
        return r.status, b, {k.lower(): v for k, v in r.getheaders()}
    try:
        return r.status, json.loads(b) if b else None
    except ValueError:
        return r.status, b


def form(fields, files):
    bd = uuid.uuid4().hex
    o = io.BytesIO()
    for k, v in fields.items():
        o.write(f'--{bd}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode())
    for k, n, b in files:
        o.write(f'--{bd}\r\nContent-Disposition: form-data; name="{k}"; filename="{n}"\r\nContent-Type: application/octet-stream\r\n\r\n'.encode() + b + b"\r\n")
    o.write(f"--{bd}--\r\n".encode())
    return o.getvalue(), {"Content-Type": "multipart/form-data; boundary=" + bd}


def ok(name, cond, got=""):
    global passed
    if not cond:
        raise SystemExit(f"FAILED: {name} {str(got)[:600]}")
    passed += 1
    print("ok  ", name)


def wait(path, token, until, limit=400):
    t0 = time.time()
    while time.time() - t0 < limit:
        s, t = call("GET", path, token=token)
        if t["status"] in until:
            return t
        time.sleep(0.3)
    raise SystemExit("FAILED: timed out waiting for " + path)


try:
    # Accounts
    ok("needs setup", call("GET", "/api/setup")[1] == {"needed": True})
    ok("short password refused", call("POST", "/api/setup", {"username": "ann", "password": "short"})[0] == 400)
    ok("setup", call("POST", "/api/setup", {"username": "ann", "password": "correct horse"})[0] == 200)
    ok("setup only once", call("POST", "/api/setup", {"username": "eve", "password": "correct horse"})[0] == 403)
    ok("wrong password", call("POST", "/api/token-auth/", {"username": "ann", "password": "wrong horse"})[0] == 400)
    s, v = call("POST", "/api/token-auth/", *[f"username=ann&password=correct+horse"], headers={"Content-Type": "application/x-www-form-urlencoded"})
    ok("token from a form post", s == 200, v)
    ann = v["token"]
    ok("add person", call("POST", "/api/admin/users/", {"username": "bob", "password": "battery staple"}, ann)[0] == 201)
    bob = call("POST", "/api/token-auth/", {"username": "bob", "password": "battery staple"})[1]["token"]
    ok("members cannot manage people", call("GET", "/api/admin/users/", token=bob)[0] == 403)
    ok("anonymous refused", call("GET", "/api/projects/")[0] == 401, call("GET", "/api/projects/"))
    s, b, h = call("POST", "/api/login", {"username": "ann", "password": "correct horse"}, raw=True)
    ck = h["set-cookie"].split(";")[0]
    ok("cookie is protected", "HttpOnly" in h["set-cookie"] and "SameSite" in h["set-cookie"], h["set-cookie"])
    ok("cross-site write refused", call("POST", "/api/projects/", {"name": "x"}, headers={"Cookie": ck, "Origin": "http://evil.example"})[0] == 403)
    ok("same-site write accepted", call("POST", "/api/projects/", {"name": "x"}, headers={"Cookie": ck, "Origin": f"http://127.0.0.1:{port}"})[0] == 201)

    # Projects
    s, p = call("POST", "/api/projects/", {"name": "Farm"}, ann)
    ok("create project", s == 201 and p["permissions"] == ["view", "add", "change", "delete"], p)
    P = f"/api/projects/{p['id']}"
    ok("private to its owner", call("GET", P + "/", token=bob)[0] == 404)
    ok("share", call("POST", P + "/shares", {"username": "bob"}, ann)[0] == 200)
    ok("shared, view only", call("GET", P + "/", token=bob)[1]["permissions"] == ["view"])
    ok("viewer cannot rename", call("PATCH", P + "/", {"name": "Mine"}, bob)[0] == 403)

    # Upload the way WebODM scripts do
    names = sorted(os.listdir(photos))
    read = lambda n: open(os.path.join(photos, n), "rb").read()
    opts = json.dumps([{"name": "quality", "value": "fast"}, {"name": "dsm", "value": True}])
    ok("two photos refused", call("POST", P + "/tasks/", *form({}, [("images", n, read(n)) for n in names[:2]]) and [form({}, [("images", n, read(n)) for n in names[:2]])[0]], ann, form({}, [])[1])[0] == 400)
    b, h = form({"partial": "true", "name": "Field", "options": opts}, [])
    s, t = call("POST", P + "/tasks/", b, ann, h)
    ok("create partial task", s == 201 and t["partial"], t)
    T = f"{P}/tasks/{t['id']}"
    for n in names:
        b, h = form({}, [("images", n, read(n))])
        s, v = call("POST", T + "/upload/", b, ann, h)
        assert s == 200, v
    for bad in ("../../evil.sh", "x.html", ".jpg", "a.php"):
        b, h = form({}, [("images", bad, b"x")])
        ok(f"file name {bad} refused", call("POST", T + "/upload/", b, ann, h)[0] == 400)
    b, h = form({}, [("images", "../../../escape.jpg", read(names[0]))])
    call("POST", T + "/upload/", b, ann, h)
    ok("path in a file name is dropped", os.path.isfile(f"{tmp}/data/tasks/{t['id']}/images/escape.jpg"), subprocess.getoutput(f"find {tmp} -name escape.jpg"))
    os.remove(f"{tmp}/data/tasks/{t['id']}/images/escape.jpg")
    ok("commit", call("POST", T + "/commit/", {}, ann)[0] == 200)

    # Cancel and restart
    wait(T + "/", ann, [20])
    time.sleep(1)
    ok("cancel", call("POST", T + "/cancel/", {}, ann)[1] == {"success": True})
    wait(T + "/", ann, [50], 15)
    time.sleep(0.5)
    ok("engine stopped", subprocess.run(["pgrep", "-f", t["id"]], capture_output=True).stdout == b"")
    ok("restart", call("POST", T + "/restart/", {}, ann)[0] == 200)
    t0 = time.time()
    t = wait(T + "/", ann, [30, 40])
    ok(f"processed {len(names)} photos in {time.time() - t0:.1f} s", t["status"] == 40, t["last_error"])
    st = t["statistics"]
    ok("statistics", st["photos_placed"] >= len(names) - 1 and st["area"] > 100 and t["epsg"] > 32600, st)
    ok("log", b"Orthophoto" in call("GET", T + "/output/?line=0", token=ann, raw=True)[1] or len(call("GET", T + "/output/?line=0", token=ann, raw=True)[1]) > 100)

    # Files
    for a in t["available_assets"]:
        s, b, h = call("GET", f"{T}/download/{a}", token=bob, raw=True)
        ok(f"download {a} ({len(b) / 1e6:.1f} MB)", s == 200 and len(b) > 10 and "attachment" in h["content-disposition"], s)
        if a == "all.zip":
            whole = b
    z = zipfile.ZipFile(io.BytesIO(whole))
    ok("zip is sound", z.testzip() is None and "odm_dem/dsm.tif" in z.namelist() and not any(n.startswith("viewer") for n in z.namelist()), z.namelist())
    ok("download needs access", call("GET", f"{T}/download/dsm.tif")[0] in (401, 404))
    for bad in ("..%2f..%2f..%2fskyloom.db", "%2e%2e/%2e%2e/%2e%2e/skyloom.db", "/etc/passwd"):
        ok("no escape by " + bad, call("GET", f"{T}/assets/{bad}", token=ann, raw=True)[0] in (400, 404))
    s, b, h = call("GET", T + "/3d/cloud", token=ann, headers={"Range": "bytes=0-79"}, raw=True)
    ok("cloud range", s == 206 and b[:4] == b"SKPC" and len(b) == 80, (s, b[:8]))
    ok("photo thumbnail", call("GET", f"{T}/images/thumbnail/{names[0]}?size=320", token=ann, raw=True)[1][:2] == b"\xff\xd8")

    # Tiles, at the first photo position that is well inside the map
    def tile(l, lon, lat, up, q=""):
        s, tj = call("GET", f"{T}/{l}/tiles.json", token=ann)
        z = tj["maxzoom"] - up
        x = int((lon + 180) / 360 * 2**z)
        y = int((1 - math.asinh(math.tan(math.radians(lat))) / math.pi) / 2 * 2**z)
        t1 = time.time()
        s, b, h = call("GET", f"{T}/{l}/tiles/{z}/{x}/{y}.png{q}", token=ann, raw=True)
        return s, b, 1000 * (time.time() - t1), f"{T}/{l}/tiles/{z}/{x}/{y}"

    shots = call("GET", f"{T}/assets/odm_report/shots.geojson", token=ann)[1]["features"]
    spots = [f["geometry"]["coordinates"][:2] for f in shots]
    lon, lat = max(spots, key=lambda p: len(tile("dsm", *p, 1)[1]))
    for l in ("orthophoto", "dsm", "dtm"):
        s, b, ms, url = tile(l, lon, lat, 1, "" if l == "orthophoto" else "?color_map=viridis&hillshade=1")
        ok(f"{l} tile, {len(b)} bytes in {ms:.0f} ms", s == 200 and len(b) > 1000, (s, b[:200]))
    ok("plant index tile", len(call("GET", tile("orthophoto", lon, lat, 1)[3] + "?formula=VARI&rescale=-0.2,0.4", token=ann, raw=True)[1]) > 500)
    ok("bad formula explained", call("GET", tile("orthophoto", lon, lat, 1)[3] + "?formula=R%2B%2B", token=ann)[0] == 400)
    ok("bad numbers", call("GET", f"{T}/dsm/tiles/99/0/0", token=ann)[0] == 400)

    # Measuring
    d = 0.0002
    ring = [[lon - d, lat - d], [lon + d, lat - d], [lon + d, lat + d], [lon - d, lat + d], [lon - d, lat - d]]
    s, v = call("POST", T + "/measure/volume", {"area": {"type": "Polygon", "coordinates": [ring]}}, bob)
    want = (0.0004 * 111320 * math.cos(math.radians(lat))) * (0.0004 * 111050)
    ok("volume area", s == 200 and abs(v["area"] + v["missing_area"] - want) / want < 0.02, (v, want))
    s, v = call("POST", T + "/measure/profile", {"line": [ring[0], ring[2]]}, bob)
    ok("profile", s == 200 and len(v["distance"]) == len(v["dsm"]) > 50, v)
    s, v = call("GET", T + "/dtm/contours?interval=1", token=bob)
    ok("contours", s == 200 and len(v["features"]) > 0, v)

    # Conversion
    for body in ({"format": "gtiff", "epsg": 3857}, {"format": "jpg"}, {"format": "png", "epsg": 4326}):
        s, v = call("POST", T + "/orthophoto/export", body, ann)
        i = v["celery_task_id"]
        while not (c := call("GET", f"/api/workers/check/{i}", token=ann)[1])["ready"]:
            time.sleep(0.2)
        s, b, h = call("GET", f"/api/workers/get/{i}", token=ann, raw=True)
        ok(f"convert to {body}", s == 200 and len(b) > 10000, (c, s))
        ok("only for the person who asked", call("GET", f"/api/workers/get/{i}", token=bob)[0] == 404)
    ok("unknown EPSG", call("POST", T + "/dsm/export", {"epsg": 999999}, ann)[0] == 400)

    # Public link
    ok("not public yet", call("GET", T + "/")[0] in (401, 404))
    ok("viewer cannot publish", call("PATCH", T + "/", {"public": True}, bob)[0] == 403)
    call("PATCH", T + "/", {"public": True}, ann)
    ok("public link", call("GET", T + "/")[1]["can_edit"] is False and call("GET", T + "/dsm/metadata")[0] == 200)
    ok("public is read only", call("PATCH", T + "/", {"name": "x"})[0] in (401, 403))

    # Import
    b, h = form({"name": "Copy"}, [("file", "all.zip", whole)])
    s, v = call("POST", P + "/tasks/import", b, ann, h)
    ok("import all.zip", s == 201 and v["status"] == 40 and set(t["available_assets"]) == set(v["available_assets"]), v)
    C = f"{P}/tasks/{v['id']}"
    s, b, h = call("GET", C + "/3d/cloud", token=ann, raw=True)
    ok("cloud is rebuilt for imports", s == 200 and struct.unpack_from("<Q", b, 8)[0] * 16 + 64 == len(b), (s, len(b)))
    ok("import without photos cannot restart", call("POST", C + "/restart/", {}, ann)[0] == 400)
    bad = io.BytesIO()
    with zipfile.ZipFile(bad, "w") as z:
        z.writestr("../../../../pwned.txt", "x")
        z.writestr("odm_dem/dsm.tif", "not a tiff")
    b, h = form({}, [("file", "all.zip", bad.getvalue())])
    s, v = call("POST", P + "/tasks/import", b, ann, h)
    ok("unsafe zip stays inside", not subprocess.getoutput(f"find {tmp} /tmp -maxdepth 6 -name pwned.txt 2>/dev/null | grep -v /assets/"), v)
    b, h = form({}, [("file", "all.zip", b"junk")])
    ok("junk zip refused", call("POST", P + "/tasks/import", b, ann, h)[0] == 400)

    # Unusable photos
    b, h = form({"name": "Junk"}, [("images", f"{i}.jpg", b"not a photo") for i in range(4)])
    s, v = call("POST", P + "/tasks/", b, ann, h)
    v = wait(f"{P}/tasks/{v['id']}/", ann, [30, 40], 30)
    ok("junk photos fail with a reason: " + v["last_error"], v["status"] == 30 and v["last_error"], v)

    good = [("images", n, read(n)) for n in names[6:12]]
    b, h = form({"name": "One damaged", "options": opts}, good + [("images", "torn.jpg", read(names[0])[:90000]), ("images", "junk.jpg", b"junk")])
    s, v = call("POST", P + "/tasks/", b, ann, h)
    v = wait(f"{P}/tasks/{v['id']}/", ann, [30, 40], 60)
    log = call("GET", f"{P}/tasks/{v['id']}/output/", token=ann, raw=True)[1]
    ok("damaged photos are skipped", v["status"] == 40 and b"skipped junk.jpg" in log, (v["last_error"], log))

    # The server dies in the middle of a job
    b, h = form({"name": "Interrupted", "options": opts}, good)
    s, v = call("POST", P + "/tasks/", b, ann, h)
    v = wait(f"{P}/tasks/{v['id']}/", ann, [20], 20)
    time.sleep(1)
    srv.kill()
    srv.wait()
    time.sleep(0.3)
    ok("engine stops with the server", subprocess.run(["pgrep", "-f", v["id"]], capture_output=True).stdout == b"")
    serve()
    v = wait(f"{P}/tasks/{v['id']}/", ann, [30, 40], 60)
    ok("job is run again after a restart", v["status"] == 40, v["last_error"])

    # Everything else
    ok("options", len(call("GET", "/api/processingnodes/options/", token=ann)[1]) > 5)
    ok("presets", len(call("GET", "/api/presets/", token=ann)[1]) >= 3)
    ok("nodes", call("GET", "/api/processingnodes/", token=ann)[1][0]["online"])
    ok("unreachable node refused", call("POST", "/api/processingnodes/", {"hostname": "127.0.0.1", "port": 1}, ann)[0] == 400)
    ok("page", b"<div id=\"app\">" in call("GET", "/project/1", raw=True)[1])
    ok("unknown API path", call("GET", "/api/nope")[0] == 404)
    ok("delete task", call("DELETE", T + "/", token=ann)[0] == 200 and call("GET", T + "/", token=ann)[0] == 404)
    ok("delete project", call("DELETE", P + "/", token=ann)[0] == 204)
    time.sleep(0.5)
    ok("files are gone", os.listdir(tmp + "/data/tasks") == [], os.listdir(tmp + "/data/tasks"))
    print(f"\nAll {passed} checks passed")
finally:
    srv.terminate()
    srv.wait()
    import shutil
    shutil.rmtree(tmp, ignore_errors=True)
