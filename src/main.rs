use omlx_gateway::{Upstream, UsageConfig};
use std::{collections::BTreeMap, env, ffi::OsString, net::SocketAddr};
use tokio::net::TcpListener;

fn upstreams(vars: impl Iterator<Item = (OsString, OsString)>) -> Result<Vec<Upstream>, String> {
    let mut servers = BTreeMap::<usize, Upstream>::new();
    for (name, value) in vars {
        let Some((number, field @ ("ENDPOINT" | "API_KEY" | "PREFIX" | "ALLOW_HTTP"))) = name
            .to_str()
            .and_then(|s| s.strip_prefix("OMLX"))
            .and_then(|s| s.split_once('_'))
        else {
            continue;
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if number.starts_with('0') {
            return Err(format!(
                "invalid OMLX{number}_{field}: number servers from 1 without leading zeros"
            ));
        }
        let index = number
            .parse::<usize>()
            .map_err(|_| format!("invalid OMLX{number}_{field}: server number too large"))?;
        let server = servers.entry(index).or_default();
        let value = value
            .into_string()
            .map_err(|_| format!("invalid OMLX{index}_{field}"))?;
        match field {
            "ENDPOINT" => server.endpoint = value,
            "API_KEY" => server.key = value,
            "ALLOW_HTTP" => {
                server.allow_http = value.parse().map_err(|_| {
                    format!("invalid OMLX{index}_ALLOW_HTTP: expected true or false")
                })?;
            }
            _ => server.prefix = Some(value),
        }
    }
    for (expected, &index) in (1..).zip(servers.keys()) {
        if index != expected {
            return Err(format!(
                "missing OMLX{expected}_ENDPOINT and OMLX{expected}_API_KEY"
            ));
        }
    }
    Ok(servers.into_values().collect())
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let bind = match env::var("GATEWAY_BIND_ADDR") {
        Err(env::VarError::NotPresent) => SocketAddr::from(([127, 0, 0, 1], 8080)),
        value => value
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or("invalid GATEWAY_BIND_ADDR: expected IP:port")?,
    };
    let public = match env::var("GATEWAY_DASHBOARD_PUBLIC") {
        Err(env::VarError::NotPresent) => false,
        value => value
            .ok()
            .and_then(|s| s.parse::<bool>().ok())
            .ok_or("invalid GATEWAY_DASHBOARD_PUBLIC: expected true or false")?,
    };
    let usage = match (
        env::var_os("GATEWAY_USAGE_DIR"),
        env::var_os("GATEWAY_DASHBOARD_PASSWORD"),
        public,
    ) {
        (None, None, false) => None,
        (Some(dir), None, true) if !dir.is_empty() => Some(UsageConfig::Public {
            directory: dir.into(),
        }),
        (Some(dir), Some(password), false) if !dir.is_empty() => Some(UsageConfig::Private {
            directory: dir.into(),
            password: password
                .into_string()
                .map_err(|_| "invalid GATEWAY_DASHBOARD_PASSWORD")?,
        }),
        (_, Some(_), true) => {
            return Err(
                "unset GATEWAY_DASHBOARD_PASSWORD when GATEWAY_DASHBOARD_PUBLIC is true".into(),
            );
        }
        _ => {
            return Err(
                "set GATEWAY_USAGE_DIR with either GATEWAY_DASHBOARD_PASSWORD or GATEWAY_DASHBOARD_PUBLIC=true".into(),
            );
        }
    };
    let (app, summary) = omlx_gateway::gateway_with_usage(
        &env::var("GATEWAY_API_KEY").unwrap_or_default(),
        upstreams(env::vars_os())?,
        usage,
    )
    .await?;
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|_| "cannot listen on gateway address")?;
    println!("{summary}");
    drop(summary);
    axum::serve(listener, app)
        .await
        .map_err(|_| "gateway stopped unexpectedly".into())
}

#[test]
fn pairs_servers_in_numeric_order() {
    let vars = (1..=10).rev().flat_map(|n| {
        [
            (format!("OMLX{n}_API_KEY").into(), format!("key-{n}").into()),
            (
                format!("OMLX{n}_ENDPOINT").into(),
                format!("https://server-{n}").into(),
            ),
        ]
    });
    let servers = upstreams(vars).unwrap();
    assert_eq!(servers.len(), 10);
    for (n, server) in (1..).zip(servers) {
        assert_eq!(server.endpoint, format!("https://server-{n}"));
        assert_eq!(server.key, format!("key-{n}"));
        assert_eq!(server.prefix, None);
    }
}
