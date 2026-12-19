use axum::extract::{OriginalUri, Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::serve_federation_media_response;
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/media/thumbnail/{media_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path(media_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve_federation_media_response(&state, &headers, &uri, &media_id).await
}
