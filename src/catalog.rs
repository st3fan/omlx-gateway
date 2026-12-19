use std::{collections::HashMap, time::Duration};

use axum::body::{Body, Bytes, to_bytes};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub struct Backend {
    pub label: &'static str,
    pub key: String,
    pub chat_url: Url,
}

impl Backend {
    pub fn new(
        label: &'static str,
        (endpoint, key): (String, String),
    ) -> Result<Self, &'static str> {
        let mut url = Url::parse(&endpoint).map_err(|_| "invalid oMLX endpoint")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("expected an oMLX HTTP(S) origin");
        }
        url.set_path("/v1/chat/completions");
        Ok(Self {
            label,
            key,
            chat_url: url,
        })
    }

    pub async fn discover(&self, client: &Client) -> Result<Catalog, &'static str> {
        let mut url = self.chat_url.clone();
        url.set_path("/v1/models");
        let response = client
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

pub fn merge(catalogs: [Catalog; 2]) -> (Bytes, HashMap<String, usize>) {
    // Count all advertisements before filtering: even a non-chat duplicate makes an ID ambiguous.
    let mut counts = HashMap::new();
    for model in catalogs.iter().flat_map(|c| &c.data) {
        *counts.entry(model.id.clone()).or_insert(0) += 1;
    }
    let mut routes = HashMap::new();
    let mut data = Vec::new();
    for (index, catalog) in catalogs.into_iter().enumerate() {
        for model in catalog.data {
            if counts[&model.id] == 1 && matches!(model.model_type.as_deref(), Some("llm" | "vlm"))
            {
                routes.insert(model.id.clone(), index);
                data.push(model);
            }
        }
    }
    let catalog = Catalog {
        object: "list".into(),
        data,
    };
    (serde_json::to_vec(&catalog).unwrap().into(), routes)
}
