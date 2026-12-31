use crate::wire::invalid;
use bytes::{Buf, Bytes};
use kafka_protocol::{
    messages::fetch_response::AbortedTransaction,
    records::{Compression, RecordBatchDecoder},
};
use kestrel_core::{CoreError, CoreResult, KafkaRecord};
use std::collections::{HashMap, VecDeque};
use std::io::Read;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 100_000;

fn decompress(input: &mut Bytes, compression: Compression, limit: usize) -> anyhow::Result<Bytes> {
    let mut output = Vec::new();
    match compression {
        Compression::None => {
            anyhow::ensure!(input.len() <= limit);
            return Ok(input.clone());
        }
        Compression::Gzip => {
            flate2::read::GzDecoder::new(input.reader())
                .take(limit as u64 + 1)
                .read_to_end(&mut output)?;
        }
        Compression::Lz4 => {
            lz4::Decoder::new(input.reader())?
                .take(limit as u64 + 1)
                .read_to_end(&mut output)?;
        }
        Compression::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::new(input.reader())?;
            decoder.window_log_max(24)?;
            decoder.take(limit as u64 + 1).read_to_end(&mut output)?;
        }
        Compression::Snappy => {
            if input.starts_with(b"\x82SNAPPY\0") {
                anyhow::ensure!(input.len() >= 16);
                input.advance(16);
                while input.has_remaining() {
                    anyhow::ensure!(input.remaining() >= 4);
                    let len = input.get_u32() as usize;
                    anyhow::ensure!(len <= input.remaining());
                    snappy(&input.split_to(len), &mut output, limit)?;
                }
            } else {
                snappy(input, &mut output, limit)?;
            }
        }
    }
    anyhow::ensure!(output.len() <= limit);
    Ok(output.into())
}

fn snappy(input: &[u8], output: &mut Vec<u8>, limit: usize) -> anyhow::Result<()> {
    let len = snap::raw::decompress_len(input)?;
    anyhow::ensure!(len <= limit - output.len());
    output.extend(snap::raw::Decoder::new().decompress_vec(input)?);
    Ok(())
}

pub fn payload_size(record: &KafkaRecord) -> usize {
    let size = |value: &Option<Vec<u8>>| value.as_ref().map_or(0, Vec::len);
    size(&record.key)
        + size(&record.value)
        + record
            .headers
            .iter()
            .map(|(name, value)| name.len() + size(value))
            .sum::<usize>()
}

pub fn decode(
    mut bytes: Bytes,
    start: i64,
    end: i64,
    aborted: &[AbortedTransaction],
) -> CoreResult<(Vec<KafkaRecord>, i64)> {
    // Read-committed fetches carry aborted batches and a separate index. A producer
    // can start another transaction after its abort marker in the same response.
    let mut aborts = HashMap::<i64, VecDeque<i64>>::new();
    for transaction in aborted {
        aborts
            .entry(transaction.producer_id.0)
            .or_default()
            .push_back(transaction.first_offset);
    }
    for offsets in aborts.values_mut() {
        offsets.make_contiguous().sort_unstable();
    }
    let mut records = Vec::new();
    let mut remaining = MAX_BYTES;
    let mut count = 0;
    let mut next = start;
    while bytes.len() >= 12 {
        let length = i32::from_be_bytes(bytes[8..12].try_into().map_err(|_| invalid())?);
        if length < 49 {
            return Err(invalid());
        }
        let len = length as usize + 12;
        // Kafka can return a trailing partial batch when the fetch byte limit is reached.
        if len > bytes.len() {
            break;
        }
        let mut batch = bytes.split_to(len);
        if batch[16] != 2 {
            return Err(CoreError::Unsupported("Kafka requires record format v2"));
        }
        let batch_count =
            u32::from_be_bytes(batch[57..61].try_into().map_err(|_| invalid())?) as usize;
        count += batch_count;
        if count > MAX_RECORDS {
            return Err(CoreError::Provider(
                "Kafka record batch exceeds the record limit".into(),
            ));
        }
        let base = i64::from_be_bytes(batch[..8].try_into().map_err(|_| invalid())?);
        let delta = i32::from_be_bytes(batch[23..27].try_into().map_err(|_| invalid())?);
        if base < 0 || delta < 0 {
            return Err(invalid());
        }
        next = next.max(base.saturating_add(i64::from(delta)).saturating_add(1));
        let size = std::cell::Cell::new(0);
        let set = RecordBatchDecoder::decode_with_custom_compression(
            &mut batch,
            Some(|input: &mut Bytes, compression| {
                let decoded = decompress(input, compression, remaining)?;
                size.set(decoded.len());
                Ok(decoded)
            }),
        )
        .map_err(|_| CoreError::Provider("Invalid or oversized Kafka record batch".into()))?;
        remaining -= size.get();
        for record in set.records {
            let pending = aborts.entry(record.producer_id).or_default();
            let aborted = pending.front().is_some_and(|first| *first <= record.offset);
            if record.control {
                // Kafka control record keys contain a version and a type. Type 0 is ABORT.
                if aborted
                    && record
                        .key
                        .as_deref()
                        .is_some_and(|key| key.get(2..4) == Some(&[0, 0]))
                {
                    pending.pop_front();
                }
                continue;
            }
            if (record.transactional && aborted) || record.offset < start || record.offset >= end {
                continue;
            }
            records.push(KafkaRecord {
                offset: record.offset,
                timestamp_ms: record.timestamp,
                key: record.key.map(|b| b.to_vec()),
                value: record.value.map(|b| b.to_vec()),
                headers: record
                    .headers
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.map(|b| b.to_vec())))
                    .collect(),
            });
        }
    }
    Ok((records, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{BufMut, BytesMut};
    use kafka_protocol::records::{Record, RecordBatchEncoder, RecordEncodeOptions, TimestampType};
    use std::io::Write;

    fn batch(compression: Compression) -> Bytes {
        let record = Record {
            transactional: false,
            control: false,
            delete_horizon: false,
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            timestamp_type: TimestampType::Creation,
            offset: 9,
            sequence: -1,
            timestamp: 123,
            key: Some(Bytes::from_static(b"key")),
            value: None,
            headers: Default::default(),
        };
        let other = Record {
            offset: 15,
            value: Some(Bytes::from_static(b"\xff")),
            ..record.clone()
        };
        let mut bytes = BytesMut::new();
        RecordBatchEncoder::encode_with_custom_compression(
            &mut bytes,
            [&record, &other],
            &RecordEncodeOptions {
                version: 2,
                compression,
            },
            Some(|raw: &mut BytesMut, out: &mut BytesMut, compression| {
                let encoded = match compression {
                    Compression::Gzip => {
                        let mut writer = flate2::write::GzEncoder::new(
                            Vec::new(),
                            flate2::Compression::default(),
                        );
                        writer.write_all(raw)?;
                        writer.finish()?
                    }
                    Compression::Zstd => zstd::stream::encode_all(&raw[..], 0)?,
                    Compression::Lz4 => {
                        let mut writer = lz4::EncoderBuilder::new().build(Vec::new())?;
                        writer.write_all(raw)?;
                        writer.finish().0
                    }
                    Compression::Snappy => snap::raw::Encoder::new().compress_vec(raw)?,
                    Compression::None => raw.to_vec(),
                };
                out.put_slice(&encoded);
                Ok(())
            }),
        )
        .unwrap();
        bytes.freeze()
    }

    #[test]
    fn decodes_compressed_sparse_batches_and_tombstones() {
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Snappy,
            Compression::Zstd,
            Compression::Lz4,
        ] {
            let bytes = batch(compression);
            let (records, next) = decode(bytes.clone(), 9, 16, &[]).unwrap();
            assert_eq!(next, 16);
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].value, None);
            assert_eq!(records[1].value, Some(vec![255]));
            let (records, _) = decode(bytes, 10, 16, &[]).unwrap();
            assert_eq!(records.len(), 1);
        }
    }

    #[test]
    fn skips_aborted_payloads_but_keeps_the_next_committed_transaction() {
        let mut bytes = BytesMut::new();
        let options = RecordEncodeOptions {
            version: 2,
            compression: Compression::None,
        };
        for offset in 0..4 {
            let control = offset % 2 == 1;
            let record = Record {
                transactional: true,
                control,
                delete_horizon: false,
                partition_leader_epoch: 0,
                producer_id: 7,
                producer_epoch: 0,
                timestamp_type: TimestampType::Creation,
                offset,
                sequence: offset as i32,
                timestamp: 123,
                key: control.then(|| Bytes::from(vec![0, 0, 0, (offset == 3) as u8])),
                value: Some(Bytes::from_static(b"event")),
                headers: Default::default(),
            };
            RecordBatchEncoder::encode(&mut bytes, [&record], &options).unwrap();
        }
        let aborted = AbortedTransaction::default()
            .with_producer_id(7.into())
            .with_first_offset(0);
        let (records, next) = decode(bytes.freeze(), 0, 4, &[aborted]).unwrap();
        assert_eq!(next, 4);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].offset, 2);
    }

    #[test]
    fn rejects_oversize_expansion_and_corruption() {
        let mut bytes = Bytes::from(zstd::stream::encode_all(&[0; 1024][..], 0).unwrap());
        assert!(decompress(&mut bytes, Compression::Zstd, 100).is_err());
        let mut bytes = batch(Compression::None).to_vec();
        bytes[61] ^= 1;
        assert!(decode(bytes.into(), 0, 100, &[]).is_err());
    }
}
