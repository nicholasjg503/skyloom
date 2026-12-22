//! GeoTIFF reading and writing.
//!
//! The reader memory-maps the file and decodes individual tiles, so any number
//! of threads can read at once without locks. The writer lays files out as
//! Cloud Optimized GeoTIFFs: IFDs first, then overviews, then full resolution.
use crate::crs::Crs;
use anyhow::{anyhow, bail, ensure, Context, Result};
use memmap2::Mmap;
use rayon::prelude::*;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleType {
    U8,
    U16,
    I16,
    U32,
    I32,
    F32,
    F64,
}

impl SampleType {
    pub fn size(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
    fn format(self) -> u16 {
        match self {
            Self::U8 | Self::U16 | Self::U32 => 1,
            Self::I16 | Self::I32 => 2,
            Self::F32 | Self::F64 => 3,
        }
    }
    /// Largest value for integer types, used to scale to 0..1.
    pub fn max_value(self) -> f32 {
        match self {
            Self::U8 => 255.0,
            Self::U16 => 65535.0,
            Self::I16 => 32767.0,
            _ => 1.0,
        }
    }
    /// Decodes sample `i` from native-endian bytes.
    #[inline(always)]
    pub fn get(self, b: &[u8], i: usize) -> f32 {
        macro_rules! rd {
            ($t:ty) => {{
                const N: usize = std::mem::size_of::<$t>();
                <$t>::from_ne_bytes(b[i * N..i * N + N].try_into().unwrap()) as f32
            }};
        }
        match self {
            Self::U8 => b[i] as f32,
            Self::U16 => rd!(u16),
            Self::I16 => rd!(i16),
            Self::U32 => rd!(u32),
            Self::I32 => rd!(i32),
            Self::F32 => rd!(f32),
            Self::F64 => rd!(f64),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Deflate,
}

/// Maps pixel (column, row) to CRS coordinates; axis-aligned, north-up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoTransform {
    pub x0: f64,
    pub y0: f64,
    /// Pixel size; both positive.
    pub dx: f64,
    pub dy: f64,
}

impl GeoTransform {
    pub fn to_world(&self, px: f64, py: f64) -> (f64, f64) {
        (self.x0 + px * self.dx, self.y0 - py * self.dy)
    }
    pub fn to_pixel(&self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.x0) / self.dx, (self.y0 - y) / self.dy)
    }
}

/// One resolution level.
#[derive(Clone, Debug)]
pub struct Level {
    pub width: usize,
    pub height: usize,
    pub tile_w: usize,
    pub tile_h: usize,
    pub tiles_x: usize,
    pub tiles_y: usize,
    offsets: Vec<u64>,
    counts: Vec<u64>,
    compression: u16,
    predictor: u16,
    photometric: u16,
    separate: bool,
    stripped: bool,
    jpeg_tables: Option<Vec<u8>>,
}

pub struct Tiff {
    pub path: PathBuf,
    map: Mmap,
    big_endian: bool,
    pub bands: usize,
    pub sample: SampleType,
    pub nodata: Option<f64>,
    /// Index of the alpha band, if any.
    pub alpha: Option<usize>,
    pub geo: Option<GeoTransform>,
    pub crs: Option<Crs>,
    /// Full resolution first.
    pub levels: Vec<Level>,
}

struct Entry<'a> {
    typ: u16,
    data: Cow<'a, [u8]>,
}

struct Rd<'a> {
    b: &'a [u8],
    be: bool,
}

impl Rd<'_> {
    fn bytes(&self, o: usize, n: usize) -> Result<&[u8]> {
        o.checked_add(n).and_then(|e| self.b.get(o..e)).ok_or_else(|| anyhow!("TIFF is truncated"))
    }
    fn u16(&self, o: usize) -> Result<u16> {
        let a = self.bytes(o, 2)?.try_into()?;
        Ok(if self.be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) })
    }
    fn u32(&self, o: usize) -> Result<u32> {
        let a = self.bytes(o, 4)?.try_into()?;
        Ok(if self.be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) })
    }
    fn u64(&self, o: usize) -> Result<u64> {
        let a = self.bytes(o, 8)?.try_into()?;
        Ok(if self.be { u64::from_be_bytes(a) } else { u64::from_le_bytes(a) })
    }
}

fn type_size(t: u16) -> usize {
    match t {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16 | 17 | 18 => 8,
        _ => 0,
    }
}

impl Entry<'_> {
    fn uints(&self, be: bool) -> Vec<u64> {
        let r = Rd { b: &self.data, be };
        let n = self.data.len() / type_size(self.typ).max(1);
        (0..n)
            .filter_map(|i| match self.typ {
                1 | 7 => Some(self.data[i] as u64),
                3 => r.u16(i * 2).ok().map(u64::from),
                4 | 13 => r.u32(i * 4).ok().map(u64::from),
                16 | 18 => r.u64(i * 8).ok(),
                _ => None,
            })
            .collect()
    }
    fn doubles(&self, be: bool) -> Vec<f64> {
        let r = Rd { b: &self.data, be };
        (0..self.data.len() / 8).filter_map(|i| r.u64(i * 8).ok().map(f64::from_bits)).collect()
    }
    fn ascii(&self) -> String {
        String::from_utf8_lossy(&self.data).trim_end_matches('\0').trim().to_string()
    }
}

impl Tiff {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let f = File::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
        // SAFETY: the file is only read; assets are replaced by rename, never truncated in place.
        let map = unsafe { Mmap::map(&f)? };
        let t = Self::parse(path.clone(), map).with_context(|| format!("cannot read {}", path.display()))?;
        Ok(t)
    }

    fn parse(path: PathBuf, map: Mmap) -> Result<Self> {
        ensure!(map.len() > 16, "not a TIFF");
        let be = match &map[..2] {
            b"II" => false,
            b"MM" => true,
            _ => bail!("not a TIFF"),
        };
        let r = Rd { b: &map, be };
        let big = match r.u16(2)? {
            42 => false,
            43 => true,
            _ => bail!("not a TIFF"),
        };
        let mut next = if big { r.u64(8)? } else { r.u32(4)? as u64 };
        let mut ifds: Vec<BTreeMap<u16, Entry>> = vec![];
        while next != 0 && ifds.len() < 64 {
            let o = next as usize;
            let (n, start, esz) =
                if big { (r.u64(o)? as usize, o + 8, 20) } else { (r.u16(o)? as usize, o + 2, 12) };
            ensure!(n < 4096, "corrupt TIFF directory");
            let mut m = BTreeMap::new();
            for i in 0..n {
                let e = start + i * esz;
                let (tag, typ) = (r.u16(e)?, r.u16(e + 2)?);
                let cnt = if big { r.u64(e + 4)? as usize } else { r.u32(e + 4)? as usize };
                let vo = e + if big { 12 } else { 8 };
                let len = cnt.checked_mul(type_size(typ)).ok_or_else(|| anyhow!("corrupt TIFF tag"))?;
                let at = if len <= if big { 8 } else { 4 } {
                    vo
                } else if big {
                    r.u64(vo)? as usize
                } else {
                    r.u32(vo)? as usize
                };
                m.insert(tag, Entry { typ, data: Cow::Borrowed(r.bytes(at, len)?) });
            }
            let p = start + n * esz;
            next = if big { r.u64(p)? } else { r.u32(p)? as u64 };
            ifds.push(m);
        }
        let first = ifds.first().ok_or_else(|| anyhow!("TIFF has no image"))?;
        let get = |m: &BTreeMap<u16, Entry>, t: u16, d: u64| {
            m.get(&t).and_then(|e| e.uints(be).first().copied()).unwrap_or(d)
        };
        let bands = get(first, 277, 1) as usize;
        let sample = match (get(first, 258, 1), get(first, 339, 1)) {
            (8, _) => SampleType::U8,
            (16, 2) => SampleType::I16,
            (16, 1) => SampleType::U16,
            (32, 3) => SampleType::F32,
            (32, 2) => SampleType::I32,
            (32, 1) => SampleType::U32,
            (64, 3) => SampleType::F64,
            (b, f) => bail!("unsupported TIFF samples ({b} bit, format {f})"),
        };
        let extra = first.get(&338).map(|e| e.uints(be)).unwrap_or_default();
        let alpha = extra.iter().position(|&v| v == 1 || v == 2).map(|i| bands - extra.len().min(bands) + i);
        let nodata = first.get(&42113).and_then(|e| e.ascii().parse::<f64>().ok());
        let geo = Self::parse_geo(first, be);
        let crs = Self::parse_crs(first, be);

        let mut levels = vec![];
        for (i, m) in ifds.iter().enumerate() {
            let sub = get(m, 254, 0);
            if i > 0 && (sub & 1 == 0 || sub & 4 != 0) {
                continue; // masks and unrelated pages
            }
            let (w, h) = (get(m, 256, 0) as usize, get(m, 257, 0) as usize);
            ensure!(w > 0 && h > 0, "TIFF has no size");
            let stripped = !m.contains_key(&322);
            let (tw, th) = if stripped {
                (w, (get(m, 278, h as u64) as usize).min(h))
            } else {
                (get(m, 322, 0) as usize, get(m, 323, 0) as usize)
            };
            ensure!(tw > 0 && th > 0 && tw.saturating_mul(th) <= 1 << 28, "bad TIFF tile size");
            let (ot, ct) = if stripped { (273, 279) } else { (324, 325) };
            let offsets = m.get(&ot).map(|e| e.uints(be)).unwrap_or_default();
            let counts = m.get(&ct).map(|e| e.uints(be)).unwrap_or_default();
            let separate = get(m, 284, 1) == 2 && bands > 1;
            let (nx, ny) = (w.div_ceil(tw), h.div_ceil(th));
            let need = nx * ny * if separate { bands } else { 1 };
            ensure!(offsets.len() >= need && counts.len() >= need, "TIFF tile index is incomplete");
            levels.push(Level {
                width: w,
                height: h,
                tile_w: tw,
                tile_h: th,
                tiles_x: nx,
                tiles_y: ny,
                offsets,
                counts,
                compression: get(m, 259, 1) as u16,
                predictor: get(m, 317, 1) as u16,
                photometric: get(m, 262, 1) as u16,
                separate,
                stripped,
                jpeg_tables: m.get(&347).map(|e| e.data.to_vec()),
            });
        }
        levels.sort_by_key(|l| std::cmp::Reverse(l.width));
        drop(ifds);
        Ok(Self { path, map, big_endian: be, bands, sample, nodata, alpha, geo, crs, levels })
    }

    fn parse_geo(m: &BTreeMap<u16, Entry>, be: bool) -> Option<GeoTransform> {
        let point = Self::geo_keys(m, be).get(&1025).is_some_and(|k| k.0 == 2.0);
        let shift = if point { 0.5 } else { 0.0 };
        if let Some(t) = m.get(&34264).map(|e| e.doubles(be)).filter(|t| t.len() >= 16) {
            return Some(GeoTransform { x0: t[3] - shift * t[0], y0: t[7] - shift * t[5], dx: t[0], dy: -t[5] });
        }
        let s = m.get(&33550)?.doubles(be);
        let t = m.get(&33922)?.doubles(be);
        if s.len() < 2 || t.len() < 6 {
            return None;
        }
        Some(GeoTransform {
            x0: t[3] - (t[0] + shift) * s[0],
            y0: t[4] + (t[1] + shift) * s[1],
            dx: s[0],
            dy: s[1],
        })
    }

    /// GeoKeys resolved to (number, text).
    fn geo_keys(m: &BTreeMap<u16, Entry>, be: bool) -> BTreeMap<u16, (f64, String)> {
        let mut out = BTreeMap::new();
        let Some(k) = m.get(&34735).map(|e| e.uints(be)) else { return out };
        let dbl = m.get(&34736).map(|e| e.doubles(be)).unwrap_or_default();
        let asc = m.get(&34737).map(|e| String::from_utf8_lossy(&e.data).into_owned()).unwrap_or_default();
        for c in k.get(4..).unwrap_or(&[]).chunks_exact(4) {
            let (id, loc, n, v) = (c[0] as u16, c[1], c[2] as usize, c[3] as usize);
            let val = match loc {
                0 => (v as f64, String::new()),
                34736 => (dbl.get(v).copied().unwrap_or(0.0), String::new()),
                34737 => (0.0, asc.get(v..(v + n).min(asc.len())).unwrap_or("").trim_end_matches('|').to_string()),
                _ => continue,
            };
            out.insert(id, val);
        }
        out
    }

    fn parse_crs(m: &BTreeMap<u16, Entry>, be: bool) -> Option<Crs> {
        let k = Self::geo_keys(m, be);
        let num = |id: u16| k.get(&id).map(|v| v.0);
        for id in [3072, 2048] {
            if let Some(c) = num(id).filter(|&c| c > 0.0 && c < 32767.0) {
                if let Ok(c) = Crs::from_epsg(c as u32) {
                    return Some(c);
                }
            }
        }
        // User-defined Transverse Mercator, as some tools write local grids.
        if num(3075) == Some(1.0) {
            let s = format!(
                "+proj=tmerc +lat_0={} +lon_0={} +k={} +x_0={} +y_0={} +ellps=GRS80 +towgs84=0,0,0,0,0,0,0 +units=m +no_defs",
                num(3081).unwrap_or(0.0),
                num(3080).unwrap_or(0.0),
                num(3092).unwrap_or(1.0),
                num(3082).unwrap_or(0.0),
                num(3083).unwrap_or(0.0)
            );
            return Crs::from_proj4(&s).ok();
        }
        None
    }

    pub fn width(&self) -> usize {
        self.levels[0].width
    }
    pub fn height(&self) -> usize {
        self.levels[0].height
    }

    /// Extent as [min x, min y, max x, max y] in the file's CRS.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let g = self.geo?;
        Some([g.x0, g.y0 - self.height() as f64 * g.dy, g.x0 + self.width() as f64 * g.dx, g.y0])
    }

    /// The coarsest level that still has at least the detail of `scale`
    /// full-resolution pixels per output pixel.
    pub fn level_for(&self, scale: f64) -> usize {
        let w0 = self.width() as f64;
        (0..self.levels.len()).rev().find(|&i| w0 / self.levels[i].width as f64 <= scale * 1.01).unwrap_or(0)
    }

    /// Decodes one tile to interleaved native-endian samples. The buffer is
    /// always `tile_w * tile_h * bands` samples, padded with zeros.
    pub fn tile(&self, level: usize, tx: usize, ty: usize) -> Result<Vec<u8>> {
        let l = &self.levels[level];
        ensure!(tx < l.tiles_x && ty < l.tiles_y, "tile out of range");
        let i = ty * l.tiles_x + tx;
        let sz = self.sample.size();
        if !l.separate {
            return self.chunk(l, i, self.bands);
        }
        let n = l.tile_w * l.tile_h;
        let mut out = vec![0u8; n * self.bands * sz];
        for b in 0..self.bands {
            let c = self.chunk(l, b * l.tiles_x * l.tiles_y + i, 1)?;
            for p in 0..n {
                let o = (p * self.bands + b) * sz;
                out[o..o + sz].copy_from_slice(&c[p * sz..(p + 1) * sz]);
            }
        }
        Ok(out)
    }

    fn chunk(&self, l: &Level, i: usize, bands: usize) -> Result<Vec<u8>> {
        let sz = self.sample.size();
        let row = l.tile_w * bands * sz;
        let full = row * l.tile_h;
        let (o, n) = (l.offsets[i] as usize, l.counts[i] as usize);
        if n == 0 {
            // Sparse files leave empty tiles out.
            let mut v = vec![0u8; full];
            if let (Some(nd), SampleType::F32) = (self.nodata, self.sample) {
                for c in v.chunks_exact_mut(4) {
                    c.copy_from_slice(&(nd as f32).to_ne_bytes());
                }
            }
            return Ok(v);
        }
        let src = o.checked_add(n).and_then(|e| self.map.get(o..e)).ok_or_else(|| anyhow!("TIFF tile is out of bounds"))?;
        let mut out = match l.compression {
            1 => src.to_vec(),
            5 => {
                let mut v = Vec::with_capacity(full);
                let mut d = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
                let r = d.into_vec(&mut v).decode_all(src);
                if let Err(e) = r.status {
                    bail!("bad LZW data: {e}");
                }
                v
            }
            8 | 32946 => {
                let mut v = Vec::with_capacity(full);
                flate2::read::ZlibDecoder::new(src).take(full as u64).read_to_end(&mut v)?;
                v
            }
            50000 => {
                let mut v = Vec::with_capacity(full);
                zstd::stream::read::Decoder::new(src)?.take(full as u64).read_to_end(&mut v)?;
                v
            }
            7 => decode_jpeg(src, l.jpeg_tables.as_deref(), bands, l.photometric == 6)?,
            c => bail!("unsupported TIFF compression {c}"),
        };
        out.resize(full, 0);
        if l.predictor == 3 {
            undo_float_predictor(&mut out, row, l.tile_w * bands, bands, sz);
            return Ok(out);
        }
        if self.big_endian != cfg!(target_endian = "big") && sz > 1 {
            for c in out.chunks_exact_mut(sz) {
                c.reverse();
            }
        }
        if l.predictor == 2 {
            match sz {
                1 => out.par_chunks_mut_if(row, |r| {
                    for x in bands..r.len() {
                        r[x] = r[x].wrapping_add(r[x - bands]);
                    }
                }),
                2 => out.par_chunks_mut_if(row, |r| {
                    let r: &mut [[u8; 2]] = bytemuck::cast_slice_mut(r);
                    for x in bands..r.len() {
                        r[x] = u16::from_ne_bytes(r[x]).wrapping_add(u16::from_ne_bytes(r[x - bands])).to_ne_bytes();
                    }
                }),
                4 => out.par_chunks_mut_if(row, |r| {
                    let r: &mut [[u8; 4]] = bytemuck::cast_slice_mut(r);
                    for x in bands..r.len() {
                        r[x] = u32::from_ne_bytes(r[x]).wrapping_add(u32::from_ne_bytes(r[x - bands])).to_ne_bytes();
                    }
                }),
                _ => bail!("unsupported predictor"),
            }
        }
        let _ = l.stripped;
        Ok(out)
    }

    /// Reads a window of one level as f32, clipped to the image. Pixels are
    /// interleaved by band; anything outside the image is `f32::NAN`.
    pub fn window(&self, level: usize, x: i64, y: i64, w: usize, h: usize) -> Result<Vec<f32>> {
        let l = &self.levels[level];
        let mut out = vec![f32::NAN; w * h * self.bands];
        let (x1, y1) = ((x + w as i64).min(l.width as i64), (y + h as i64).min(l.height as i64));
        let (x0, y0) = (x.max(0), y.max(0));
        if x0 >= x1 || y0 >= y1 {
            return Ok(out);
        }
        for ty in y0 as usize / l.tile_h..=(y1 - 1) as usize / l.tile_h {
            for tx in x0 as usize / l.tile_w..=(x1 - 1) as usize / l.tile_w {
                let t = self.tile(level, tx, ty)?;
                let (ox, oy) = ((tx * l.tile_w) as i64, (ty * l.tile_h) as i64);
                for yy in y0.max(oy)..y1.min(oy + l.tile_h as i64) {
                    for xx in x0.max(ox)..x1.min(ox + l.tile_w as i64) {
                        let s = ((yy - oy) as usize * l.tile_w + (xx - ox) as usize) * self.bands;
                        let d = ((yy - y) as usize * w + (xx - x) as usize) * self.bands;
                        for b in 0..self.bands {
                            out[d + b] = self.sample.get(&t, s + b);
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

trait RowsExt {
    fn par_chunks_mut_if(&mut self, n: usize, f: impl Fn(&mut [u8]) + Sync);
}
impl RowsExt for Vec<u8> {
    fn par_chunks_mut_if(&mut self, n: usize, f: impl Fn(&mut [u8]) + Sync) {
        self.chunks_exact_mut(n).for_each(f);
    }
}

fn undo_float_predictor(buf: &mut [u8], row: usize, vals: usize, bands: usize, sz: usize) {
    let mut tmp = vec![0u8; row];
    for r in buf.chunks_exact_mut(row) {
        for x in bands..r.len() {
            r[x] = r[x].wrapping_add(r[x - bands]);
        }
        tmp.copy_from_slice(r);
        for i in 0..vals {
            for b in 0..sz {
                // Planes are stored most significant byte first.
                let k = if cfg!(target_endian = "little") { sz - 1 - b } else { b };
                r[i * sz + k] = tmp[b * vals + i];
            }
        }
    }
}

fn decode_jpeg(src: &[u8], tables: Option<&[u8]>, bands: usize, ycc: bool) -> Result<Vec<u8>> {
    use zune_jpeg::{zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions}, JpegDecoder};
    let joined: Vec<u8>;
    let data = match tables {
        Some(t) if t.len() > 4 && src.len() > 2 => {
            joined = [&t[..t.len() - 2], &src[2..]].concat();
            &joined[..]
        }
        _ => src,
    };
    let want = match (bands, ycc) {
        (1, _) => ColorSpace::Luma,
        (3, true) => ColorSpace::RGB,
        // Not YCbCr: ask for the stored components unchanged.
        (3, false) => ColorSpace::YCbCr,
        (4, _) => ColorSpace::CMYK,
        _ => bail!("unsupported JPEG tile with {bands} bands"),
    };
    let mut d = JpegDecoder::new_with_options(ZCursor::new(data), DecoderOptions::default().jpeg_set_out_colorspace(want));
    d.decode().map_err(|e| anyhow!("bad JPEG tile: {e:?}"))
}

pub const TILE: usize = 512;

/// Writes a tiled GeoTIFF with overviews.
///
/// Full-resolution tiles may arrive in any order and from any thread. They are
/// compressed straight to a spill file, while a half-resolution copy is kept to
/// build overviews from. `finish` assembles the final file.
pub struct TiffWriter {
    path: PathBuf,
    spill_path: PathBuf,
    w: usize,
    h: usize,
    bands: usize,
    sample: SampleType,
    alpha: bool,
    nodata: Option<f64>,
    geo: Option<GeoTransform>,
    crs: Option<Crs>,
    compression: Compression,
    spill: Mutex<(BufWriter<File>, u64)>,
    index: Vec<(AtomicU64, AtomicU64)>,
    half: Mutex<Vec<u8>>,
    half_dim: (usize, usize),
}

impl TiffWriter {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        path: impl AsRef<Path>,
        w: usize,
        h: usize,
        bands: usize,
        sample: SampleType,
        alpha: bool,
        nodata: Option<f64>,
        geo: Option<GeoTransform>,
        crs: Option<&Crs>,
        compression: Compression,
    ) -> Result<Self> {
        ensure!(w > 0 && h > 0 && bands > 0, "cannot write an empty raster");
        ensure!(matches!(sample, SampleType::U8 | SampleType::F32), "can only write u8 or f32 rasters");
        let path = path.as_ref().to_path_buf();
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let spill_path = path.with_extension("spill");
        let n = w.div_ceil(TILE) * h.div_ceil(TILE);
        let hd = if w.max(h) > TILE { (w.div_ceil(2), h.div_ceil(2)) } else { (0, 0) };
        Ok(Self {
            spill: Mutex::new((BufWriter::with_capacity(1 << 20, File::create(&spill_path)?), 0)),
            path,
            spill_path,
            w,
            h,
            bands,
            sample,
            alpha,
            nodata,
            geo,
            crs: crs.cloned(),
            compression,
            index: (0..n).map(|_| Default::default()).collect(),
            half: Mutex::new(vec![0; hd.0 * hd.1 * bands * sample.size()]),
            half_dim: hd,
        })
    }

    pub fn tiles(&self) -> (usize, usize) {
        (self.w.div_ceil(TILE), self.h.div_ceil(TILE))
    }

    /// Stores a full-resolution tile: `TILE * TILE * bands` samples, padded.
    pub fn put_tile(&self, tx: usize, ty: usize, data: &[u8]) -> Result<()> {
        ensure!(data.len() == TILE * TILE * self.bands * self.sample.size(), "wrong tile size");
        let c = compress(data, TILE, self.bands, self.sample, self.compression)?;
        if self.half_dim.0 > 0 {
            let (cw, ch) = ((self.w - tx * TILE).min(TILE), (self.h - ty * TILE).min(TILE));
            let small = halve(data, TILE, cw, ch, self.bands, self.sample, self.alpha, self.nodata);
            let (sw, sh) = (cw.div_ceil(2), ch.div_ceil(2));
            let px = self.bands * self.sample.size();
            let mut half = self.half.lock().unwrap();
            for y in 0..sh {
                let d = ((ty * TILE / 2 + y) * self.half_dim.0 + tx * TILE / 2) * px;
                half[d..d + sw * px].copy_from_slice(&small[y * sw * px..(y + 1) * sw * px]);
            }
        }
        let off = {
            let mut s = self.spill.lock().unwrap();
            let o = s.1;
            s.0.write_all(&c)?;
            s.1 += c.len() as u64;
            o
        };
        let e = &self.index[ty * self.tiles().0 + tx];
        e.0.store(off, Ordering::Relaxed);
        e.1.store(c.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Convenience for rasters that are already in memory.
    pub fn put_all(&self, data: &[u8]) -> Result<()> {
        let px = self.bands * self.sample.size();
        ensure!(data.len() == self.w * self.h * px, "wrong raster size");
        let (nx, ny) = self.tiles();
        (0..nx * ny).into_par_iter().try_for_each(|i| self.put_tile(i % nx, i / nx, &cut(data, self.w, self.h, px, i % nx, i / nx)))
    }

    pub fn finish(self) -> Result<()> {
        let (mut spill, spill_len) = self.spill.into_inner().unwrap();
        spill.flush()?;
        drop(spill);
        let px = self.bands * self.sample.size();
        // Overviews, largest first: (width, height, compressed tiles).
        let mut ov: Vec<(usize, usize, Vec<Vec<u8>>)> = vec![];
        let mut cur = self.half.into_inner().unwrap();
        let (mut w, mut h) = self.half_dim;
        while w > 0 {
            let (nx, ny) = (w.div_ceil(TILE), h.div_ceil(TILE));
            let tiles = (0..nx * ny)
                .into_par_iter()
                .map(|i| compress(&cut(&cur, w, h, px, i % nx, i / nx), TILE, self.bands, self.sample, self.compression))
                .collect::<Result<Vec<_>>>()?;
            ov.push((w, h, tiles));
            if w.max(h) <= TILE / 2 {
                break;
            }
            cur = halve(&cur, w, w, h, self.bands, self.sample, self.alpha, self.nodata);
            (w, h) = (w.div_ceil(2), h.div_ceil(2));
        }

        let ov_len: u64 = ov.iter().flat_map(|o| &o.2).map(|t| t.len() as u64).sum();
        let big = spill_len + ov_len > 3_900_000_000;
        let mut levels: Vec<LevelOut> = vec![LevelOut { w: self.w, h: self.h, off: vec![], cnt: self.index.iter().map(|e| e.1.load(Ordering::Relaxed)).collect() }];
        for o in &ov {
            levels.push(LevelOut { w: o.0, h: o.1, off: vec![], cnt: o.2.iter().map(|t| t.len() as u64).collect() });
        }
        let meta = Meta {
            bands: self.bands,
            sample: self.sample,
            alpha: self.alpha,
            nodata: self.nodata,
            geo: self.geo,
            crs: self.crs.as_ref(),
            compression: self.compression,
            big,
        };
        // Offsets do not change the header's size, so lay out twice.
        for l in &mut levels {
            l.off = vec![0; l.cnt.len()];
        }
        let head = meta.encode(&levels).len() as u64;
        let mut at = head;
        for l in levels[1..].iter_mut().rev() {
            for (o, c) in l.off.iter_mut().zip(&l.cnt) {
                *o = at;
                at += c;
            }
        }
        for (o, e) in levels[0].off.iter_mut().zip(&self.index) {
            *o = if e.1.load(Ordering::Relaxed) == 0 { 0 } else { at + e.0.load(Ordering::Relaxed) };
        }
        let tmp = self.path.with_extension("partial");
        {
            let mut f = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
            f.write_all(&meta.encode(&levels))?;
            for o in ov.iter().rev() {
                for t in &o.2 {
                    f.write_all(t)?;
                }
            }
            let mut s = BufReader::with_capacity(1 << 20, File::open(&self.spill_path)?);
            s.seek(SeekFrom::Start(0))?;
            std::io::copy(&mut s, &mut f)?;
            f.flush()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        std::fs::remove_file(&self.spill_path).ok();
        Ok(())
    }
}

struct LevelOut {
    w: usize,
    h: usize,
    off: Vec<u64>,
    cnt: Vec<u64>,
}

struct Meta<'a> {
    bands: usize,
    sample: SampleType,
    alpha: bool,
    nodata: Option<f64>,
    geo: Option<GeoTransform>,
    crs: Option<&'a Crs>,
    compression: Compression,
    big: bool,
}

impl Meta<'_> {
    fn encode(&self, levels: &[LevelOut]) -> Vec<u8> {
        let mut out: Vec<u8> = vec![];
        let esz = if self.big { 20 } else { 12 };
        out.extend(b"II");
        if self.big {
            out.extend(43u16.to_le_bytes());
            out.extend([8, 0, 0, 0]);
            out.extend(16u64.to_le_bytes());
        } else {
            out.extend(42u16.to_le_bytes());
            out.extend(8u32.to_le_bytes());
        }
        for (i, l) in levels.iter().enumerate() {
            let tags = self.tags(l, i > 0);
            let head = if self.big { 8 } else { 2 };
            let tail = if self.big { 8 } else { 4 };
            let start = out.len();
            let mut extra = start + head + tags.len() * esz + tail;
            let mut blob: Vec<u8> = vec![];
            if self.big {
                out.extend((tags.len() as u64).to_le_bytes());
            } else {
                out.extend((tags.len() as u16).to_le_bytes());
            }
            let inline = if self.big { 8 } else { 4 };
            for (tag, typ, data) in &tags {
                let n = data.len() / type_size(*typ);
                out.extend(tag.to_le_bytes());
                out.extend(typ.to_le_bytes());
                if self.big {
                    out.extend((n as u64).to_le_bytes());
                } else {
                    out.extend((n as u32).to_le_bytes());
                }
                if data.len() <= inline {
                    let mut v = data.clone();
                    v.resize(inline, 0);
                    out.extend(v);
                } else {
                    if self.big {
                        out.extend((extra as u64).to_le_bytes());
                    } else {
                        out.extend((extra as u32).to_le_bytes());
                    }
                    blob.extend(data);
                    if data.len() % 2 == 1 {
                        blob.push(0);
                    }
                    extra = start + head + tags.len() * esz + tail + blob.len();
                }
            }
            let next = if i + 1 < levels.len() { extra } else { 0 };
            if self.big {
                out.extend((next as u64).to_le_bytes());
            } else {
                out.extend((next as u32).to_le_bytes());
            }
            out.extend(blob);
        }
        out
    }

    fn tags(&self, l: &LevelOut, overview: bool) -> Vec<(u16, u16, Vec<u8>)> {
        let short = |v: &[u16]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let long = |v: u32| v.to_le_bytes().to_vec();
        let dbl = |v: &[f64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let offs = |v: &[u64]| -> (u16, Vec<u8>) {
            if self.big {
                (16, v.iter().flat_map(|x| x.to_le_bytes()).collect())
            } else {
                (4, v.iter().flat_map(|x| (*x as u32).to_le_bytes()).collect())
            }
        };
        let bits = (self.sample.size() * 8) as u16;
        let colour = self.bands - self.alpha as usize;
        let mut t: Vec<(u16, u16, Vec<u8>)> = vec![
            (254, 4, long(overview as u32)),
            (256, 4, long(l.w as u32)),
            (257, 4, long(l.h as u32)),
            (258, 3, short(&vec![bits; self.bands])),
            (259, 3, short(&[if self.compression == Compression::Deflate { 8 } else { 1 }])),
            (262, 3, short(&[if colour >= 3 && self.sample == SampleType::U8 { 2 } else { 1 }])),
            (277, 3, short(&[self.bands as u16])),
            (284, 3, short(&[1])),
            (322, 3, short(&[TILE as u16])),
            (323, 3, short(&[TILE as u16])),
            (339, 3, short(&vec![self.sample.format(); self.bands])),
        ];
        if self.compression == Compression::Deflate {
            t.push((317, 3, short(&[if self.sample == SampleType::F32 { 3 } else { 2 }])));
        }
        let (ty, o) = offs(&l.off);
        t.push((324, ty, o));
        let (ty, c) = offs(&l.cnt);
        t.push((325, ty, c));
        if self.alpha {
            t.push((338, 3, short(&[2])));
        }
        if let Some(nd) = self.nodata {
            t.push((42113, 2, format!("{nd}\0").into_bytes()));
        }
        if !overview {
            if let Some(g) = self.geo {
                t.push((33550, 12, dbl(&[g.dx, g.dy, 0.0])));
                t.push((33922, 12, dbl(&[0.0, 0.0, 0.0, g.x0, g.y0, 0.0])));
            }
            if let Some(c) = self.crs {
                let geographic = c.is_geographic();
                let code = c.epsg.unwrap_or(32767) as u16;
                let mut keys: Vec<[u16; 4]> = vec![[1024, 0, 1, if geographic { 2 } else { 1 }], [1025, 0, 1, 1]];
                let text = format!("{}|", c.id());
                if c.epsg.is_none() {
                    keys.push([1026, 34737, text.len() as u16, 0]);
                    t.push((34737, 2, format!("{text}\0").into_bytes()));
                }
                if geographic {
                    keys.push([2048, 0, 1, code]);
                } else {
                    keys.push([3072, 0, 1, code]);
                    keys.push([3076, 0, 1, 9001]);
                }
                let mut k = vec![1, 1, 0, keys.len() as u16];
                k.extend(keys.iter().flatten());
                t.push((34735, 3, short(&k)));
            }
        }
        t.sort_by_key(|x| x.0);
        t
    }
}

fn cut(data: &[u8], w: usize, h: usize, px: usize, tx: usize, ty: usize) -> Vec<u8> {
    let mut t = vec![0u8; TILE * TILE * px];
    let (x0, y0) = (tx * TILE, ty * TILE);
    let cw = (w - x0).min(TILE);
    for y in 0..(h - y0).min(TILE) {
        let s = ((y0 + y) * w + x0) * px;
        t[y * TILE * px..(y * TILE + cw) * px].copy_from_slice(&data[s..s + cw * px]);
    }
    t
}

fn compress(data: &[u8], w: usize, bands: usize, st: SampleType, c: Compression) -> Result<Vec<u8>> {
    if c == Compression::None {
        return Ok(data.to_vec());
    }
    let sz = st.size();
    let row = w * bands * sz;
    let mut buf = vec![0u8; data.len()];
    for (s, d) in data.chunks_exact(row).zip(buf.chunks_exact_mut(row)) {
        if st == SampleType::F32 {
            let n = w * bands;
            for i in 0..n {
                let v = f32::from_ne_bytes(s[i * 4..i * 4 + 4].try_into().unwrap()).to_be_bytes();
                for b in 0..4 {
                    d[b * n + i] = v[b];
                }
            }
            for x in (bands..row).rev() {
                d[x] = d[x].wrapping_sub(d[x - bands]);
            }
        } else {
            d[..bands].copy_from_slice(&s[..bands]);
            for x in bands..row {
                d[x] = s[x].wrapping_sub(s[x - bands]);
            }
        }
    }
    let mut e = flate2::write::ZlibEncoder::new(Vec::with_capacity(data.len() / 2), flate2::Compression::new(3));
    e.write_all(&buf)?;
    Ok(e.finish()?)
}

/// 2x2 box reduction that ignores transparent / nodata pixels.
#[allow(clippy::too_many_arguments)]
fn halve(data: &[u8], stride: usize, w: usize, h: usize, bands: usize, st: SampleType, alpha: bool, nodata: Option<f64>) -> Vec<u8> {
    let (nw, nh) = (w.div_ceil(2), h.div_ceil(2));
    let sz = st.size();
    let mut out = vec![0u8; nw * nh * bands * sz];
    out.par_chunks_mut(nw * bands * sz).enumerate().for_each(|(y, row)| {
        for x in 0..nw {
            let xs = [2 * x, (2 * x + 1).min(w - 1)];
            let ys = [2 * y, (2 * y + 1).min(h - 1)];
            let idx = [ys[0] * stride + xs[0], ys[0] * stride + xs[1], ys[1] * stride + xs[0], ys[1] * stride + xs[1]];
            if st == SampleType::U8 {
                let vis = |i: usize| !alpha || data[i * bands + bands - 1] > 0;
                let n = idx.iter().filter(|&&i| vis(i)).count() as u32;
                for b in 0..bands {
                    let s: u32 = idx.iter().filter(|&&i| vis(i)).map(|&i| data[i * bands + b] as u32).sum();
                    row[x * bands + b] = if n > 0 { ((s + n / 2) / n) as u8 } else { 0 };
                }
            } else {
                for b in 0..bands {
                    let (mut s, mut n) = (0.0f32, 0u32);
                    for &i in &idx {
                        let v = st.get(data, i * bands + b);
                        if v.is_finite() && nodata.is_none_or(|nd| v != nd as f32) {
                            s += v;
                            n += 1;
                        }
                    }
                    let v = if n > 0 { s / n as f32 } else { nodata.unwrap_or(f64::NAN) as f32 };
                    let o = (x * bands + b) * 4;
                    row[o..o + 4].copy_from_slice(&v.to_ne_bytes());
                }
            }
        }
    });
    out
}

/// Writes an in-memory f32 grid.
pub fn write_f32(path: impl AsRef<Path>, data: &[f32], w: usize, h: usize, nodata: f64, geo: GeoTransform, crs: Option<&Crs>) -> Result<()> {
    let t = TiffWriter::create(path, w, h, 1, SampleType::F32, false, Some(nodata), Some(geo), crs, Compression::Deflate)?;
    t.put_all(bytemuck::cast_slice(data))?;
    t.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(n: &str) -> PathBuf {
        std::env::temp_dir().join(format!("skyloom-{}-{n}", std::process::id()))
    }

    #[test]
    fn float_round_trip_with_overviews() {
        let (w, h) = (1300, 900);
        let d: Vec<f32> = (0..w * h).map(|i| if i % 97 == 0 { -9999.0 } else { (i % w) as f32 * 0.01 + (i / w) as f32 }).collect();
        let geo = GeoTransform { x0: 500000.0, y0: 4570000.0, dx: 0.05, dy: 0.05 };
        let p = tmp("f.tif");
        write_f32(&p, &d, w, h, -9999.0, geo, Some(&Crs::from_epsg(32617).unwrap())).unwrap();
        let t = Tiff::open(&p).unwrap();
        assert_eq!((t.width(), t.height(), t.bands), (w, h, 1));
        assert_eq!(t.nodata, Some(-9999.0));
        assert_eq!(t.geo, Some(geo));
        assert_eq!(t.crs.as_ref().unwrap().epsg, Some(32617));
        assert!(t.levels.len() >= 3);
        let r = t.window(0, 0, 0, w, h).unwrap();
        assert_eq!(r, d);
        // Overviews must not blend nodata into heights.
        let l = t.levels.len() - 1;
        let o = t.window(l, 0, 0, t.levels[l].width, t.levels[l].height).unwrap();
        assert!(o.iter().all(|v| *v >= 0.0));
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn rgba_round_trip() {
        let (w, h) = (700, 530);
        let d: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i / w % 256) as u8, 7, 255]).collect();
        let p = tmp("c.tif");
        let t = TiffWriter::create(&p, w, h, 4, SampleType::U8, true, None, None, None, Compression::Deflate).unwrap();
        t.put_all(&d).unwrap();
        t.finish().unwrap();
        let t = Tiff::open(&p).unwrap();
        assert_eq!(t.alpha, Some(3));
        let r = t.window(0, 10, 20, 600, 500).unwrap();
        for (i, px) in r.chunks_exact(4).enumerate() {
            let s = ((i / 600 + 20) * w + i % 600 + 10) * 4;
            assert_eq!(px, [d[s] as f32, d[s + 1] as f32, 7.0, 255.0]);
        }
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn rejects_garbage() {
        let p = tmp("bad.tif");
        std::fs::write(&p, b"II*\0\xff\xff\xff\x7f________________").unwrap();
        assert!(Tiff::open(&p).is_err());
        std::fs::remove_file(p).ok();
    }
}
