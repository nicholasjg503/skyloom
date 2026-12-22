//! Thin wrapper over `proj4rs` working in degrees for geographic systems.
use anyhow::{anyhow, bail, Result};
use proj4rs::{proj::Proj, transform::transform};
use std::{fmt, sync::Arc};

#[derive(Clone)]
pub struct Crs {
    pub epsg: Option<u32>,
    pub proj4: String,
    proj: Arc<Proj>,
}

impl fmt::Debug for Crs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.id())
    }
}

impl Crs {
    pub fn from_epsg(code: u32) -> Result<Self> {
        let def = u16::try_from(code)
            .ok()
            .and_then(crs_definitions::from_code)
            .ok_or_else(|| anyhow!("EPSG:{code} is not a known coordinate system"))?;
        let mut c = Self::from_proj4(def.proj4)?;
        c.epsg = Some(code);
        Ok(c)
    }

    pub fn from_proj4(s: &str) -> Result<Self> {
        let s = s.trim();
        let proj = Proj::from_proj_string(s).map_err(|e| anyhow!("unsupported projection '{s}': {e}"))?;
        Ok(Self { epsg: None, proj4: s.to_string(), proj: Arc::new(proj) })
    }

    /// Accepts `EPSG:2193`, `2193`, a proj4 string, or ODM's `WGS84 UTM 17N`.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        let up = s.to_ascii_uppercase();
        if s.starts_with('+') {
            // Recognise plain UTM so that outputs carry a proper EPSG code.
            let c = Self::from_proj4(s)?;
            if up.contains("+PROJ=UTM") && (up.contains("WGS84") || up.contains("EPSG:326") || up.contains("EPSG:327")) {
                if let Some(z) = up.split("+ZONE=").nth(1).and_then(|t| t.split_whitespace().next()?.parse::<u32>().ok()) {
                    return Self::from_epsg(if up.contains("+SOUTH") { 32700 } else { 32600 } + z);
                }
            }
            return Ok(c);
        }
        if let Some(code) = up.strip_prefix("EPSG:").unwrap_or(&up).trim().parse::<u32>().ok() {
            return Self::from_epsg(code);
        }
        if up.starts_with("WGS84 UTM") {
            let z = up["WGS84 UTM".len()..].trim();
            let (num, hemi) = z.split_at(z.len().saturating_sub(1));
            let zone: u32 = num.trim().parse().map_err(|_| anyhow!("bad UTM zone '{s}'"))?;
            return Self::from_epsg(if hemi == "S" { 32700 } else { 32600 } + zone);
        }
        if up == "WGS84" || up == "WGS 84" {
            return Self::from_epsg(4326);
        }
        bail!("cannot understand coordinate system '{s}'")
    }

    pub fn wgs84() -> Self {
        Self::from_epsg(4326).expect("EPSG:4326 is built in")
    }
    pub fn web_mercator() -> Self {
        Self::from_epsg(3857).expect("EPSG:3857 is built in")
    }

    /// The UTM zone (WGS84) covering a position.
    pub fn utm_for(lon: f64, lat: f64) -> Result<Self> {
        let zone = (((lon + 180.0) / 6.0).floor() as i64).clamp(0, 59) as u32 + 1;
        Self::from_epsg(if lat < 0.0 { 32700 } else { 32600 } + zone)
    }

    pub fn is_geographic(&self) -> bool {
        self.proj.is_latlong()
    }

    pub fn id(&self) -> String {
        self.epsg.map_or_else(|| self.proj4.clone(), |e| format!("EPSG:{e}"))
    }

    pub fn wkt(&self) -> Option<&'static str> {
        self.epsg
            .and_then(|e| u16::try_from(e).ok())
            .and_then(crs_definitions::from_code)
            .map(|d| d.wkt)
    }

    pub fn same_as(&self, o: &Crs) -> bool {
        (self.epsg.is_some() && self.epsg == o.epsg) || self.proj4 == o.proj4
    }
}

/// Converts points from one CRS to another. Geographic coordinates are
/// (longitude, latitude) in degrees.
#[derive(Clone)]
pub struct Transformer {
    src: Crs,
    dst: Crs,
    identity: bool,
}

impl Transformer {
    pub fn new(src: &Crs, dst: &Crs) -> Self {
        Self { identity: src.same_as(dst), src: src.clone(), dst: dst.clone() }
    }

    pub fn xy(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        if self.identity {
            return Some((x, y));
        }
        let mut p = if self.src.is_geographic() { (x.to_radians(), y.to_radians(), 0.0) } else { (x, y, 0.0) };
        transform(&self.src.proj, &self.dst.proj, &mut p).ok()?;
        let r = if self.dst.is_geographic() { (p.0.to_degrees(), p.1.to_degrees()) } else { (p.0, p.1) };
        (r.0.is_finite() && r.1.is_finite()).then_some(r)
    }

    /// Bounding box of a transformed rectangle, sampling its edges.
    pub fn bounds(&self, b: [f64; 4]) -> Option<[f64; 4]> {
        let mut o = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for i in 0..=16 {
            let t = i as f64 / 16.0;
            let (x, y) = (b[0] + (b[2] - b[0]) * t, b[1] + (b[3] - b[1]) * t);
            for (px, py) in [(x, b[1]), (x, b[3]), (b[0], y), (b[2], y)] {
                let (u, v) = self.xy(px, py)?;
                o = [o[0].min(u), o[1].min(v), o[2].max(u), o[3].max(v)];
            }
        }
        Some(o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utm_round_trip() {
        let u = Crs::utm_for(-81.75, 41.30).unwrap();
        assert_eq!(u.epsg, Some(32617));
        let f = Transformer::new(&Crs::wgs84(), &u);
        let b = Transformer::new(&u, &Crs::wgs84());
        let (e, n) = f.xy(-81.75, 41.30).unwrap();
        assert!((e - 437_200.0).abs() < 200.0, "{e}");
        assert!((n - 4_572_300.0).abs() < 400.0, "{n}");
        let (lo, la) = b.xy(e, n).unwrap();
        assert!((lo + 81.75).abs() < 1e-8 && (la - 41.30).abs() < 1e-8);
    }

    #[test]
    fn nztm_origin() {
        // The projection origin (173E, 0S offset) defines the false easting.
        let f = Transformer::new(&Crs::wgs84(), &Crs::from_epsg(2193).unwrap());
        let (e, _) = f.xy(173.0, -41.0).unwrap();
        assert!((e - 1_600_000.0).abs() < 1e-3, "{e}");
    }

    #[test]
    fn parses_common_spellings() {
        for s in ["EPSG:32617", "32617", "WGS84 UTM 17N", "+proj=utm +zone=17 +datum=WGS84 +units=m +no_defs"] {
            assert_eq!(Crs::parse(s).unwrap().epsg, Some(32617), "{s}");
        }
        assert_eq!(Crs::parse("WGS84 UTM 60S").unwrap().epsg, Some(32760));
        assert!(Crs::parse("nonsense").is_err());
    }
}
