# Skyloom

Turns overlapping drone photos into an orthophoto, surface and terrain models, a
point cloud and a textured 3D model. One Rust program contains the
photogrammetry engine, the web server and the web interface. There is no Docker,
Python, database server or GPU to set up.

Skyloom is an independent program that does the job of WebODM. It speaks the
same API and writes the same file layout, but shares no code with it and is not
affiliated with it.

## Start

```sh
cargo build --release
target/release/skyloom serve
```

Open http://127.0.0.1:8000 and create the administrator account. Photos and maps
are kept in `./data`; choose another place with `--data`.

To let other computers use it, listen on all addresses and put it behind an
HTTPS proxy if it is reachable from the internet:

```sh
skyloom serve --listen 0.0.0.0:8000 --data /srv/skyloom
```

Create the administrator before opening the server to others, because the first
visitor gets to do it. You can also do this from the command line, which is also
how to recover a lost password:

```sh
skyloom password alice --data /srv/skyloom
```

Without the web interface:

```sh
skyloom process photos/ -o result/
skyloom process photos/ -o result/ --gcp gcp_list.txt -q high --ortho-resolution 2
```

A `Dockerfile` is included: `docker build -t skyloom . && docker run -p 8000:8000 -v skyloom:/data skyloom`.

The default build needs an x86-64 processor with AVX2 (2013 or newer). It has been
tested on Linux only. Nothing in it is specific to Linux or x86, but other
systems are untried. For older x86 processors, remove the `target-cpu` line in
`.cargo/config.toml`; it will be slower.

## Speed and quality

Measured on the same 4-core machine without a GPU, from the
[Aukerman](https://github.com/OpenDroneMap/odm_data_aukerman) photos (18 megapixels)
to finished orthophoto, surface, terrain, point cloud and 3D model. The
reference is `webodm/odx`, WebODM's default engine in December 2026, run with
`--dsm --dtm --auto-boundary`.

| Photos | Reference | Skyloom | |
|---:|---:|---:|---|
| 32 | 1349 s | 28 to 30 s | about 45 times faster; nothing else running |
| 77 | 4182 s | 69 to 75 s | the reference shared the processor with other work, so do not compare directly |

On the 77 photos, both placed every photo. Where both have measured points:

- Surface heights differ by 7 cm typically (median, after removing a constant
  0.3 m offset, which is within the photos' GPS error). 88% are within
  0.5 m; most of the rest is tree crowns and edges.
- 74,600 m² is covered by measured points against 74,000 m² in the reference.
  On the 32 photos it is 55,200 against 57,600 m².
- The reference's elevation models cover more ground than this because they are
  interpolated out to an outline around the site; Skyloom leaves areas without
  measurements empty.
- The reference cloud has about twice as many points, and its elevation models
  were written at 5 cm against Skyloom's 11 cm. Both match photos at the same
  size. `-q high` gives a finer surface and takes about 2.5 times as long.

Under dense trees neither can see the ground, so treat terrain there as a guess.

Three more public surveys were processed: Toledo (87 of 87 photos placed, 94 s),
Bellus (121 of 122, 156 s) and COPR (41 of 41, no GPS, placed by control points).
These three were timed with a build shortly before the final one.

## What it does

- **Accounts and projects**: people, sharing (view or edit), public links.
- **Upload**: several photos at a time, automatic retries, and interrupted
  uploads can be continued.
- **Processing**: progress, log, cancel, run again with other options, presets.
- **Map**: orthophoto, surface and terrain with colours and shading, plant
  health indices, photo positions with previews, contours, distance, area,
  height profile and volume.
- **3D**: point cloud (up to 12 million points in the browser) and textured
  model, with distance measuring.
- **Files**: GeoTIFF (cloud-optimised), LAZ, GLB, GeoJSON, and conversion to
  any EPSG coordinate system, JPEG or PNG.
- **Import**: `all.zip` from Skyloom, WebODM or OpenDroneMap.
- **NodeODM servers**: connect them under Settings and choose per map whether
  they or the built-in engine do the work.

Photos can be JPEG or 8/16-bit TIFF. Photos without GPS
or control points still work, but the result has no true size or position, and the
log says so. Positions come from EXIF and DJI's XMP tags,
including RTK accuracy. Control points use OpenDroneMap's `gcp_list.txt` format;
upload the file with the photos. Each point must be marked in at least two photos.

Memory: about 5 GB for 80 to 90 photos of 12 to 18 megapixels and 7 GB for 120
at the balanced setting. Large sites get a coarser surface grid when memory is short.

### Not included

- Plugins, the PDF report, Gaussian splats, video input, 360° and fisheye
  cameras, thermal and multispectral band alignment, splitting very large sets
  (thousands of photos) over several machines, single sign-on, and translations.
  For the kinds of processing in this list you can connect a NodeODM server.
- The 3D model is a surface seen from above, like a relief. Walls and the
  underside of trees are stretched. The point cloud does include walls where the
  photos show them.

## Options

`quality` (`fast`, `balanced`, `high`), `orthophoto-resolution` and
`dem-resolution` (cm), `gps-accuracy` (m), `matcher-neighbors`,
`use-fixed-camera-params`, `skip-orthophoto`, `skip-3dmodel`, `skip-pointcloud`.
OpenDroneMap's `pc-quality` and `feature-quality` are understood too. Other
OpenDroneMap options are accepted, and the log says they have no effect.

## API

Paths and fields follow WebODM's REST API for accounts (`/api/token-auth/`),
projects, tasks, uploads, downloads, tiles, export, presets and nodes:

```sh
H=http://127.0.0.1:8000/api
TOKEN=$(curl -s $H/token-auth/ -d 'username=alice&password=…' | jq -r .token)
curl -H "Authorization: JWT $TOKEN" $H/projects/1/tasks/ \
  -F images=@1.jpg -F images=@2.jpg -F images=@3.jpg \
  -F 'options=[{"name":"dem-resolution","value":10}]'
```

## Output

| File | Contents |
|---|---|
| `odm_orthophoto/odm_orthophoto.tif` | Orthophoto, RGBA |
| `odm_dem/dsm.tif`, `dtm.tif` | Surface and terrain height, metres |
| `odm_georeferencing/odm_georeferenced_model.laz` | Point cloud with colour and ground class |
| `odm_texturing/odm_textured_model_geo.glb` | Textured model |
| `opensfm/reconstruction.json`, `odm_report/shots.geojson`, `cameras.json` | Camera positions and lens |
| `odm_report/stats.json` | Errors, area, detail |

Heights use the reference of the photos or control points. Skyloom does not
convert ellipsoidal heights to a local datum.

## Code

| Folder | What is there |
|---|---|
| `crates/skyloom-geo` | Coordinate systems, GeoTIFF reading and writing, reprojection |
| `crates/skyloom-engine` | Photogrammetry: features, matching, bundle adjustment, dense stereo, elevation, orthophoto |
| `crates/skyloom` | Server, job queue, command line; `web/` holds the interface |

```sh
cargo test --workspace
python3 tests/e2e.py target/release/skyloom photos/   # a dozen overlapping photos
```

## License

AGPL-3.0-only. Third-party files in `crates/skyloom/web/vendor` keep their own
licenses, listed there.
