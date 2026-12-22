//! Image decoding, resizing and flight metadata.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Default)]
pub struct Rgb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

#[derive(Clone, Default)]
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<f32>,
}

pub fn is_image(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["jpg", "jpeg", "tif", "tiff"].contains(&e.to_ascii_lowercase().as_str())
    })
}

pub fn decode(path: &Path) -> Result<Rgb> {
    let data = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if data.starts_with(&[0xff, 0xd8]) {
        return decode_jpeg(&data).with_context(|| format!("cannot decode {}", path.display()));
    }
    drop(data);
    decode_tiff(path)
}

pub fn decode_jpeg(data: &[u8]) -> Result<Rgb> {
    use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let o = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGB)
        .set_max_width(1 << 16)
        .set_max_height(1 << 16)
        .set_strict_mode(false);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), o);
    let px = d.decode().map_err(|e| anyhow!("{e:?}"))?;
    let (w, h) = d.dimensions().ok_or_else(|| anyhow!("no dimensions"))?;
    if px.len() != w * h * 3 {
        bail!("unexpected pixel layout");
    }
    Ok(Rgb { w, h, px })
}

fn decode_tiff(path: &Path) -> Result<Rgb> {
    let t = skyloom_geo::Tiff::open(path)?;
    let (w, h, b) = (t.width(), t.height(), t.bands);
    let f = t.window(0, 0, 0, w, h)?;
    let m = 255.0 / if t.sample.max_value() > 1.0 { t.sample.max_value() } else { f.iter().fold(1e-9f32, |a, &v| a.max(v)) };
    let px = f
        .chunks_exact(b)
        .flat_map(|p| if b >= 3 { [p[0], p[1], p[2]] } else { [p[0]; 3] })
        .map(|v| (v * m + 0.5).clamp(0.0, 255.0) as u8)
        .collect();
    Ok(Rgb { w, h, px })
}

/// Area-averaging reduction to exactly `w` by `h`.
pub fn shrink(src: &Rgb, w: usize, h: usize) -> Rgb {
    if (w, h) == (src.w, src.h) {
        return src.clone();
    }
    // Fixed-point weights per output column.
    let spans = |n: usize, m: usize| -> Vec<(usize, Vec<f32>)> {
        let s = n as f64 / m as f64;
        (0..m)
            .map(|i| {
                let (a, b) = (i as f64 * s, (i as f64 + 1.0) * s);
                let lo = a.floor() as usize;
                let hi = (b.ceil() as usize).min(n);
                (lo, (lo..hi).map(|k| (((k + 1) as f64).min(b) - (k as f64).max(a)).max(0.0) as f32 / s as f32).collect())
            })
            .collect()
    };
    let (xs, ys) = (spans(src.w, w), spans(src.h, h));
    let mut out = vec![0u8; w * h * 3];
    let mut acc = vec![0f32; src.w * 3];
    for (y, (y0, wy)) in ys.iter().enumerate() {
        acc.fill(0.0);
        for (k, &f) in wy.iter().enumerate() {
            let r = &src.px[(y0 + k) * src.w * 3..(y0 + k + 1) * src.w * 3];
            for (a, &v) in acc.iter_mut().zip(r) {
                *a += f * v as f32;
            }
        }
        for (x, (x0, wx)) in xs.iter().enumerate() {
            let mut s = [0f32; 3];
            for (k, &f) in wx.iter().enumerate() {
                for c in 0..3 {
                    s[c] += f * acc[(x0 + k) * 3 + c];
                }
            }
            for c in 0..3 {
                out[(y * w + x) * 3 + c] = (s[c] + 0.5) as u8;
            }
        }
    }
    Rgb { w, h, px: out }
}

impl Rgb {
    pub fn fit(&self, long_side: usize) -> Rgb {
        let m = self.w.max(self.h);
        if m <= long_side {
            return self.clone();
        }
        let s = long_side as f64 / m as f64;
        shrink(self, (self.w as f64 * s).round() as usize, (self.h as f64 * s).round() as usize)
    }

    pub fn gray(&self) -> Gray {
        let px = self
            .px
            .chunks_exact(3)
            .map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0)
            .collect();
        Gray { w: self.w, h: self.h, px }
    }
}

/// What a photo says about itself.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Meta {
    pub width: usize,
    pub height: usize,
    pub make: String,
    pub model: String,
    pub focal_mm: f64,
    /// Focal length over the long side of the image, if it can be derived.
    pub focal_ratio: Option<f64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub alt: Option<f64>,
    /// GPS standard deviations in metres, if stated.
    pub acc_xy: Option<f64>,
    pub acc_z: Option<f64>,
    /// Seconds since the epoch, camera clock.
    pub time: f64,
}

/// Sensor widths in mm for cameras whose EXIF gives no better clue.
const SENSORS: &[(&str, f64)] = &[
    ("dsc-wx220", 6.17),
    ("dsc-wx", 6.17),
    ("dsc-rx100", 13.2),
    ("ilce-6000", 23.5),
    ("ilce-5100", 23.5),
    ("ilce-7r", 35.9),
    ("ilce-7", 35.8),
    ("powershot s110", 7.44),
    ("powershot s", 7.44),
    ("powershot g9 x", 13.2),
    ("powershot elph", 6.17),
    ("eos digital rebel", 22.2),
    ("eos 5d", 36.0),
    ("eos 6d", 35.8),
    ("fc220", 6.17),
    ("fc300", 6.17),
    ("fc330", 6.17),
    ("fc350", 6.17),
    ("fc6310", 13.2),
    ("fc6510", 13.2),
    ("fc6520", 17.3),
    ("fc7203", 6.3),
    ("fc3170", 6.4),
    ("fc3411", 13.2),
    ("l1d-20c", 13.2),
    ("l2d-20c", 17.3),
    ("fc3582", 9.65),
    ("m3e", 17.3),
    ("zenmusep1", 35.9),
    ("anafi", 5.9),
    ("evo ii", 6.4),
    ("gr ii", 23.7),
    ("hero", 6.17),
];

pub fn read_meta(path: &Path) -> Result<Meta> {
    let mut head = vec![0u8; 512 << 10];
    let n = {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        let mut n = 0;
        loop {
            match f.read(&mut head[n..])? {
                0 => break n,
                k => n += k,
            }
        }
    };
    head.truncate(n);
    let mut m = Meta::default();
    let ex = exif::Reader::new().read_from_container(&mut std::io::BufReader::new(std::fs::File::open(path)?)).ok();
    if head.starts_with(&[0xff, 0xd8]) {
        (m.width, m.height) = jpeg_size(&head).ok_or_else(|| anyhow!("{}: not a usable JPEG", path.display()))?;
    } else {
        let t = skyloom_geo::Tiff::open(path)?;
        (m.width, m.height) = (t.width(), t.height());
    }
    if let Some(ex) = ex {
        use exif::{In, Tag, Value};
        let text = |t: Tag| -> String {
            match ex.get_field(t, In::PRIMARY).map(|f| &f.value) {
                Some(Value::Ascii(v)) if !v.is_empty() => {
                    String::from_utf8_lossy(&v[0]).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
                }
                _ => String::new(),
            }
        };
        let num = |t: Tag| -> Option<f64> {
            match &ex.get_field(t, In::PRIMARY)?.value {
                Value::Rational(v) => v.first().map(|r| r.to_f64()),
                Value::SRational(v) => v.first().map(|r| r.to_f64()),
                v => v.get_uint(0).map(f64::from),
            }
            .filter(|v| v.is_finite())
        };
        m.make = text(Tag::Make);
        m.model = text(Tag::Model);
        m.focal_mm = num(Tag::FocalLength).unwrap_or(0.0);
        let long = m.width.max(m.height) as f64;
        let model = m.model.to_ascii_lowercase();
        let by_sensor = SENSORS.iter().find(|s| model.contains(s.0)).map(|s| m.focal_mm / s.1);
        let by_plane = num(Tag::FocalPlaneXResolution).filter(|r| *r > 0.0).map(|r| {
            let unit = match num(Tag::FocalPlaneResolutionUnit).unwrap_or(2.0) as u32 {
                3 => 10.0,
                4 => 1.0,
                5 => 1e-3,
                _ => 25.4,
            };
            let ew = num(Tag::PixelXDimension).filter(|v| *v > 0.0).unwrap_or(long);
            m.focal_mm * r / unit / ew.max(1.0)
        });
        let by_35 = num(Tag::FocalLengthIn35mmFilm).filter(|v| *v > 0.0).map(|v| {
            // The equivalent is defined on the diagonal.
            let diag = (m.width as f64).hypot(m.height as f64);
            v / 43.267 * diag / long
        });
        m.focal_ratio = [by_35, by_plane, by_sensor].into_iter().flatten().find(|r| (0.2..12.0).contains(r));
        let dms = |t: Tag| -> Option<f64> {
            match &ex.get_field(t, In::PRIMARY)?.value {
                Value::Rational(v) if v.len() >= 3 => Some(v[0].to_f64() + v[1].to_f64() / 60.0 + v[2].to_f64() / 3600.0),
                _ => None,
            }
            .filter(|v| v.is_finite())
        };
        if let (Some(la), Some(lo)) = (dms(Tag::GPSLatitude), dms(Tag::GPSLongitude)) {
            if la != 0.0 || lo != 0.0 {
                m.lat = Some(if text(Tag::GPSLatitudeRef) == "S" { -la } else { la });
                m.lon = Some(if text(Tag::GPSLongitudeRef) == "W" { -lo } else { lo });
                let below = matches!(ex.get_field(Tag::GPSAltitudeRef, In::PRIMARY).and_then(|f| f.value.get_uint(0)), Some(1));
                m.alt = num(Tag::GPSAltitude).map(|a| if below { -a } else { a });
            }
        }
        m.time = parse_time(&text(Tag::DateTimeOriginal)).unwrap_or(0.0) + text(Tag::SubSecTimeOriginal).parse::<f64>().map_or(0.0, |s| s / 1000.0);
    }
    // XMP is plain text inside the header; the few values needed do not justify an XML parser.
    if let Some(i) = find(&head, b"<x:xmpmeta") {
        let end = find(&head[i..], b"</x:xmpmeta").map_or(head.len(), |e| i + e);
        let x = String::from_utf8_lossy(&head[i..end]);
        let v = |k: &str| xmp_number(&x, k);
        let rtk = v("drone-dji:RtkFlag").is_some_and(|f| f == 50.0);
        if let (Some(a), Some(b)) = (v("drone-dji:RtkStdLat"), v("drone-dji:RtkStdLon")) {
            if rtk {
                m.acc_xy = Some(a.max(b).max(0.02));
                m.acc_z = v("drone-dji:RtkStdHgt").map(|z| z.max(0.03));
            }
        } else if rtk {
            (m.acc_xy, m.acc_z) = (Some(0.03), Some(0.06));
        }
        m.acc_xy = m.acc_xy.or(v("Camera:GPSXYAccuracy")).filter(|a| *a > 0.0);
        m.acc_z = m.acc_z.or(v("Camera:GPSZAccuracy")).filter(|a| *a > 0.0);
        if m.alt.is_none() {
            m.alt = v("drone-dji:AbsoluteAltitude");
        }
    }
    Ok(m)
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// Finds `key="1.5"` or `<key>1.5</key>`.
fn xmp_number(x: &str, key: &str) -> Option<f64> {
    let r = &x[x.find(key)? + key.len()..];
    let r = r.trim_start_matches(|c: char| c == '=' || c == '"' || c == '\'' || c == '>' || c.is_whitespace());
    let e = r.find(|c: char| !(c.is_ascii_digit() || "+-.eE".contains(c))).unwrap_or(r.len());
    r[..e].parse().ok()
}

fn jpeg_size(b: &[u8]) -> Option<(usize, usize)> {
    let mut i = 2;
    while i + 9 < b.len() {
        if b[i] != 0xff {
            i += 1;
            continue;
        }
        let m = b[i + 1];
        if m == 0xff || m == 0 || (0xd0..=0xd8).contains(&m) {
            i += if m == 0xff { 1 } else { 2 };
            continue;
        }
        if (0xc0..=0xcf).contains(&m) && ![0xc4, 0xc8, 0xcc].contains(&m) {
            let n = |o: usize| (b[o] as usize) << 8 | b[o + 1] as usize;
            return Some((n(i + 7), n(i + 5)));
        }
        i += 2 + ((b[i + 2] as usize) << 8 | b[i + 3] as usize);
    }
    None
}

fn parse_time(s: &str) -> Option<f64> {
    let n: Vec<i64> = s.split([':', ' ', '-', 'T']).filter_map(|p| p.get(..p.len().min(4))?.parse().ok()).collect();
    let [y, mo, d, h, mi, se] = n.get(..6)?.try_into().ok()?;
    // Days from civil date.
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(((era * 146097 + doe - 719468) * 86400 + h * 3600 + mi * 60 + se) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_preserves_mean() {
        let s = Rgb { w: 101, h: 67, px: (0..101 * 67 * 3).map(|i| (i * 7 % 256) as u8).collect() };
        let d = shrink(&s, 40, 23);
        let mean = |r: &Rgb| r.px.iter().map(|v| *v as f64).sum::<f64>() / r.px.len() as f64;
        assert!((mean(&s) - mean(&d)).abs() < 1.0);
    }

    #[test]
    fn xmp_and_time() {
        assert_eq!(xmp_number(r#"drone-dji:RtkFlag="50" a"#, "drone-dji:RtkFlag"), Some(50.0));
        assert_eq!(xmp_number("<Camera:Yaw>-3.5</Camera:Yaw>", "Camera:Yaw"), Some(-3.5));
        assert_eq!(parse_time("1970:01:02 00:00:01"), Some(86401.0));
    }
}
