// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::{
    change_feed::processor::{
        config::{LeaseActivity, StatusRegistry},
        lease_store::CancellationSignal,
    },
    diagnostics::DiagnosticsContext,
};
use async_lock::SemaphoreGuardArc;
use bytes::Bytes;
use futures::channel::oneshot;
use std::sync::{Arc, Mutex, Weak};
use time::OffsetDateTime;

/// A nonempty change feed page for an SDK adapter to deliver as one batch.
#[derive(azure_core::fmt::SafeDebug)]
pub struct ReadyBatch {
    /// Canonical identifier of the processing lease.
    pub lease_token: String,
    /// Raw JSON changes in feed order.
    pub items: Vec<Bytes>,
    /// Diagnostics for the source read.
    pub diagnostics: Arc<DiagnosticsContext>,
    /// Resolves this delivery once, for its original ownership period.
    pub ack_handle: BatchAckHandle,
}

pub(super) type Acknowledgement = (OffsetDateTime, oneshot::Sender<()>);

/// Holds polling capacity until the SDK resolves or drops a batch.
#[derive(azure_core::fmt::SafeDebug)]
pub struct BatchAckHandle {
    reply: oneshot::Sender<Acknowledgement>,
    _permit: SemaphoreGuardArc,
}

impl BatchAckHandle {
    pub(super) fn new(permit: SemaphoreGuardArc, reply: oneshot::Sender<Acknowledgement>) -> Self {
        Self {
            reply,
            _permit: permit,
        }
    }

    /// Acknowledges successful handling and waits for any required checkpoint attempt.
    ///
    /// Completion doesn't guarantee that the checkpoint committed. A late
    /// acknowledgement has no effect on a later ownership period.
    pub async fn ack(self) {
        let processed_at = OffsetDateTime::now_utc();
        let (done, completed) = oneshot::channel();
        if self.reply.send((processed_at, done)).is_ok() {
            let _ = completed.await;
        }
    }

    /// Abandons the batch without advancing progress, just like dropping the handle.
    pub fn abandon(self) {
        drop(self);
    }
}

// The partition task owns an undelivered batch. A queued notification must
// not keep its items or permit alive after the ownership period ends.
pub(super) struct PendingBatch {
    batch: Weak<Mutex<Option<ReadyBatch>>>,
    cancelled: CancellationSignal,
    status: StatusRegistry,
}

impl PendingBatch {
    pub(super) fn new(
        batch: &Arc<Mutex<Option<ReadyBatch>>>,
        cancelled: CancellationSignal,
        status: StatusRegistry,
    ) -> Self {
        status.increment_buffered_batches();
        Self {
            batch: Arc::downgrade(batch),
            cancelled,
            status,
        }
    }

    pub(super) fn take(self) -> Option<ReadyBatch> {
        let slot = self.batch.upgrade()?;
        let batch = slot.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        if self.cancelled.is_cancelled() {
            return None;
        }
        self.status
            .set_lease_activity(&batch.lease_token, LeaseActivity::WaitingOnHostCallback);
        Some(batch)
    }
}

impl Drop for PendingBatch {
    fn drop(&mut self) {
        self.status.decrement_buffered_batches();
    }
}
