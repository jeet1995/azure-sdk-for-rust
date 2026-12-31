// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.
#[cfg(all(
    feature = "unstable_change_feed_processor",
    test_category = "split",
    test_category = "live"
))]
mod cosmos_change_feed_processor_split;
mod cosmos_change_feed_split;
mod cosmos_partition_merge;
mod cosmos_query_distinct_split;
mod cosmos_query_order_by_split;
mod cosmos_query_skip_take_split;
mod cosmos_query_split;
mod cosmos_session_split;

#[path = "../framework/mod.rs"]
mod framework;
