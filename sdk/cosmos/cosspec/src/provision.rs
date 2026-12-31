// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Creating and deleting databases and containers for specs.
//!
//! [`ControlPlaneProvisioner`] uses the SDK's `control_plane` APIs and therefore
//! needs key-based auth. Existing-database mode uses Entra and Azure Resource Manager.
//!
//! Every method takes the harness client to provision through, so the requests
//! are recorded with the spec that caused them. Provisioners that don't use the
//! data plane may ignore it.

use crate::{profiles::ContainerProfile, SpecResult};
use async_trait::async_trait;
use azure_data_cosmos::{
    models::{ContainerProperties, DatabaseProperties, ThroughputProperties},
    options::{ChangeFeedStartFrom, CreateContainerOptions},
    CosmosClient, FeedScope, Query,
};
use azure_data_cosmos_test::resource_manager::{
    CosmosResourceManager, ExistingDatabase, ResourceThroughput,
};
use futures::{StreamExt, TryStreamExt};
use std::{fmt::Debug, time::Duration};

/// The RU/s per physical partition a provisioner requests to get more than one
/// physical partition from the service.
pub const RU_PER_PHYSICAL_PARTITION: u64 = 10_000;

/// Creates and deletes the resources specs run against.
#[async_trait]
pub trait Provisioner: Send + Sync + Debug {
    /// When set, borrow this database and manage only the run's temporary containers.
    fn existing_database(&self) -> Option<&ExistingDatabase> {
        None
    }

    /// Creates a database. Succeeds if it already exists.
    async fn create_database(&self, client: &CosmosClient, database: &str) -> SpecResult;

    /// Deletes a database and everything in it. Succeeds if it does not exist.
    async fn delete_database(&self, client: &CosmosClient, database: &str) -> SpecResult;

    /// Creates a container shaped by `profile`. Does not seed data.
    async fn create_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
        profile: &ContainerProfile,
    ) -> SpecResult;

    /// Deletes a container. Succeeds if it does not exist.
    async fn delete_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
    ) -> SpecResult;

    /// Lists the IDs of every database in the account.
    async fn list_databases(&self, client: &CosmosClient) -> SpecResult<Vec<String>>;
}

/// A [`Provisioner`] that uses the SDK's `control_plane` APIs.
#[derive(Debug, Default)]
pub struct ControlPlaneProvisioner;

#[async_trait]
impl Provisioner for ExistingDatabase {
    fn existing_database(&self) -> Option<&ExistingDatabase> {
        Some(self)
    }

    async fn create_database(&self, _: &CosmosClient, _: &str) -> SpecResult {
        Err("cannot create databases in existing database mode".into())
    }
    async fn delete_database(&self, _: &CosmosClient, _: &str) -> SpecResult {
        Err("cannot delete databases in existing database mode".into())
    }
    async fn list_databases(&self, _: &CosmosClient) -> SpecResult<Vec<String>> {
        Err("cannot sweep databases in existing database mode".into())
    }
    async fn create_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
        profile: &ContainerProfile,
    ) -> SpecResult {
        let ru = if profile.physical_partitions == 1 {
            400
        } else {
            u64::from(profile.physical_partitions) * RU_PER_PHYSICAL_PARTITION
        };
        let resource = serde_json::json!({"id":container,"partitionKey":{"paths":[profile.partition_key_path],"kind":"Hash","version":2}});
        self.create_or_update_container(
            database,
            container,
            &resource,
            Some(ResourceThroughput::Manual(ru)),
        )
        .await?;
        // ARM completion can precede name-based data authorization. Probe a
        // harness client before handing the container to the spec, never retry its action.
        if let Err(error) = wait_for_data_plane(client, database, container).await {
            if let Err(cleanup) =
                CosmosResourceManager::delete_container(self, database, container).await
            {
                tracing::error!(%cleanup, "container cleanup after failed readiness probe");
            }
            return Err(error);
        }
        Ok(())
    }
    async fn delete_container(
        &self,
        _: &CosmosClient,
        database: &str,
        container: &str,
    ) -> SpecResult {
        CosmosResourceManager::delete_container(self, database, container).await?;
        Ok(())
    }
}

pub(crate) async fn wait_for_data_plane(
    client: &CosmosClient,
    database: &str,
    container: &str,
) -> SpecResult {
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    tokio::time::timeout(Duration::from_secs(90), async {
        // Requests can reach different replicas. A single authorized read was
        // followed by 5302 on the next request during name-to-RID propagation.
        let mut consecutive = 0;
        loop {
            poll.tick().await;
            let result = async {
                let client = client
                    .database_client(database)
                    .container_client(container, None)
                    .await?;
                match client.read_item("readiness", "readiness", None).await {
                    Err(error)
                        if u16::from(error.status().status_code()) != 404
                            || error
                                .status()
                                .sub_status()
                                .is_some_and(|s| s.value() == 1013) =>
                    {
                        return Err(error)
                    }
                    _ => {}
                }
                let mut query = client
                    .query_items::<serde_json::Value>(
                        "SELECT * FROM c",
                        FeedScope::full_container(),
                        None,
                    )
                    .await?;
                while query.try_next().await?.is_some() {}
                let mut feed = client
                    .query_change_feed::<serde_json::Value>(
                        FeedScope::full_container(),
                        ChangeFeedStartFrom::Now,
                        None,
                    )
                    .await?;
                if let Some(page) = feed.next().await {
                    page?;
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    consecutive += 1;
                    if consecutive == 3 {
                        return Ok(());
                    }
                }
                Err(error)
                    if matches!(
                        (
                            u16::from(error.status().status_code()),
                            error.status().sub_status().map(|s| s.value())
                        ),
                        (403, Some(5302)) | (404, Some(1013))
                    ) =>
                {
                    consecutive = 0;
                    eprintln!(
                        "Waiting for ARM container {container} data-plane readiness: {}",
                        error.status()
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await
    .map_err(|_| format!("Timed out confirming data-plane readiness of {container}"))?
}

fn ignore_status(result: azure_data_cosmos::Result<()>, status: u16) -> SpecResult {
    match result {
        Err(e) if u16::from(e.status().status_code()) == status => Ok(()),
        other => Ok(other?),
    }
}

#[async_trait]
impl Provisioner for ControlPlaneProvisioner {
    async fn create_database(&self, client: &CosmosClient, database: &str) -> SpecResult {
        let result = Box::pin(client.create_database(database, None))
            .await
            .map(drop);
        ignore_status(result, 409)
    }

    async fn delete_database(&self, client: &CosmosClient, database: &str) -> SpecResult {
        let result = Box::pin(client.database_client(database).delete(None))
            .await
            .map(drop);
        ignore_status(result, 404)
    }

    async fn create_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
        profile: &ContainerProfile,
    ) -> SpecResult {
        let properties = ContainerProperties::new(
            container.to_owned(),
            profile.partition_key_path.to_owned().into(),
        );
        let options = (profile.physical_partitions > 1).then(|| {
            CreateContainerOptions::default().with_throughput(ThroughputProperties::manual(
                u64::from(profile.physical_partitions) * RU_PER_PHYSICAL_PARTITION,
            ))
        });
        let result = Box::pin(
            client
                .database_client(database)
                .create_container(properties, options),
        )
        .await
        .map(drop);
        ignore_status(result, 409)
    }

    async fn delete_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
    ) -> SpecResult {
        let client = Box::pin(
            client
                .database_client(database)
                .container_client(container, None),
        )
        .await;
        let result = match client {
            Ok(client) => Box::pin(client.delete(None)).await.map(drop),
            Err(e) => Err(e),
        };
        ignore_status(result, 404)
    }

    async fn list_databases(&self, client: &CosmosClient) -> SpecResult<Vec<String>> {
        let iterator =
            Box::pin(client.query_databases(Query::from("SELECT * FROM root"), None)).await?;
        let databases: Vec<DatabaseProperties> = Box::pin(iterator.try_collect()).await?;
        Ok(databases.into_iter().filter_map(|db| db.id).collect())
    }
}
