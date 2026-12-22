//! Options of the built-in engine. Names shared with OpenDroneMap mean the
//! same thing, so presets work with either.
use serde_json::{json, Value};
use skyloom_engine::pipeline::Options;

pub fn describe() -> Value {
    json!([
        {"name": "quality", "type": "enum", "value": "balanced", "domain": ["fast", "balanced", "high"],
         "help": "How much detail to work with. High takes about two and a half times as long as balanced."},
        {"name": "orthophoto-resolution", "type": "float", "value": "5", "domain": "float > 0.0",
         "help": "Orthophoto pixel size in cm. Never finer than the photos themselves."},
        {"name": "dem-resolution", "type": "float", "value": "5", "domain": "float > 0.0",
         "help": "Surface and terrain model pixel size in cm. Limited by the quality setting."},
        {"name": "gps-accuracy", "type": "float", "value": "", "domain": "float > 0.0",
         "help": "How far to trust photo positions, in metres. Leave empty to use what the drone recorded. Use about 0.05 for RTK."},
        {"name": "matcher-neighbors", "type": "int", "value": "14", "domain": "int >= 4",
         "help": "How many nearby photos to compare each photo with. Raise it if photos are left out."},
        {"name": "use-fixed-camera-params", "type": "bool", "value": "false", "domain": "bool",
         "help": "Do not calibrate the lens during processing."},
        {"name": "skip-orthophoto", "type": "bool", "value": "false", "domain": "bool", "help": "Do not make an orthophoto or textured model."},
        {"name": "skip-3dmodel", "type": "bool", "value": "false", "domain": "bool", "help": "Do not make a textured 3D model."},
        {"name": "skip-pointcloud", "type": "bool", "value": "false", "domain": "bool", "help": "Do not write a point cloud."}
    ])
}

/// Turns `[{name, value}]` into engine settings, plus names that have no effect here.
pub fn parse(list: &Value) -> (Options, Vec<String>) {
    let mut o = Options { dtm: true, ..Default::default() };
    let mut ignored = vec![];
    let set = |o: &mut Options, q: &str| match q {
        "fast" => (o.feature_size, o.max_features, o.dense_size) = (1600, 4000, 800),
        "high" => (o.feature_size, o.max_features, o.dense_size) = (2600, 9000, 2200),
        _ => {}
    };
    for e in list.as_array().into_iter().flatten() {
        let Some(name) = e["name"].as_str() else { continue };
        let v = &e["value"];
        let text = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        let num = text.trim().parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0);
        let on = v.as_bool().unwrap_or(text == "true" || text.is_empty());
        match name {
            "quality" => set(&mut o, &text),
            "pc-quality" | "feature-quality" => set(&mut o, match text.as_str() {
                "ultra" | "high" => "high",
                "low" | "lowest" => "fast",
                _ => "balanced",
            }),
            "orthophoto-resolution" => o.ortho_res = num.unwrap_or(5.0) / 100.0,
            "dem-resolution" => o.dem_res = num.unwrap_or(5.0) / 100.0,
            "gps-accuracy" => o.gps_accuracy = num,
            "matcher-neighbors" => o.neighbors = num.map_or(14, |n| n as usize).clamp(4, 200),
            "use-fixed-camera-params" => o.fix_lens = on,
            "skip-orthophoto" if on => (o.ortho, o.mesh) = (false, false),
            "skip-3dmodel" if on => o.mesh = false,
            "skip-pointcloud" if on => o.cloud = false,
            // Always produced, or already how this engine works.
            "dsm" | "dtm" | "auto-boundary" | "cog" | "fast-orthophoto" | "gltf" => {}
            "skip-orthophoto" | "skip-3dmodel" | "skip-pointcloud" => {}
            other => ignored.push(other.to_string()),
        }
    }
    (o, ignored)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn understands_odm_style_options() {
        let (o, ig) = parse(&json!([{"name": "dsm", "value": true}, {"name": "orthophoto-resolution", "value": "2.5"},
            {"name": "pc-quality", "value": "high"}, {"name": "skip-3dmodel", "value": true}, {"name": "mesh-size", "value": 5}]));
        assert!((o.ortho_res - 0.025).abs() < 1e-12 && !o.mesh && o.ortho && o.dense_size > 2000);
        assert_eq!(ig, ["mesh-size"]);
    }
}
