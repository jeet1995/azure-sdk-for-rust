// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::DriverProcessorRuntime;
use futures::{future::BoxFuture, pin_mut, FutureExt, Stream, StreamExt};
use std::{panic::AssertUnwindSafe, sync::Arc};

/// An observation about a processing lease, delivered to the optional
/// [alert handler](crate::change_feed::ChangeFeedProcessorBuilder::with_alert_handler).
///
/// Alerts describe failed renewals, failed checkpoints, confirmed releases,
/// or a risk of skipping changes when starting from `Now` again. Delivery
/// is best effort. Do not use alerts to coordinate processing.
#[derive(SafeDebug)]
pub struct ChangeFeedProcessorAlert {
    account_id: String,
    database_name: Option<String>,
    container_name: String,
    workload_name: String,
    worker_name: String,
    lease_token: String,
    details: String,
}

impl ChangeFeedProcessorAlert {
    /// Returns the account ID of the monitored container.
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// Returns the monitored database's name, or `None` if the name is unavailable.
    pub fn database_name(&self) -> Option<&str> {
        self.database_name.as_deref()
    }

    /// Returns the name of the monitored container, not the lease container.
    pub fn container_name(&self) -> &str {
        &self.container_name
    }

    /// Returns the workload name configured for the processor.
    pub fn workload_name(&self) -> &str {
        &self.workload_name
    }

    /// Returns the name of the worker that observed the event.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Returns the logical processing lease identifier, not a continuation token.
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Returns diagnostic JSON describing the event and when it occurred in UTC.
    ///
    /// The contents have no stable schema or version and can change between releases.
    pub fn details(&self) -> &str {
        &self.details
    }
}

pub(super) type AlertHandler =
    Arc<dyn Fn(ChangeFeedProcessorAlert) -> BoxFuture<'static, ()> + Send + Sync>;

pub(super) struct AlertSubscription {
    pub handler: AlertHandler,
    pub database_name: Option<String>,
    pub container_name: String,
    pub workload_name: String,
    pub worker_name: String,
}

impl AlertSubscription {
    pub async fn deliver(
        &self,
        runtime: &DriverProcessorRuntime,
        account_id: String,
        alerts: impl Stream<Item = (String, String)>,
    ) {
        pin_mut!(alerts);
        let cancelled = runtime.cancelled().fuse();
        pin_mut!(cancelled);
        loop {
            let next = futures::select_biased! {
                () = cancelled => return,
                next = alerts.next().fuse() => next,
            };
            let Some((lease_token, details)) = next else {
                return;
            };
            let alert = ChangeFeedProcessorAlert {
                account_id: account_id.clone(),
                database_name: self.database_name.clone(),
                container_name: self.container_name.clone(),
                workload_name: self.workload_name.clone(),
                worker_name: self.worker_name.clone(),
                lease_token,
                details,
            };
            // Construct the customer future inside the unwind boundary, not before it.
            let callback = AssertUnwindSafe(async { (self.handler)(alert).await })
                .catch_unwind()
                .fuse();
            pin_mut!(callback);
            futures::select_biased! {
                () = cancelled => return,
                result = callback => {
                    if result.is_err() {
                        tracing::error!(target: "azure_data_cosmos::change_feed",
                            event = "cfp.alert_handler_panic", "change feed alert handler panicked");
                    }
                }
            }
        }
    }
}
