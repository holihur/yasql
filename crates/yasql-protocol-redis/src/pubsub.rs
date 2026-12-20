//! In-process Redis Pub/Sub hub shared by all Redis connections in a server.
use std::collections::HashMap;
use std::io::Write;
use std::net::TcpStream;
use std::sync::{Arc, Mutex, OnceLock};

use yasql_ir::RespValue;
use crate::commands::glob_match;
use crate::resp::encode_reply_proto;

#[derive(Clone)]
struct Sub {
    conn: u64,
    writer: Arc<Mutex<TcpStream>>,
    proto: u8,
}

impl std::fmt::Debug for Sub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sub").field("conn", &self.conn).field("proto", &self.proto).finish()
    }
}

#[derive(Debug, Default)]
struct Hub {
    channels: HashMap<Vec<u8>, Vec<Sub>>,
    patterns: HashMap<Vec<u8>, Vec<Sub>>,
    shards: HashMap<Vec<u8>, Vec<Sub>>,
}

#[derive(Debug, Default)]
pub struct PubSubHub {
    inner: Mutex<Hub>,
}

static GLOBAL: OnceLock<Arc<PubSubHub>> = OnceLock::new();

pub fn global() -> Arc<PubSubHub> {
    GLOBAL.get_or_init(|| Arc::new(PubSubHub::default())).clone()
}

fn frame(proto: u8, items: Vec<RespValue>) -> RespValue {
    if proto >= 3 { RespValue::Push(items) } else { RespValue::Array(Some(items)) }
}

fn write_frame(writer: &Arc<Mutex<TcpStream>>, reply: &RespValue, proto: u8) {
    let mut out = Vec::with_capacity(64);
    encode_reply_proto(reply, proto, &mut out);
    if let Ok(mut w) = writer.lock() {
        let _ = w.write_all(&out);
        let _ = w.flush();
    }
}

fn count_conn(inner: &Hub, conn: u64) -> i64 {
    let c = inner.channels.values().filter(|v| v.iter().any(|s| s.conn == conn)).count()
        + inner.patterns.values().filter(|v| v.iter().any(|s| s.conn == conn)).count()
        + inner.shards.values().filter(|v| v.iter().any(|s| s.conn == conn)).count();
    c as i64
}
fn count_conn_kind(inner: &Hub, conn: u64, shard: bool) -> i64 {
    if shard {
        inner.shards.values().filter(|v| v.iter().any(|s| s.conn == conn)).count() as i64
    } else {
        (inner.channels.values().filter(|v| v.iter().any(|s| s.conn == conn)).count()
            + inner.patterns.values().filter(|v| v.iter().any(|s| s.conn == conn)).count()) as i64
    }
}

pub enum SubKind { Channel, Pattern, Shard }

impl PubSubHub {
    pub fn subscribe(&self, conn: u64, kind: SubKind, names: &[Vec<u8>], writer: &Arc<Mutex<TcpStream>>, proto: u8) -> Vec<RespValue> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_shard = matches!(kind, SubKind::Shard);
        let mut out = Vec::new();
        for name in names {
            let list = match kind {
                SubKind::Channel => inner.channels.entry(name.clone()).or_default(),
                SubKind::Pattern => inner.patterns.entry(name.clone()).or_default(),
                SubKind::Shard => inner.shards.entry(name.clone()).or_default(),
            };
            if !list.iter().any(|s| s.conn == conn) {
                list.push(Sub { conn, writer: writer.clone(), proto });
            }
            let total = count_conn_kind(&inner, conn, is_shard);
            let label = match kind { SubKind::Channel => "subscribe", SubKind::Pattern => "psubscribe", SubKind::Shard => "ssubscribe" };
            out.push(frame(proto, vec![
                RespValue::Bulk(Some(label.as_bytes().to_vec())),
                RespValue::Bulk(Some(name.clone())),
                RespValue::Integer(total),
            ]));
        }
        out
    }

    pub fn unsubscribe(&self, conn: u64, kind: SubKind, names: &[Vec<u8>], writer: &Arc<Mutex<TcpStream>>, proto: u8) -> Vec<RespValue> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_shard = matches!(kind, SubKind::Shard);
        let label = match kind { SubKind::Channel => "unsubscribe", SubKind::Pattern => "punsubscribe", SubKind::Shard => "sunsubscribe" };
        let mut out = Vec::new();
        let target_names: Vec<Vec<u8>> = if names.is_empty() {
            let map = match kind {
                SubKind::Channel => &inner.channels,
                SubKind::Pattern => &inner.patterns,
                SubKind::Shard => &inner.shards,
            };
            let mut keys: Vec<Vec<u8>> = map.iter().filter(|(_, v)| v.iter().any(|s| s.conn == conn)).map(|(k, _)| k.clone()).collect();
            keys.sort();
            if keys.is_empty() {
                let total = count_conn_kind(&inner, conn, is_shard);
                out.push(frame(proto, vec![
                    RespValue::Bulk(Some(label.as_bytes().to_vec())),
                    RespValue::Bulk(None),
                    RespValue::Integer(total),
                ]));
                return out;
            }
            keys
        } else {
            names.to_vec()
        };
        for name in target_names {
            {
                let map = match kind {
                    SubKind::Channel => &mut inner.channels,
                    SubKind::Pattern => &mut inner.patterns,
                    SubKind::Shard => &mut inner.shards,
                };
                if let Some(list) = map.get_mut(&name) { list.retain(|s| s.conn != conn); }
                map.retain(|_, v| !v.is_empty());
            }
            let total = count_conn_kind(&inner, conn, is_shard);
            out.push(frame(proto, vec![
                RespValue::Bulk(Some(label.as_bytes().to_vec())),
                RespValue::Bulk(Some(name)),
                RespValue::Integer(total),
            ]));
        }
        let _ = writer;
        out
    }

    pub fn publish(&self, channel: &[u8], message: &[u8], shard: bool) -> i64 {
        let targets: Vec<(Sub, bool)> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            if shard {
                if let Some(list) = inner.shards.get(channel) {
                    for s in list { out.push((s.clone(), false)); }
                }
            } else {
                if let Some(list) = inner.channels.get(channel) {
                    for s in list { out.push((s.clone(), false)); }
                }
                for (pat, list) in &inner.patterns {
                    if glob_match(pat, channel) {
                        for s in list { out.push((s.clone(), true)); }
                    }
                }
            }
            out
        };
        let mut delivered = 0i64;
        for (sub, patterned) in targets {
            let items = if shard {
                vec![
                    RespValue::Bulk(Some(b"smessage".to_vec())),
                    RespValue::Bulk(Some(channel.to_vec())),
                    RespValue::Bulk(Some(message.to_vec())),
                ]
            } else if patterned {
                // Need the matching pattern; find it again for reply.
                let pat = {
                    let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.patterns.iter().find(|(p, v)| glob_match(p, channel) && v.iter().any(|s| s.conn == sub.conn))
                        .map(|(p, _)| p.clone()).unwrap_or_default()
                };
                vec![
                    RespValue::Bulk(Some(b"pmessage".to_vec())),
                    RespValue::Bulk(Some(pat)),
                    RespValue::Bulk(Some(channel.to_vec())),
                    RespValue::Bulk(Some(message.to_vec())),
                ]
            } else {
                vec![
                    RespValue::Bulk(Some(b"message".to_vec())),
                    RespValue::Bulk(Some(channel.to_vec())),
                    RespValue::Bulk(Some(message.to_vec())),
                ]
            };
            write_frame(&sub.writer, &frame(sub.proto, items), sub.proto);
            delivered += 1;
        }
        delivered
    }

    pub fn subscription_count(&self, conn: u64) -> i64 {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        count_conn(&inner, conn)
    }

    pub fn remove_conn(&self, conn: u64) {
        fn purge(map: &mut HashMap<Vec<u8>, Vec<Sub>>, conn: u64) {
            for list in map.values_mut() { list.retain(|s| s.conn != conn); }
            map.retain(|_, v| !v.is_empty());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        purge(&mut inner.channels, conn);
        purge(&mut inner.patterns, conn);
        purge(&mut inner.shards, conn);
    }

    pub fn channels(&self, pattern: Option<&[u8]>, shard: bool, with_counts: bool) -> RespValue {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let map = if shard { &inner.shards } else { &inner.channels };
        let mut keys: Vec<&Vec<u8>> = map.iter().filter(|(k, v)| !v.is_empty() && pattern.is_none_or(|p| glob_match(p, k))).map(|(k, _)| k).collect();
        keys.sort();
        if with_counts {
            let mut out = Vec::new();
            for k in keys {
                out.push(RespValue::Bulk(Some(k.clone())));
                out.push(RespValue::Integer(map.get(k).map(|v| v.len() as i64).unwrap_or(0)));
            }
            RespValue::Array(Some(out))
        } else {
            RespValue::Array(Some(keys.into_iter().map(|k| RespValue::Bulk(Some(k.clone()))).collect()))
        }
    }

    pub fn numpat(&self) -> i64 {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.patterns.values().filter(|v| !v.is_empty()).count() as i64
    }

    pub fn numsub(&self, channels: &[Vec<u8>], shard: bool) -> RespValue {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let map = if shard { &inner.shards } else { &inner.channels };
        let mut out = Vec::new();
        for c in channels {
            out.push(RespValue::Bulk(Some(c.clone())));
            out.push(RespValue::Integer(map.get(c).map(|v| v.len() as i64).unwrap_or(0)));
        }
        RespValue::Array(Some(out))
    }
}

pub struct PubSubGuard { conn: u64 }
impl PubSubGuard {
    pub fn new(conn: u64) -> PubSubGuard { PubSubGuard { conn } }
}
impl Drop for PubSubGuard {
    fn drop(&mut self) { global().remove_conn(self.conn); }
}
