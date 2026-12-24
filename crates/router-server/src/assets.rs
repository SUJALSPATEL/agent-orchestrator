//! The dashboard's files, compiled into the program in release builds.

use axum::{
    http::{StatusCode, Uri, header},
    response::{Html, IntoResponse, Response},
};

#[derive(rust_embed::Embed)]
#[folder = "../../dashboard/dist"]
#[allow_missing = true]
struct Dashboard;

const MISSING: &str = "<!doctype html><title>Agent Router</title><p>The API is running, but this build \
does not include the dashboard. Run <code>npm ci &amp;&amp; npm run build</code> in <code>dashboard</code>, \
then rebuild router.";

pub(crate) async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let asset = |path: &str| {
        Dashboard::get(path).map(|file| {
            // File names under assets/ contain a hash of their content.
            let cache = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            let kind = file.metadata.mimetype().to_string();
            (
                [
                    (header::CONTENT_TYPE, kind),
                    (header::CACHE_CONTROL, cache.into()),
                ],
                file.data,
            )
                .into_response()
        })
    };
    if let Some(found) = asset(path).filter(|_| !path.is_empty()) {
        return found;
    }
    if path.starts_with("assets/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Any other address is a page of the single-page application.
    asset("index.html").unwrap_or_else(|| Html(MISSING).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `allow_missing` would otherwise hide a wrong folder.
    #[tokio::test]
    async fn a_built_dashboard_is_included() {
        let built = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dashboard/dist/index.html"
        );
        assert_eq!(
            std::path::Path::new(built).exists(),
            Dashboard::get("index.html").is_some()
        );
        let missing = serve(Uri::from_static("/assets/none.js")).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
