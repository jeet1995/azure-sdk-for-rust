// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Thin [`ChangeFeedSource`] wrapper forwarding source change-feed completions
//! to any [`DiagnosticsHandler`](crate::diagnostics::DiagnosticsHandler)
//! registered on the monitored container's [`CosmosClient`](crate::CosmosClient).

use crate::{
    clients::ContainerClient,
    diagnostics::{CosmosOperationContext, DiagnosticsHandlerChain},
};
use async_trait::async_trait;
use azure_data_cosmos_driver::{
    change_feed::processor::{ChangeFeedPage, ChangeFeedProcessorMode, ChangeFeedSource},
    models::{ChangeFeedStartFrom, ContainerReference, FeedRange, MaxItemCountHint},
    CosmosDriver,
};
use std::sync::Arc;

/// Wraps a [`CosmosDriver`] to dispatch finalized per-poll diagnostics to the
/// monitored container's registered [`DiagnosticsHandlerChain`].
///
/// Zero overhead when no diagnostics handler is registered.
pub(crate) struct ObservingChangeFeedSource {
    driver: Arc<CosmosDriver>,
    handlers: DiagnosticsHandlerChain,
    op_context: CosmosOperationContext,
}

impl ObservingChangeFeedSource {
    /// Creates an observing source wrapper for `monitored_container`.
    pub(crate) fn new(
        monitored_container: &ContainerClient,
        operation_name: &'static str,
    ) -> Arc<dyn ChangeFeedSource> {
        let client_ctx = monitored_container.client_context();
        if client_ctx.diagnostics_handlers.is_empty() {
            return Arc::clone(&client_ctx.driver) as _;
        }

        Arc::new(Self {
            driver: Arc::clone(&client_ctx.driver),
            handlers: client_ctx.diagnostics_handlers.clone(),
            op_context: monitored_container.change_feed_operation_context(operation_name),
        })
    }
}

#[async_trait]
impl ChangeFeedSource for ObservingChangeFeedSource {
    async fn poll_range(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        mode: ChangeFeedProcessorMode,
        start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::Result<ChangeFeedPage> {
        let result = self
            .driver
            .poll_range(
                container,
                feed_range,
                mode,
                start_from,
                continuation,
                max_item_count,
            )
            .await;

        match &result {
            Ok(page) => {
                crate::feed::dispatch_page_diagnostics(
                    &self.handlers,
                    &self.op_context,
                    page.diagnostics.as_ref(),
                    Some(page.items.len() as u64),
                );
            }
            Err(err) => {
                if let Some(diagnostics) = err.diagnostics() {
                    crate::feed::dispatch_page_diagnostics(
                        &self.handlers,
                        &self.op_context,
                        diagnostics.as_ref(),
                        None,
                    );
                }
            }
        }

        result
    }

    async fn resolve_overlapping_online_ranges(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        force_refresh: bool,
    ) -> crate::Result<Vec<FeedRange>> {
        self.driver
            .resolve_overlapping_online_ranges(container, feed_range, force_refresh)
            .await
    }

    fn scope_continuation_for_child(
        &self,
        parent_continuation: Option<&str>,
        child_range: &FeedRange,
    ) -> Option<String> {
        self.driver
            .scope_continuation_for_child(parent_continuation, child_range)
    }
}
