use std::{env, net::SocketAddr};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let bind = match env::var("GATEWAY_BIND_ADDR") {
        Err(env::VarError::NotPresent) => SocketAddr::from(([127, 0, 0, 1], 8080)),
        value => value
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or("invalid GATEWAY_BIND_ADDR: expected IP:port")?,
    };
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
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|_| "cannot listen on gateway address")?;
    axum::serve(listener, app)
        .await
        .map_err(|_| "gateway stopped unexpectedly")
}
