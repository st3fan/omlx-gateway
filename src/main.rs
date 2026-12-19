use std::env;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let app = omlx_gateway::gateway(
        &env::var("GATEWAY_API_KEY").unwrap_or_default(),
        [
            (
                env::var("OMLX1_ENDPOINT").unwrap_or_default(),
                env::var("OMLX1_API_KEY").unwrap_or_default(),
            ),
            (
                env::var("OMLX2_ENDPOINT").unwrap_or_default(),
                env::var("OMLX2_API_KEY").unwrap_or_default(),
            ),
        ],
    )
    .await?;
    let listener = TcpListener::bind("127.0.0.1:8080")
        .await
        .map_err(|_| "cannot listen on 127.0.0.1:8080")?;
    axum::serve(listener, app)
        .await
        .map_err(|_| "gateway stopped unexpectedly")
}
