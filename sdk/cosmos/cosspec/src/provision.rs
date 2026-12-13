// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Creating and deleting databases and containers for specs.
//!
//! [`ControlPlaneProvisioner`] uses the SDK's `control_plane` APIs and therefore
//! needs key-based auth. Entra ID-only accounts need a provisioner backed by Azure
//! Resource Manager; that is a planned addition behind the same trait.
//!
//! Every method takes the harness client to provision through, so the requests
//! are recorded with the spec that caused them. Provisioners that don't use the
//! data plane may ignore it.

use crate::{profiles::ContainerProfile, SpecResult};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use azure_data_cosmos::{
    models::{ContainerProperties, DatabaseProperties, ThroughputProperties},
    options::{
        CreateContainerOptions, ExcludedRegions, OperationOptionsBuilder, QueryOptions, Region,
    },
    ContainerClient, CosmosClient, CosmosStatus, FeedScope, Query,
};
use azure_data_cosmos_driver::error::status_codes::substatus;
use futures::{StreamExt, TryStreamExt};
use std::{fmt::Debug, time::Duration};

/// The RU/s per physical partition a provisioner requests to get more than one
/// physical partition from the service.
pub const RU_PER_PHYSICAL_PARTITION: u64 = 10_000;

/// Creates and deletes the resources specs run against.
#[async_trait]
pub trait Provisioner: Send + Sync + Debug {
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

    /// Whether newly created containers on this account require a multi-region
    /// metadata and data-plane readiness barrier before use.
    fn needs_container_readiness_barrier(&self) -> bool {
        false
    }

    /// Waits until `container` in `database` is visible in metadata and ready
    /// to serve data-plane queries in every readable region of the account.
    ///
    /// Defaults to a no-op for single-region and in-memory provisioners.
    async fn wait_for_container_ready(
        &self,
        _client: &CosmosClient,
        _database: &str,
        _container: &str,
    ) -> SpecResult {
        Ok(())
    }
}

/// A [`Provisioner`] that uses the SDK's `control_plane` APIs.
#[derive(Debug, Default)]
pub struct ControlPlaneProvisioner {
    readiness_regions: Vec<Region>,
}

impl ControlPlaneProvisioner {
    /// Creates a provisioner that waits for container metadata and data-plane
    /// readiness across every region in `regions` whenever there are multiple
    /// regions. Single-region accounts incur zero barrier overhead.
    pub fn with_readiness_regions(regions: Vec<Region>) -> Self {
        Self {
            readiness_regions: regions,
        }
    }
}

fn ignore_status(result: azure_data_cosmos::Result<()>, status: u16) -> SpecResult {
    match result {
        Err(e) if u16::from(e.status().status_code()) == status => Ok(()),
        other => Ok(other?),
    }
}

fn is_transient_metadata_not_ready(status: &CosmosStatus) -> bool {
    status.status_code() == StatusCode::NotFound
        && matches!(
            status.sub_status(),
            None | Some(
                substatus::COLLECTION_CREATE_IN_PROGRESS | substatus::OWNER_RESOURCE_NOT_FOUND
            )
        )
        || (status.status_code() == StatusCode::NotFound
            && status.sub_status().map(|s| s.value()) == Some(0))
}

fn is_retryable_data_plane_readiness_failure(status: &CosmosStatus, message: &str) -> bool {
    match status.status_code() {
        StatusCode::Unauthorized => message.contains("MAC signature"),
        StatusCode::RequestTimeout
        | StatusCode::TooManyRequests
        | StatusCode::InternalServerError
        | StatusCode::ServiceUnavailable
        | StatusCode::Gone => true,
        StatusCode::NotFound => matches!(
            status.sub_status().map(|s| s.value()),
            None | Some(0 | 1003 | 1013 | 1024)
        ),
        StatusCode::BadRequest => {
            status.sub_status().map(|s| s.value()) == Some(13002)
                || message.contains("collection rid")
                || message.contains("collection resource id")
        }
        _ => false,
    }
}

async fn wait_for_container_metadata_ready(
    client: &CosmosClient,
    database: &str,
    container: &str,
) -> SpecResult<ContainerClient> {
    const MAX_ATTEMPTS: u32 = 120;
    const POLL_INTERVAL: Duration = Duration::from_millis(500);

    let db_client = client.database_client(database);
    for attempt in 0..MAX_ATTEMPTS {
        let probe: azure_data_cosmos::Result<ContainerClient> = async {
            let container_client = Box::pin(db_client.container_client(container, None)).await?;
            Box::pin(container_client.read(None)).await?;
            Ok(container_client)
        }
        .await;

        let last_err = match probe {
            Ok(container_client) => return Ok(container_client),
            Err(err) if is_transient_metadata_not_ready(&err.status()) => err,
            Err(err) => return Err(err.into()),
        };

        if attempt + 1 == MAX_ATTEMPTS {
            return Err(format!(
                "container '{container}' metadata did not become ready after {MAX_ATTEMPTS} polls (last error: {last_err})"
            )
            .into());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    unreachable!("loop above always returns on the final iteration")
}

async fn probe_container_data_plane(
    container: &ContainerClient,
    options: QueryOptions,
) -> azure_data_cosmos::Result<()> {
    let mut pages = Box::pin(container.query_items::<serde_json::Value>(
        Query::from("SELECT TOP 1 c.id FROM c"),
        FeedScope::full_container(),
        Some(options),
    ))
    .await?
    .into_pages();
    if let Some(page) = pages.next().await {
        page?;
    }
    Ok(())
}

async fn wait_for_container_data_plane_ready_in_regions(
    container: &ContainerClient,
    regions: &[Region],
) -> SpecResult {
    const READINESS_TIMEOUT: Duration = Duration::from_secs(120);
    const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
    const MAX_BACKOFF: Duration = Duration::from_secs(5);
    const REQUIRED_CONSECUTIVE_SUCCESSES: u32 = 2;

    for target_region in regions {
        let deadline = tokio::time::Instant::now() + READINESS_TIMEOUT;
        let excluded_regions = regions
            .iter()
            .filter(|region| *region != target_region)
            .cloned()
            .collect::<ExcludedRegions>();
        let operation = OperationOptionsBuilder::new()
            .with_excluded_regions(excluded_regions)
            .build();
        let options = QueryOptions::default().with_operation_options(operation);
        let mut backoff = Duration::from_millis(100);
        let mut consecutive_successes = 0_u32;

        loop {
            let attempt_deadline = deadline.min(tokio::time::Instant::now() + ATTEMPT_TIMEOUT);
            match tokio::time::timeout_at(
                attempt_deadline,
                probe_container_data_plane(container, options.clone()),
            )
            .await
            {
                Ok(Ok(())) => {
                    consecutive_successes += 1;
                    if consecutive_successes >= REQUIRED_CONSECUTIVE_SUCCESSES {
                        break;
                    }
                    backoff = Duration::from_millis(100);
                }
                Ok(Err(error))
                    if is_retryable_data_plane_readiness_failure(
                        &error.status(),
                        &error.to_string(),
                    ) && tokio::time::Instant::now() < deadline =>
                {
                    consecutive_successes = 0;
                    tracing::debug!(
                        region = target_region.as_str(),
                        %error,
                        ?backoff,
                        "container data-plane readiness probe failed; retrying"
                    );
                }
                Ok(Err(error)) => {
                    return Err(format!(
                        "container data-plane readiness probe for region '{}' failed: {error}",
                        target_region.as_str()
                    )
                    .into());
                }
                Err(_) if tokio::time::Instant::now() < deadline => {
                    consecutive_successes = 0;
                    tracing::debug!(
                        region = target_region.as_str(),
                        ?backoff,
                        "container data-plane readiness probe timed out; retrying"
                    );
                }
                Err(_) => {
                    return Err(format!(
                        "container data-plane readiness probe for region '{}' exceeded {READINESS_TIMEOUT:?}",
                        target_region.as_str()
                    )
                    .into());
                }
            }

            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + backoff)).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
    Ok(())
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
        ignore_status(result, 409)?;
        self.wait_for_container_ready(client, database, container)
            .await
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

    fn needs_container_readiness_barrier(&self) -> bool {
        self.readiness_regions.len() > 1
    }

    async fn wait_for_container_ready(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
    ) -> SpecResult {
        if !self.needs_container_readiness_barrier() {
            return Ok(());
        }
        let container_client =
            wait_for_container_metadata_ready(client, database, container).await?;
        wait_for_container_data_plane_ready_in_regions(&container_client, &self.readiness_regions)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_retryable_data_plane_readiness_failure, is_transient_metadata_not_ready,
        ControlPlaneProvisioner, Provisioner,
    };
    use azure_core::http::StatusCode;
    use azure_data_cosmos::{options::Region, CosmosStatus};
    use azure_data_cosmos_driver::error::status_codes::substatus;

    #[test]
    fn readiness_barrier_only_enabled_for_multi_region_provisioners() {
        assert!(!ControlPlaneProvisioner::default().needs_container_readiness_barrier());
        assert!(
            !ControlPlaneProvisioner::with_readiness_regions(vec![Region::EAST_US])
                .needs_container_readiness_barrier()
        );
        assert!(ControlPlaneProvisioner::with_readiness_regions(vec![
            Region::CENTRAL_US,
            Region::EAST_US_2,
        ])
        .needs_container_readiness_barrier());
    }

    #[test]
    fn readiness_error_classification_covers_propagation_sub_statuses() {
        let creating = CosmosStatus::new(StatusCode::NotFound)
            .with_sub_status(substatus::COLLECTION_CREATE_IN_PROGRESS.value());
        let owner_missing = CosmosStatus::new(StatusCode::NotFound)
            .with_sub_status(substatus::OWNER_RESOURCE_NOT_FOUND.value());
        let bad_req = CosmosStatus::new(StatusCode::BadRequest);

        assert!(is_transient_metadata_not_ready(&creating));
        assert!(is_transient_metadata_not_ready(&owner_missing));
        assert!(!is_transient_metadata_not_ready(&bad_req));

        assert!(is_retryable_data_plane_readiness_failure(&creating, ""));
        assert!(is_retryable_data_plane_readiness_failure(
            &owner_missing,
            ""
        ));
        assert!(is_retryable_data_plane_readiness_failure(
            &CosmosStatus::new(StatusCode::Unauthorized),
            "The MAC signature found in the HTTP request is not the same"
        ));
        assert!(!is_retryable_data_plane_readiness_failure(
            &CosmosStatus::new(StatusCode::Unauthorized),
            "forbidden"
        ));
    }
}
