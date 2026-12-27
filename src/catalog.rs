use std::{collections::HashMap, fmt::Write, time::Duration};

use axum::body::{Body, to_bytes};
use futures_util::future::try_join_all;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub struct Backend {
    pub client: Client,
    pub key: String,
    pub origin: Url,
    pub prefix: Option<String>,
}

impl Backend {
    pub fn new(server: crate::Upstream) -> Result<Self, &'static str> {
        let url = Url::parse(&server.endpoint).map_err(|_| "invalid oMLX endpoint")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("expected an oMLX HTTP(S) origin");
        }
        Ok(Self {
            client: crate::transport::client(&url, server.allow_http)?,
            key: server.key,
            origin: url,
            prefix: server.prefix,
        })
    }

    async fn discover(&self) -> Result<Catalog, &'static str> {
        let mut url = self.origin.clone();
        url.set_path("/v1/models");
        let response = self
            .client
            .get(url)
            .bearer_auth(&self.key)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| "oMLX discovery failed")?;
        if response.status() != 200 {
            return Err("oMLX discovery failed");
        }
        let bytes = to_bytes(Body::from_stream(response.bytes_stream()), 4 * 1024 * 1024)
            .await
            .map_err(|_| "cannot read oMLX catalog")?;
        let catalog: Catalog = crate::parse_object(&bytes).ok_or("invalid oMLX catalog")?;
        if catalog.object != "list" || catalog.data.iter().any(|m| m.id.trim().is_empty()) {
            return Err("invalid oMLX catalog");
        }
        Ok(catalog)
    }
}

#[derive(Deserialize, Serialize)]
pub struct Catalog {
    object: String,
    data: Vec<Model>,
}

#[derive(Deserialize, Serialize)]
struct Model {
    id: String,
    model_type: Option<String>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

pub struct Route {
    pub index: usize,
    pub original: Option<String>,
    embedding: bool,
}

pub struct Snapshot {
    models: Catalog,
    routes: HashMap<String, Route>,
    ambiguous: usize,
}

impl Snapshot {
    pub fn into_chat_models(mut self) -> Catalog {
        self.models.data.retain(|m| !self.routes[&m.id].embedding);
        self.models
    }

    pub fn into_route(mut self, id: &str, embedding: bool) -> Option<Route> {
        self.routes
            .remove(id)
            .filter(|route| route.embedding == embedding)
    }
}

pub async fn discover(backends: &[Backend]) -> Result<Snapshot, String> {
    // Keep catalog indices aligned with the backends even when discovery finishes out of order.
    let catalogs = try_join_all((1..).zip(backends).map(async |(number, backend)| {
        backend
            .discover()
            .await
            .map_err(|error| format!("omlx{number}: {error}"))
    }))
    .await?;

    let mut counts = HashMap::new();
    let mut routes = HashMap::new();
    let mut data = Vec::new();
    for (index, catalog) in catalogs.into_iter().enumerate() {
        for mut model in catalog.data {
            let original = backends[index].prefix.as_ref().map(|prefix| {
                let public = format!("{prefix}/{}", model.id);
                std::mem::replace(&mut model.id, public)
            });
            // Even an unsupported model type makes a matching public ID ambiguous.
            let count = counts.entry(model.id.clone()).or_insert(0);
            *count += 1;
            if *count > 1 {
                routes.remove(&model.id);
            } else {
                let embedding = match model.model_type.as_deref() {
                    Some("llm" | "vlm") => false,
                    Some("embedding") => true,
                    _ => continue,
                };
                routes.insert(
                    model.id.clone(),
                    Route {
                        index,
                        original,
                        embedding,
                    },
                );
                data.push(model);
            }
        }
    }
    data.retain(|model| routes.contains_key(&model.id));
    Ok(Snapshot {
        models: Catalog {
            object: "list".into(),
            data,
        },
        routes,
        ambiguous: counts.values().filter(|&&count| count > 1).count(),
    })
}

pub fn startup_summary(backends: &[Backend], snapshot: &Snapshot) -> String {
    let mut ids = vec![Vec::new(); backends.len()];
    for model in &snapshot.models.data {
        let route = &snapshot.routes[&model.id];
        ids[route.index].push((model.id.as_str(), route.embedding));
    }
    let ambiguous = snapshot.ambiguous;
    let mut out = format!("oMLX Gateway v{}\n", env!("CARGO_PKG_VERSION"));
    let mut total = 0;
    for (index, (server, models)) in backends.iter().zip(ids).enumerate() {
        let host = server.origin.host_str().unwrap();
        // Validated keys are ASCII. Never show an entire short key.
        let key = &server.key;
        let suffix = if key.len() > 2 {
            &key[key.len() - 2..]
        } else {
            ""
        };
        write!(out, "\nomlx{}  {host}  key=…{suffix}", index + 1).unwrap();
        if let Some(prefix) = &server.prefix {
            write!(out, "  prefix={prefix}").unwrap();
        }
        writeln!(out, "  models={}", models.len()).unwrap();
        total += models.len();
        for (id, embedding) in models {
            let label = if embedding { "embedding: " } else { "" };
            writeln!(out, "  {label}{id:?}").unwrap();
        }
    }
    if ambiguous > 0 {
        writeln!(
            out,
            "\nAmbiguous IDs excluded: {ambiguous}. Set distinct OMLX<N>_PREFIX values."
        )
        .unwrap();
    }
    write!(out, "\nTotal: models={total}  servers={}", backends.len()).unwrap();
    out
}
