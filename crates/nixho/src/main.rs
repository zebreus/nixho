use axum::{routing::get, Router};
use clap::Parser;
use std::net::SocketAddr;

#[derive(Parser)]
#[command(name = "nixho", about = "A small HTTP greeting service")]
struct Cli {
    #[arg(long, env = "NIXHO_PORT", default_value = "8080")]
    port: u16,
}

async fn root() -> String {
    nixho_lib::greeting()
}

fn app() -> Router {
    Router::new().route("/", get(root))
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let addr = SocketAddr::from(([0, 0, 0, 0], cli.port));
    eprintln!("listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind");
    axum::serve(listener, app()).await.expect("server error");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn root_returns_greeting() {
        let response = app()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("nixho"),
            "response should contain nixho, got: {text}"
        );
    }

    #[tokio::test]
    async fn not_found_for_unknown_route() {
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
