// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    required_env, resource_failed, resource_ready, CosmosResourceManager, ResourceManagerError,
    ResourceThroughput, Result, ACCOUNT_NAME_ENV_VAR, LOCATION_ENV_VAR, POLL_INTERVAL,
    RESOURCE_GROUP_ENV_VAR, SUBSCRIPTION_ID_ENV_VAR,
};
use async_trait::async_trait;
use azure_core::{
    credentials::{AccessToken, TokenCredential, TokenRequestOptions},
    time::OffsetDateTime,
};
use azure_identity::{AzureCliCredential, AzureCliCredentialOptions};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{sleep, timeout};

/// Test-only ARM access confined to containers created by this run in an existing database.
#[derive(Debug)]
pub struct ExistingDatabase {
    name: String,
    url: String,
    location: String,
    credential: Arc<dyn TokenCredential>,
    http: Client,
    owned: Mutex<BTreeMap<String, String>>,
}

// The CLI credential starts a new process per call. Cache separately for the
// ARM and Cosmos audiences within this one account and tenant.
#[derive(azure_core::fmt::SafeDebug)]
struct TestCredential {
    cli: Arc<AzureCliCredential>,
    tokens: tokio::sync::Mutex<BTreeMap<Vec<String>, AccessToken>>,
}

#[async_trait]
impl TokenCredential for TestCredential {
    async fn get_token(
        &self,
        scopes: &[&str],
        options: Option<TokenRequestOptions<'_>>,
    ) -> azure_core::Result<AccessToken> {
        let key: Vec<_> = scopes.iter().map(|s| s.to_string()).collect();
        let mut tokens = self.tokens.lock().await;
        if let Some(token) = tokens.get(&key) {
            if token.expires_on > OffsetDateTime::now_utc() + Duration::from_secs(300) {
                return Ok(token.clone());
            }
        }
        let token = self.cli.get_token(scopes, options).await?;
        tokens.insert(key, token.clone());
        Ok(token)
    }
}

fn denied() -> ResourceManagerError {
    ResourceManagerError::new("existing database mode permits only run-owned container operations")
}

fn segment(name: &str) -> Result<String> {
    let value = required_env(name)?;
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ResourceManagerError::new(format!(
            "invalid ARM path segment in {name}"
        )));
    }
    Ok(value)
}

impl ExistingDatabase {
    /// Opens a container manager for `COSMOS_EXISTING_DATABASE`.
    ///
    /// Set `COSMOS_TENANT_ID`, `COSMOS_SUBSCRIPTION_ID`, `COSMOS_RESOURCE_GROUP`,
    /// `COSMOS_ACCOUNT_NAME` and `COSMOS_LOCATION`. The endpoint must match the
    /// public-cloud account. Both clients use the same Azure CLI sign-in.
    pub fn from_env(endpoint: &str) -> Result<Self> {
        let name = segment("COSMOS_EXISTING_DATABASE")?;
        let subscription = segment(SUBSCRIPTION_ID_ENV_VAR)?;
        let group = segment(RESOURCE_GROUP_ENV_VAR)?;
        let account = segment(ACCOUNT_NAME_ENV_VAR)?;
        let expected = format!("https://{account}.documents.azure.com");
        if endpoint.trim_end_matches('/').trim_end_matches(":443") != expected {
            return Err(ResourceManagerError::new(
                "data-plane endpoint does not match the selected ARM account",
            ));
        }
        let credential = AzureCliCredential::new(Some(AzureCliCredentialOptions {
            tenant_id: Some(required_env("COSMOS_TENANT_ID")?),
            ..Default::default()
        }))?;
        let url = format!(
            "https://management.azure.com/subscriptions/{subscription}/resourceGroups/{group}\
             /providers/Microsoft.DocumentDB/databaseAccounts/{account}/sqlDatabases/{name}/containers"
        );
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| ResourceManagerError::new("could not build ARM client"))?;
        Ok(Self {
            name,
            url,
            location: required_env(LOCATION_ENV_VAR)?,
            credential: Arc::new(TestCredential {
                cli: credential,
                tokens: Default::default(),
            }),
            http,
            owned: Mutex::default(),
        })
    }

    /// Database name to use for all data-plane requests.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Use the same CLI tenant for the test client and provisioning.
    pub fn credential(&self) -> Arc<dyn TokenCredential> {
        self.credential.clone()
    }

    /// Enable item TTL without a default expiry on a temporary source container.
    pub async fn enable_item_ttl(&self, db: &str, id: &str) -> Result<()> {
        self.verify_owned(db, id).await?;
        let current = self
            .request(Method::GET, id, None)
            .await?
            .ok_or_else(denied)?;
        let partition_key = &current["properties"]["resource"]["partitionKey"];
        let body = json!({
            "location": self.location,
            "properties": {
                "resource": {"id": id, "partitionKey": partition_key, "defaultTtl": -1},
                "options": {}
            }
        });
        self.request(Method::PUT, id, Some(body)).await?;
        self.wait(id, |r| {
            r.is_some_and(|v| v["properties"]["resource"]["defaultTtl"] == -1)
        })
        .await?;
        Ok(())
    }

    fn check(&self, db: &str, id: &str) -> Result<()> {
        if db != self.name
            || !id.starts_with("spec-")
            || id.len() < 32
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(denied());
        }
        Ok(())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>> {
        let token = self
            .credential
            .get_token(&["https://management.azure.com/.default"], None)
            .await?;
        let mut request = self
            .http
            .request(
                method.clone(),
                format!("{}/{path}?api-version=2024-11-15", self.url),
            )
            .bearer_auth(token.token.secret());
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.map_err(|_| {
            ResourceManagerError::new(format!("ARM {method} {path} transport failure"))
        })?;
        let status = response.status();
        if method == Method::GET && status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(ResourceManagerError::new(format!(
                "ARM {method} {path} returned {status}"
            )));
        }
        if method != Method::GET {
            return Ok(Some(Value::Null));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| ResourceManagerError::new("missing ARM response body"))?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    async fn wait(
        &self,
        path: &str,
        ready: impl Fn(Option<&Value>) -> bool,
    ) -> Result<Option<Value>> {
        timeout(Duration::from_secs(900), async {
            loop {
                let resource = self.request(Method::GET, path, None).await?;
                if resource.as_ref().is_some_and(resource_failed) {
                    return Err(ResourceManagerError::new(format!(
                        "ARM provisioning failed: {path}"
                    )));
                }
                if ready(resource.as_ref()) {
                    return Ok(resource);
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .map_err(|_| ResourceManagerError::new(format!("ARM operation timed out: {path}")))?
    }

    async fn owned_container_exists(&self, db: &str, id: &str) -> Result<bool> {
        self.check(db, id)?;
        let expected = self
            .owned
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(denied)?;
        let Some(actual) = self.request(Method::GET, id, None).await? else {
            return Ok(false);
        };
        if actual["properties"]["resource"]["_rid"] != expected {
            return Err(denied());
        }
        Ok(true)
    }

    async fn verify_owned(&self, db: &str, id: &str) -> Result<()> {
        if !self.owned_container_exists(db, id).await? {
            return Err(denied());
        }
        Ok(())
    }

    /// Verify each cleanup independently, including after an earlier teardown failure.
    pub async fn cleanup(&self) -> Result<()> {
        let ids: Vec<_> = self.owned.lock().unwrap().keys().cloned().collect();
        let mut result = Ok(());
        for id in ids {
            if let Err(error) = self.delete_container(&self.name, &id).await {
                eprintln!("Cleanup failed for {id}: {error}");
                result = Err(error);
            }
        }
        result
    }
}

#[async_trait]
impl CosmosResourceManager for ExistingDatabase {
    async fn create_database(&self, _: &str) -> Result<()> {
        Err(denied())
    }
    async fn delete_database(&self, _: &str) -> Result<()> {
        Err(denied())
    }
    async fn read_database_throughput(&self, _: &str) -> Result<Option<ResourceThroughput>> {
        Err(denied())
    }
    async fn merge_partitions(&self, _: &str, _: &str) -> Result<()> {
        Err(denied())
    }

    async fn create_or_update_container(
        &self,
        db: &str,
        id: &str,
        resource: &Value,
        throughput: Option<ResourceThroughput>,
    ) -> Result<()> {
        self.check(db, id)?;
        if resource["id"] != id || self.request(Method::GET, id, None).await?.is_some() {
            return Err(denied());
        }
        let Some(ResourceThroughput::Manual(ru)) = throughput else {
            return Err(denied());
        };
        let body = json!({"location":self.location,"properties":{"resource":resource,"options":{"throughput":ru}}});
        eprintln!("ARM create requested {id} ({ru} RU/s)");
        self.request(Method::PUT, id, Some(body)).await?;
        let created = self
            .wait(id, |r| r.is_some_and(resource_ready))
            .await?
            .ok_or_else(denied)?;
        let actual = &created["properties"]["resource"];
        let rid = actual["_rid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ResourceManagerError::new(format!("missing ARM RID for {id}")))?;
        if actual["id"] != id {
            return Err(denied());
        }
        self.owned.lock().unwrap().insert(id.into(), rid.into());
        eprintln!("ARM create confirmed {id}");
        Ok(())
    }

    async fn delete_container(&self, db: &str, id: &str) -> Result<()> {
        if self.owned_container_exists(db, id).await? {
            self.request(Method::DELETE, id, None).await?;
            self.wait(id, |r| r.is_none()).await?;
        }
        self.owned.lock().unwrap().remove(id);
        eprintln!("ARM delete verified {id}");
        Ok(())
    }

    async fn read_container_throughput(&self, db: &str, id: &str) -> Result<ResourceThroughput> {
        self.verify_owned(db, id).await?;
        let path = format!("{id}/throughputSettings/default");
        let data = self
            .request(Method::GET, &path, None)
            .await?
            .ok_or_else(denied)?;
        Ok(ResourceThroughput::Manual(
            data["properties"]["resource"]["throughput"]
                .as_u64()
                .ok_or_else(denied)?,
        ))
    }

    async fn replace_container_throughput(
        &self,
        db: &str,
        id: &str,
        throughput: ResourceThroughput,
    ) -> Result<ResourceThroughput> {
        if throughput != ResourceThroughput::Manual(13_000)
            || self.read_container_throughput(db, id).await? != ResourceThroughput::Manual(1_000)
        {
            return Err(denied());
        }
        let path = format!("{id}/throughputSettings/default");
        self.request(
            Method::PUT,
            &path,
            Some(json!({"properties":{"resource":{"throughput":13000}}})),
        )
        .await?;
        self.wait(&path, |r| {
            r.is_some_and(|v| v["properties"]["resource"]["throughput"] == 13000)
        })
        .await?;
        Ok(throughput)
    }
}
