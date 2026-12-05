//! A loopback axum server backed by [`MockForge`] (binary e2e only; it makes
//! no per-thread assertions).

use std::sync::Arc;

use ab_github::{Method, RawRequest};

use super::mock_forge::MockForge;

pub struct MockServer {
    _rt: tokio::runtime::Runtime,
    pub base: String,
    pub mock: Arc<MockForge>,
}

impl MockServer {
    pub fn start(mock: MockForge) -> Self {
        use axum::Router;
        use axum::body::Bytes;
        use axum::extract::State;
        use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
        use axum::response::{IntoResponse, Response};

        async fn handler(
            State(mock): State<Arc<MockForge>>,
            method: axum::http::Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let method = match method.as_str() {
                "POST" => Method::Post,
                "PUT" => Method::Put,
                "PATCH" => Method::Patch,
                "DELETE" => Method::Delete,
                _ => Method::Get,
            };
            let host = headers
                .get("host")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("127.0.0.1")
                .to_owned();
            let req = RawRequest {
                method,
                url: format!(
                    "http://{host}{}",
                    uri.path_and_query().map(|p| p.as_str()).unwrap_or("/")
                ),
                headers: headers
                    .iter()
                    .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
                    .collect(),
                body: (!body.is_empty()).then(|| body.to_vec()),
            };
            let resp = tokio::task::spawn_blocking(move || mock.handle(&req))
                .await
                .expect("mock handler");
            let mut out = (
                StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                resp.body,
            )
                .into_response();
            for (k, v) in resp.headers {
                if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
                    out.headers_mut().insert(k, v);
                }
            }
            out
        }

        let mock = Arc::new(mock);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handler).with_state(mock.clone());
        rt.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _rt: rt,
            base: format!("http://127.0.0.1:{}", addr.port()),
            mock,
        }
    }
}
