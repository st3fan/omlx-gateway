use std::net::Ipv4Addr;

use axum::Router;
use tokio::net::TcpListener;

pub async fn serve(app: Router) -> String {
    serve_on(app, Ipv4Addr::LOCALHOST).await
}

pub async fn serve_on(app: Router, host: Ipv4Addr) -> String {
    let listener = TcpListener::bind((host, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}
