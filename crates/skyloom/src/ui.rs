//! The web interface, compiled into the program.
use axum::{
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
};

#[derive(rust_embed::RustEmbed)]
#[folder = "web/"]
struct Files;

pub async fn serve(uri: Uri) -> Response {
    let p = uri.path().trim_start_matches('/');
    let (name, f) = match Files::get(p) {
        Some(f) if !p.is_empty() => (p, f),
        // Page addresses are handled in the browser.
        _ if !p.contains('.') => ("index.html", Files::get("index.html").expect("index.html is built in")),
        _ => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };
    let ty = mime_guess::from_path(name).first_or_octet_stream();
    let ty = if ty.type_() == "text" { format!("{ty}; charset=utf-8") } else { ty.to_string() };
    let cache = if name.starts_with("vendor/") { "public, max-age=604800" } else { "no-cache" };
    let tag = format!("\"{}\"", f.metadata.sha256_hash()[..8].iter().map(|b| format!("{b:02x}")).collect::<String>());
    (
        [
            (header::CONTENT_TYPE, ty),
            (header::CACHE_CONTROL, cache.to_string()),
            (header::ETAG, tag),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' blob:; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; \
                 img-src 'self' data: blob: https://tile.openstreetmap.org https://server.arcgisonline.com; connect-src 'self' blob: data:; object-src 'none'; base-uri 'none'"
                    .to_string(),
            ),
        ],
        f.data.into_owned(),
    )
        .into_response()
}
