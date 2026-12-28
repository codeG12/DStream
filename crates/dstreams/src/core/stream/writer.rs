use serde_json::Value;

use crate::core::errors::Result;
use crate::core::stream::message::StreamEnvelope;
use crate::core::stream::nats::NatsClient;

/// Default maximum number of records per NATS envelope batch.
pub const DEFAULT_BATCH_SIZE: usize = 500;

/// Split a slice of records into non-empty chunks of at most `batch_size`.
pub fn chunk_records(records: &[Value], batch_size: usize) -> Vec<&[Value]> {
    let size = batch_size.max(1);
    records.chunks(size).collect()
}

/// Tap-side publisher that writes data batches to NATS.
pub struct StreamWriter {
    nats: NatsClient,
}

impl StreamWriter {
    pub fn new(nats: NatsClient) -> Self {
        Self { nats }
    }

    /// Publish a data batch for a given stream + table.
    ///
    /// Builds a [`StreamEnvelope`], serializes it, and publishes to
    /// `ETL.data.<stream_id>.<table_name>`.
    pub async fn write(
        &self,
        stream_id: i32,
        table_name: &str,
        source: &str,
        data: Vec<Value>,
        state: Value,
    ) -> Result<()> {
        let subject = StreamEnvelope::subject(stream_id, table_name);

        let envelope = StreamEnvelope::new(source.to_string(), table_name.to_string(), data, state);

        let payload = envelope.to_bytes()?;
        let payload_len = payload.len();

        self.nats.publish(&subject, payload).await?;

        tracing::info!(
            subject = %subject,
            message_id = %envelope.id,
            records = envelope.data.len(),
            bytes = payload_len,
            "Published stream envelope"
        );

        Ok(())
    }

    /// Publish records across multiple NATS envelopes so individual payloads
    /// stay under NATS size limits.
    ///
    /// The bookmark `state` is attached only to the final batch so consumers
    /// advance state only after receiving every preceding batch.
    pub async fn write_batched(
        &self,
        stream_id: i32,
        table_name: &str,
        source: &str,
        records: &[Value],
        batch_size: usize,
        final_state: Value,
    ) -> Result<usize> {
        let chunks = chunk_records(records, batch_size);
        let total = chunks.len();

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let state = if idx + 1 == total {
                final_state.clone()
            } else {
                Value::Object(serde_json::Map::new())
            };

            self.write(stream_id, table_name, source, chunk.to_vec(), state)
                .await?;
        }

        Ok(total)
    }

    /// Flush any buffered publishes to the NATS server.
    pub async fn flush(&self) -> Result<()> {
        self.nats.flush().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chunk_records_splits_evenly_and_handles_remainder() {
        let records = vec![json!({"id": 1}), json!({"id": 2}), json!({"id": 3})];
        let chunks = chunk_records(&records, 2);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 2);
        assert_eq!(chunks[1].len(), 1);
    }

    #[test]
    fn chunk_records_handles_empty_and_zero_batch_size() {
        let empty: Vec<Value> = vec![];
        assert!(chunk_records(&empty, 10).is_empty());

        let records = vec![json!({"id": 1}), json!({"id": 2})];
        let chunks = chunk_records(&records, 0);
        assert_eq!(chunks.len(), 2);
    }
}
