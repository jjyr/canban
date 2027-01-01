//! Deterministic, per-world wire payload telemetry collector for Multi-Machine & WebUI/Mobile DST.
//!
//! Zero process-global mutable statics: each [`crate::world::SimWorld`] owns its own
//! [`WirePayloadTracker`] and flushes it into a worker-thread-local accumulator on drop/exit
//! (matching [`crate::trace::CoverageTracker`]) so `canban-sim` can print an aggregated ASCII
//! report across parallel seeds.
use crate::acp_fake::{SimAcpPayloadSummary, SimAcpPromptTelemetry};
use crate::channel_fake::SimChannelOutboundSummary;
use canban_transport::TransportWireStats;
use flate2::{Compression, write::GzEncoder};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::Write as _,
    sync::{Arc, Mutex},
};

/// Logical wire channel for RPC payload attribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WireChannel {
    /// WebUI / Mobile client <-> gateway / host.
    WebMobile,
    /// Multi-machine host-to-host RPC / snapshot sync.
    NodeSync,
}

impl WireChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            WireChannel::WebMobile => "web_mobile",
            WireChannel::NodeSync => "node_sync",
        }
    }
}

/// Measured wire byte sizes for a single RPC invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcPayloadSample {
    pub req_raw_bytes: usize,
    pub resp_raw_bytes: usize,
    pub resp_gzip_bytes: usize,
    pub resp_zstd_bytes: usize,
}

/// Aggregated per-`(channel, method)` wire payload statistics.
#[derive(Clone, Debug, Default)]
pub struct MethodPayloadStats {
    pub count: u64,
    pub total_req_raw_bytes: u64,
    pub total_resp_raw_bytes: u64,
    pub total_resp_gzip_bytes: u64,
    pub total_resp_zstd_bytes: u64,
    pub max_resp_raw_bytes: usize,
    pub max_resp_gzip_bytes: usize,
    pub max_resp_zstd_bytes: usize,
    resp_raw_samples: Vec<usize>,
}

const MAX_RETAINED_SAMPLES: usize = 4096;

impl MethodPayloadStats {
    fn record(&mut self, sample: RpcPayloadSample) {
        self.count += 1;
        self.total_req_raw_bytes += sample.req_raw_bytes as u64;
        self.total_resp_raw_bytes += sample.resp_raw_bytes as u64;
        self.total_resp_gzip_bytes += sample.resp_gzip_bytes as u64;
        self.total_resp_zstd_bytes += sample.resp_zstd_bytes as u64;
        self.max_resp_raw_bytes = self.max_resp_raw_bytes.max(sample.resp_raw_bytes);
        self.max_resp_gzip_bytes = self.max_resp_gzip_bytes.max(sample.resp_gzip_bytes);
        self.max_resp_zstd_bytes = self.max_resp_zstd_bytes.max(sample.resp_zstd_bytes);
        if self.resp_raw_samples.len() < MAX_RETAINED_SAMPLES {
            self.resp_raw_samples.push(sample.resp_raw_bytes);
        }
    }

    fn merge(&mut self, other: &Self) {
        self.count += other.count;
        self.total_req_raw_bytes += other.total_req_raw_bytes;
        self.total_resp_raw_bytes += other.total_resp_raw_bytes;
        self.total_resp_gzip_bytes += other.total_resp_gzip_bytes;
        self.total_resp_zstd_bytes += other.total_resp_zstd_bytes;
        self.max_resp_raw_bytes = self.max_resp_raw_bytes.max(other.max_resp_raw_bytes);
        self.max_resp_gzip_bytes = self.max_resp_gzip_bytes.max(other.max_resp_gzip_bytes);
        self.max_resp_zstd_bytes = self.max_resp_zstd_bytes.max(other.max_resp_zstd_bytes);
        let remaining = MAX_RETAINED_SAMPLES.saturating_sub(self.resp_raw_samples.len());
        if remaining > 0 {
            self.resp_raw_samples
                .extend(other.resp_raw_samples.iter().copied().take(remaining));
        }
    }

    pub fn avg_resp_raw_bytes(&self) -> usize {
        self.total_resp_raw_bytes
            .checked_div(self.count)
            .unwrap_or(0) as usize
    }

    pub fn avg_resp_gzip_bytes(&self) -> usize {
        self.total_resp_gzip_bytes
            .checked_div(self.count)
            .unwrap_or(0) as usize
    }

    pub fn avg_resp_zstd_bytes(&self) -> usize {
        self.total_resp_zstd_bytes
            .checked_div(self.count)
            .unwrap_or(0) as usize
    }

    pub fn p95_resp_raw_bytes(&self) -> usize {
        if self.resp_raw_samples.is_empty() {
            return 0;
        }
        let mut sorted = self.resp_raw_samples.clone();
        sorted.sort_unstable();
        let idx = ((sorted.len() * 95).saturating_sub(1)) / 100;
        sorted[idx.min(sorted.len() - 1)]
    }
}

/// Computes deterministic gzip byte length using `flate2` default compression level.
pub fn gzip_len(bytes: &[u8]) -> usize {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    let _ = enc.write_all(bytes);
    enc.finish().map(|v| v.len()).unwrap_or(bytes.len())
}

/// Computes deterministic zstd byte length using level 1 compression (matching `crates/transport`).
pub fn zstd_len(bytes: &[u8]) -> usize {
    zstd::bulk::compress(bytes, 1)
        .map(|v| v.len())
        .unwrap_or(bytes.len())
}

/// Breaks down a `Snapshot` JSON object's serialized byte size by top-level field.
///
/// Accepts either a raw `Snapshot` JSON object or an `app.state` response object containing a
/// `"snapshot"` field.
pub fn measure_snapshot_fields(val: &Value) -> BTreeMap<String, usize> {
    let target = val
        .get("snapshot")
        .and_then(Value::as_object)
        .or_else(|| val.as_object());
    let Some(map) = target else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let len = serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0);
        out.insert(k.clone(), len);
    }
    out
}

/// Per-world deterministic wire payload telemetry collector.
#[derive(Clone, Debug, Default)]
pub struct WirePayloadTracker {
    methods: BTreeMap<(WireChannel, String), MethodPayloadStats>,
    full_state_stats: MethodPayloadStats,
    mobile_state_stats: MethodPayloadStats,
    unchanged_state_stats: MethodPayloadStats,
    /// Peak observed byte size per top-level `Snapshot` field in full `app.state` responses.
    full_snapshot_fields: BTreeMap<String, usize>,
    /// Peak observed byte size per top-level `Snapshot` field in `view: "mobile"` responses.
    mobile_snapshot_fields: BTreeMap<String, usize>,
    /// Aggregated real `crates/transport` `Noise_XX + yamux/1` zstd wire stats.
    pub transport_raw_bytes: u64,
    pub transport_wire_bytes: u64,
    pub transport_compressed_frames: u64,
    pub transport_total_frames: u64,
    /// Aggregated ACP wire prompt payload metrics across simulated sessions.
    pub acp_payload_summary: SimAcpPayloadSummary,
    /// Aggregated external channel outbound delivery metrics across simulated servers.
    pub channel_outbound_summary: SimChannelOutboundSummary,
}

/// Aggregated channel-level peak and total wire transfer metrics across all RPC methods.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelPayloadTotals {
    pub calls: u64,
    pub total_req_raw_bytes: u64,
    pub total_resp_raw_bytes: u64,
    pub total_resp_gzip_bytes: u64,
    pub total_resp_zstd_bytes: u64,
    pub peak_resp_raw_bytes: usize,
    pub peak_resp_gzip_bytes: usize,
    pub peak_resp_zstd_bytes: usize,
}

impl WirePayloadTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn to_worker_json(&self) -> Value {
        let stats_to_json = |s: &MethodPayloadStats| {
            serde_json::json!({
                "count": s.count,
                "total_req_raw_bytes": s.total_req_raw_bytes,
                "total_resp_raw_bytes": s.total_resp_raw_bytes,
                "total_resp_gzip_bytes": s.total_resp_gzip_bytes,
                "total_resp_zstd_bytes": s.total_resp_zstd_bytes,
                "max_resp_raw_bytes": s.max_resp_raw_bytes,
                "max_resp_gzip_bytes": s.max_resp_gzip_bytes,
                "max_resp_zstd_bytes": s.max_resp_zstd_bytes,
                "resp_raw_samples": s.resp_raw_samples,
            })
        };
        let methods: Vec<Value> = self
            .methods
            .iter()
            .map(|((ch, method), stats)| {
                serde_json::json!({
                    "channel": ch.as_str(),
                    "method": method,
                    "stats": stats_to_json(stats),
                })
            })
            .collect();
        serde_json::json!({
            "methods": methods,
            "full_state_stats": stats_to_json(&self.full_state_stats),
            "mobile_state_stats": stats_to_json(&self.mobile_state_stats),
            "unchanged_state_stats": stats_to_json(&self.unchanged_state_stats),
            "full_snapshot_fields": self.full_snapshot_fields,
            "mobile_snapshot_fields": self.mobile_snapshot_fields,
            "transport_raw_bytes": self.transport_raw_bytes,
            "transport_wire_bytes": self.transport_wire_bytes,
            "transport_compressed_frames": self.transport_compressed_frames,
            "transport_total_frames": self.transport_total_frames,
            "acp": {
                "total_turns": self.acp_payload_summary.total_turns,
                "fresh_turns": self.acp_payload_summary.fresh_turns,
                "warm_turns": self.acp_payload_summary.warm_turns,
                "total_prompt_bytes": self.acp_payload_summary.total_prompt_bytes,
                "total_system_prompt_bytes": self.acp_payload_summary.total_system_prompt_bytes,
                "max_prompt_bytes": self.acp_payload_summary.max_prompt_bytes,
            },
            "channel": {
                "total_ops": self.channel_outbound_summary.total_ops,
                "telegram_ops": self.channel_outbound_summary.telegram_ops,
                "discord_ops": self.channel_outbound_summary.discord_ops,
                "slack_ops": self.channel_outbound_summary.slack_ops,
                "feishu_ops": self.channel_outbound_summary.feishu_ops,
                "edit_ops": self.channel_outbound_summary.edit_ops,
                "plain_fallback_ops": self.channel_outbound_summary.plain_fallback_ops,
                "max_utf16_len": self.channel_outbound_summary.max_utf16_len,
                "max_char_len": self.channel_outbound_summary.max_char_len,
            },
        })
    }

    pub fn from_worker_json(val: &Value) -> anyhow::Result<Self> {
        let stats_from_json = |v: &Value| -> anyhow::Result<MethodPayloadStats> {
            Ok(MethodPayloadStats {
                count: v["count"].as_u64().unwrap_or(0),
                total_req_raw_bytes: v["total_req_raw_bytes"].as_u64().unwrap_or(0),
                total_resp_raw_bytes: v["total_resp_raw_bytes"].as_u64().unwrap_or(0),
                total_resp_gzip_bytes: v["total_resp_gzip_bytes"].as_u64().unwrap_or(0),
                total_resp_zstd_bytes: v["total_resp_zstd_bytes"].as_u64().unwrap_or(0),
                max_resp_raw_bytes: v["max_resp_raw_bytes"].as_u64().unwrap_or(0) as usize,
                max_resp_gzip_bytes: v["max_resp_gzip_bytes"].as_u64().unwrap_or(0) as usize,
                max_resp_zstd_bytes: v["max_resp_zstd_bytes"].as_u64().unwrap_or(0) as usize,
                resp_raw_samples: serde_json::from_value(v["resp_raw_samples"].clone())?,
            })
        };
        let mut methods = BTreeMap::new();
        if let Some(arr) = val["methods"].as_array() {
            for item in arr {
                let ch = match item["channel"].as_str() {
                    Some("web_mobile") => WireChannel::WebMobile,
                    Some("node_sync") => WireChannel::NodeSync,
                    other => anyhow::bail!("unknown wire channel: {other:?}"),
                };
                let method = item["method"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing wire method name"))?
                    .to_owned();
                methods.insert((ch, method), stats_from_json(&item["stats"])?);
            }
        }
        Ok(Self {
            methods,
            full_state_stats: stats_from_json(&val["full_state_stats"])?,
            mobile_state_stats: stats_from_json(&val["mobile_state_stats"])?,
            unchanged_state_stats: stats_from_json(&val["unchanged_state_stats"])?,
            full_snapshot_fields: serde_json::from_value(val["full_snapshot_fields"].clone())?,
            mobile_snapshot_fields: serde_json::from_value(val["mobile_snapshot_fields"].clone())?,
            transport_raw_bytes: val["transport_raw_bytes"].as_u64().unwrap_or(0),
            transport_wire_bytes: val["transport_wire_bytes"].as_u64().unwrap_or(0),
            transport_compressed_frames: val["transport_compressed_frames"].as_u64().unwrap_or(0),
            transport_total_frames: val["transport_total_frames"].as_u64().unwrap_or(0),
            acp_payload_summary: SimAcpPayloadSummary {
                total_turns: val["acp"]["total_turns"].as_u64().unwrap_or(0) as usize,
                fresh_turns: val["acp"]["fresh_turns"].as_u64().unwrap_or(0) as usize,
                warm_turns: val["acp"]["warm_turns"].as_u64().unwrap_or(0) as usize,
                total_prompt_bytes: val["acp"]["total_prompt_bytes"].as_u64().unwrap_or(0) as usize,
                total_system_prompt_bytes: val["acp"]["total_system_prompt_bytes"]
                    .as_u64()
                    .unwrap_or(0) as usize,
                max_prompt_bytes: val["acp"]["max_prompt_bytes"].as_u64().unwrap_or(0) as usize,
            },
            channel_outbound_summary: SimChannelOutboundSummary {
                total_ops: val["channel"]["total_ops"].as_u64().unwrap_or(0),
                telegram_ops: val["channel"]["telegram_ops"].as_u64().unwrap_or(0),
                discord_ops: val["channel"]["discord_ops"].as_u64().unwrap_or(0),
                slack_ops: val["channel"]["slack_ops"].as_u64().unwrap_or(0),
                feishu_ops: val["channel"]["feishu_ops"].as_u64().unwrap_or(0),
                edit_ops: val["channel"]["edit_ops"].as_u64().unwrap_or(0),
                plain_fallback_ops: val["channel"]["plain_fallback_ops"].as_u64().unwrap_or(0),
                max_utf16_len: val["channel"]["max_utf16_len"].as_u64().unwrap_or(0) as usize,
                max_char_len: val["channel"]["max_char_len"].as_u64().unwrap_or(0) as usize,
            },
        })
    }

    pub fn channel_totals(&self, channel: WireChannel) -> ChannelPayloadTotals {
        let mut out = ChannelPayloadTotals::default();
        for ((ch, _), stats) in &self.methods {
            if *ch != channel {
                continue;
            }
            out.calls += stats.count;
            out.total_req_raw_bytes += stats.total_req_raw_bytes;
            out.total_resp_raw_bytes += stats.total_resp_raw_bytes;
            out.total_resp_gzip_bytes += stats.total_resp_gzip_bytes;
            out.total_resp_zstd_bytes += stats.total_resp_zstd_bytes;
            out.peak_resp_raw_bytes = out.peak_resp_raw_bytes.max(stats.max_resp_raw_bytes);
            out.peak_resp_gzip_bytes = out.peak_resp_gzip_bytes.max(stats.max_resp_gzip_bytes);
            out.peak_resp_zstd_bytes = out.peak_resp_zstd_bytes.max(stats.max_resp_zstd_bytes);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
            && self.transport_total_frames == 0
            && self.acp_payload_summary.total_turns == 0
            && self.channel_outbound_summary.total_ops == 0
    }

    pub fn record_acp_prompt_telemetry(&mut self, rec: &SimAcpPromptTelemetry) {
        self.acp_payload_summary.record(rec);
    }

    pub fn acp_payload_summary(&self) -> SimAcpPayloadSummary {
        self.acp_payload_summary
    }

    pub fn record_channel_outbound_summary(&mut self, summary: &SimChannelOutboundSummary) {
        self.channel_outbound_summary.merge(summary);
    }

    pub fn channel_outbound_summary(&self) -> SimChannelOutboundSummary {
        self.channel_outbound_summary
    }

    pub fn methods(&self) -> &BTreeMap<(WireChannel, String), MethodPayloadStats> {
        &self.methods
    }

    pub fn full_snapshot_fields(&self) -> &BTreeMap<String, usize> {
        &self.full_snapshot_fields
    }

    pub fn mobile_snapshot_fields(&self) -> &BTreeMap<String, usize> {
        &self.mobile_snapshot_fields
    }

    pub fn transport_wire_stats(&self) -> TransportWireStats {
        TransportWireStats {
            raw_bytes: self.transport_raw_bytes,
            wire_bytes: self.transport_wire_bytes,
            compressed_frames: self.transport_compressed_frames,
            total_frames: self.transport_total_frames,
        }
    }

    /// Accumulates real `crates/transport` `Noise_XX + yamux/1` zstd wire stats.
    pub fn record_transport_wire_stats(&mut self, stats: TransportWireStats) {
        self.transport_raw_bytes = self.transport_raw_bytes.saturating_add(stats.raw_bytes);
        self.transport_wire_bytes = self.transport_wire_bytes.saturating_add(stats.wire_bytes);
        self.transport_compressed_frames = self
            .transport_compressed_frames
            .saturating_add(stats.compressed_frames);
        self.transport_total_frames = self
            .transport_total_frames
            .saturating_add(stats.total_frames);
    }

    /// Records an RPC request/response JSON payload pair under `(channel, method)` and returns
    /// the measured byte counts.
    pub fn record_rpc(
        &mut self,
        channel: WireChannel,
        method: &str,
        req: &Value,
        resp: &Value,
    ) -> RpcPayloadSample {
        let req_bytes = serde_json::to_vec(req).unwrap_or_default();
        let resp_bytes = serde_json::to_vec(resp).unwrap_or_default();
        let sample = RpcPayloadSample {
            req_raw_bytes: req_bytes.len(),
            resp_raw_bytes: resp_bytes.len(),
            resp_gzip_bytes: gzip_len(&resp_bytes),
            resp_zstd_bytes: zstd_len(&resp_bytes),
        };

        let label = if method == "app.state" {
            if resp.get("unchanged").and_then(Value::as_bool) == Some(true) {
                self.unchanged_state_stats.record(sample);
                "app.state [304]".to_owned()
            } else if req.get("view").and_then(Value::as_str) == Some("mobile") {
                self.mobile_state_stats.record(sample);
                Self::merge_field_peaks(
                    &mut self.mobile_snapshot_fields,
                    &measure_snapshot_fields(resp),
                );
                "app.state [mobile]".to_owned()
            } else {
                self.full_state_stats.record(sample);
                Self::merge_field_peaks(
                    &mut self.full_snapshot_fields,
                    &measure_snapshot_fields(resp),
                );
                "app.state [full]".to_owned()
            }
        } else {
            method.to_owned()
        };

        self.methods
            .entry((channel, label))
            .or_default()
            .record(sample);
        sample
    }

    fn merge_field_peaks(dst: &mut BTreeMap<String, usize>, src: &BTreeMap<String, usize>) {
        for (k, &v) in src {
            let entry = dst.entry(k.clone()).or_insert(0);
            if v > *entry {
                *entry = v;
            }
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for (key, stats) in &other.methods {
            self.methods.entry(key.clone()).or_default().merge(stats);
        }
        self.full_state_stats.merge(&other.full_state_stats);
        self.mobile_state_stats.merge(&other.mobile_state_stats);
        self.unchanged_state_stats
            .merge(&other.unchanged_state_stats);
        Self::merge_field_peaks(&mut self.full_snapshot_fields, &other.full_snapshot_fields);
        Self::merge_field_peaks(
            &mut self.mobile_snapshot_fields,
            &other.mobile_snapshot_fields,
        );
        self.record_transport_wire_stats(other.transport_wire_stats());
        self.acp_payload_summary.merge(&other.acp_payload_summary);
        self.channel_outbound_summary
            .merge(&other.channel_outbound_summary);
    }

    /// Formats a compact, deterministic ASCII table report of wire payload measurements.
    pub fn format_report(&self) -> String {
        if self.is_empty() {
            return String::from("Wire Payload Telemetry: (no samples recorded)\n");
        }
        let mut out = String::new();
        let _ = writeln!(out, "\nWire Payload Telemetry:");
        if !self.methods.is_empty() {
            let _ = writeln!(
                out,
                "  {:<11} {:<24} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9}",
                "CHANNEL",
                "METHOD",
                "CALLS",
                "AVG RAW",
                "P95 RAW",
                "MAX RAW",
                "AVG GZIP",
                "AVG ZSTD"
            );
            let _ = writeln!(
                out,
                "  {:-<11} {:-<24} {:-<6} {:-<9} {:-<9} {:-<9} {:-<9} {:-<9}",
                "", "", "", "", "", "", "", ""
            );
            for ((channel, method), stats) in &self.methods {
                let _ = writeln!(
                    out,
                    "  {:<11} {:<24} {:>6} {:>8}B {:>8}B {:>8}B {:>8}B {:>8}B",
                    channel.as_str(),
                    method,
                    stats.count,
                    stats.avg_resp_raw_bytes(),
                    stats.p95_resp_raw_bytes(),
                    stats.max_resp_raw_bytes,
                    stats.avg_resp_gzip_bytes(),
                    stats.avg_resp_zstd_bytes(),
                );
            }
        }

        // app.state Full vs Mobile vs Unchanged comparison
        if self.full_state_stats.count > 0 || self.mobile_state_stats.count > 0 {
            let _ = writeln!(out, "\n  app.state Compression & Mobile View Savings:");
            let full_avg = self.full_state_stats.avg_resp_raw_bytes();
            let mobile_avg = self.mobile_state_stats.avg_resp_raw_bytes();
            let mobile_gz_avg = self.mobile_state_stats.avg_resp_gzip_bytes();
            let mobile_zstd_avg = self.mobile_state_stats.avg_resp_zstd_bytes();
            if full_avg > 0 && mobile_avg > 0 {
                let raw_reduction_pct =
                    100.0 * (full_avg as f64 - mobile_avg as f64) / (full_avg as f64);
                let gz_vs_full_pct =
                    100.0 * (full_avg as f64 - mobile_gz_avg as f64) / (full_avg as f64);
                let zstd_vs_full_pct =
                    100.0 * (full_avg as f64 - mobile_zstd_avg as f64) / (full_avg as f64);
                let _ = writeln!(
                    out,
                    "    full avg: {}B (max {}B) -> mobile avg: {}B (max {}B, {:+.1}% raw) -> mobile gzip avg: {}B ({:+.1}% vs full raw) -> mobile zstd avg: {}B ({:+.1}% vs full raw)",
                    full_avg,
                    self.full_state_stats.max_resp_raw_bytes,
                    mobile_avg,
                    self.mobile_state_stats.max_resp_raw_bytes,
                    -raw_reduction_pct,
                    mobile_gz_avg,
                    -gz_vs_full_pct,
                    mobile_zstd_avg,
                    -zstd_vs_full_pct,
                );
            }
            if self.unchanged_state_stats.count > 0 {
                let _ = writeln!(
                    out,
                    "    if_none_match (304 unchanged): {} hit(s), avg {}B, max {}B",
                    self.unchanged_state_stats.count,
                    self.unchanged_state_stats.avg_resp_raw_bytes(),
                    self.unchanged_state_stats.max_resp_raw_bytes,
                );
            }
        }

        // Real crates/transport Noise_XX + yamux/1 zstd wire totals
        if self.transport_total_frames > 0 {
            let savings_pct = if self.transport_raw_bytes > 0 {
                100.0 * (self.transport_raw_bytes as f64 - self.transport_wire_bytes as f64)
                    / (self.transport_raw_bytes as f64)
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "\n  Transport Noise_XX + yamux/1 zstd Wire Totals:\n    {}B -> {}B ({:+.1}%) across {}/{} compressed frames",
                self.transport_raw_bytes,
                self.transport_wire_bytes,
                -savings_pct,
                self.transport_compressed_frames,
                self.transport_total_frames,
            );
        }

        // Top 8 Snapshot fields by byte size
        let fields_source = if !self.full_snapshot_fields.is_empty() {
            &self.full_snapshot_fields
        } else {
            &self.mobile_snapshot_fields
        };
        if !fields_source.is_empty() {
            let mut ranked: Vec<(&String, usize)> =
                fields_source.iter().map(|(k, &v)| (k, v)).collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            let total_full: usize = ranked.iter().map(|(_, v)| *v).sum();
            let _ = writeln!(out, "\n  Top 8 Snapshot Fields (peak raw JSON bytes):");
            let _ = writeln!(
                out,
                "    {:<24} {:>10} {:>8} {:>10}",
                "FIELD", "FULL", "SHARE", "MOBILE"
            );
            let _ = writeln!(out, "    {:-<24} {:-<10} {:-<8} {:-<10}", "", "", "", "");
            for (field, full_bytes) in ranked.into_iter().take(8) {
                let share = if total_full > 0 {
                    100.0 * (full_bytes as f64) / (total_full as f64)
                } else {
                    0.0
                };
                let mobile_bytes = self.mobile_snapshot_fields.get(field).copied().unwrap_or(0);
                let _ = writeln!(
                    out,
                    "    {:<24} {:>9}B {:>7.1}% {:>9}B",
                    field, full_bytes, share, mobile_bytes
                );
            }
        }

        if self.acp_payload_summary.total_turns > 0 {
            let acp = self.acp_payload_summary;
            let _ = writeln!(
                out,
                "\n  ACP Payload Telemetry:\n    turns={} (fresh={}, warm={}), prompt_bytes={}B (avg={}B, max={}B), system_prompt_bytes={}B",
                acp.total_turns,
                acp.fresh_turns,
                acp.warm_turns,
                acp.total_prompt_bytes,
                acp.avg_prompt_bytes(),
                acp.max_prompt_bytes,
                acp.total_system_prompt_bytes,
            );
        }

        if self.channel_outbound_summary.total_ops > 0 {
            let ch = self.channel_outbound_summary;
            let _ = writeln!(
                out,
                "\n  Channel Outbound Telemetry:\n    ops={} (tg={}, dc={}, sl={}, fs={}), edits={}, plain_fallbacks={}, max_utf16={}, max_chars={}",
                ch.total_ops,
                ch.telegram_ops,
                ch.discord_ops,
                ch.slack_ops,
                ch.feishu_ops,
                ch.edit_ops,
                ch.plain_fallback_ops,
                ch.max_utf16_len,
                ch.max_char_len,
            );
        }

        out
    }
}

thread_local! {
    static THREAD_WIRE_TELEMETRY: RefCell<WirePayloadTracker> = RefCell::new(WirePayloadTracker::new());
}

/// Clears the current worker thread's wire payload telemetry buffer.
pub fn reset_thread_wire_telemetry() {
    THREAD_WIRE_TELEMETRY.with(|cell| {
        *cell.borrow_mut() = WirePayloadTracker::new();
    });
}

/// Merges a world's wire payload telemetry into the current worker thread's accumulator.
pub fn merge_into_thread_wire_telemetry(tracker: &WirePayloadTracker) {
    if tracker.is_empty() {
        return;
    }
    THREAD_WIRE_TELEMETRY.with(|cell| {
        cell.borrow_mut().merge(tracker);
    });
}

/// Returns and clears the wire payload telemetry accumulated on the current worker thread.
pub fn take_thread_wire_telemetry() -> WirePayloadTracker {
    THREAD_WIRE_TELEMETRY.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

// ---------------------------------------------------------------------------
// Universal Wire-Level Zero-Duplicate Transmission Oracle (`WireDedupAudit`)
// ---------------------------------------------------------------------------

/// Deterministic 64-bit FNV-1a hash helper (zero `RandomState` nondeterminism).
pub fn deterministic_wire_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic 64-bit hash of a JSON value with sorted object keys.
pub fn deterministic_json_hash(val: &Value) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fn mix_u64(state: &mut u64, v: u64) {
        for b in v.to_le_bytes() {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn mix_bytes(state: &mut u64, bytes: &[u8]) {
        mix_u64(state, bytes.len() as u64);
        for &b in bytes {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn visit(state: &mut u64, v: &Value) {
        match v {
            Value::Null => mix_u64(state, 0),
            Value::Bool(b) => {
                mix_u64(state, 1);
                mix_u64(state, u64::from(*b));
            }
            Value::Number(n) => {
                mix_u64(state, 2);
                mix_bytes(state, n.to_string().as_bytes());
            }
            Value::String(s) => {
                mix_u64(state, 3);
                mix_bytes(state, s.as_bytes());
            }
            Value::Array(arr) => {
                mix_u64(state, 4);
                mix_u64(state, arr.len() as u64);
                for item in arr {
                    visit(state, item);
                }
            }
            Value::Object(map) => {
                mix_u64(state, 5);
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                mix_u64(state, keys.len() as u64);
                for k in keys {
                    mix_bytes(state, k.as_bytes());
                    visit(state, &map[k]);
                }
            }
        }
    }
    visit(&mut h, val);
    h
}

/// Computes a deterministic substantive-content hash for a serialized `ChatMessage` JSON object
/// (ignoring noisy metadata timestamps so identical content re-broadcasts are caught while real
/// content or status progressions produce distinct hashes).
pub fn chat_message_content_hash(msg: &Value) -> u64 {
    let substantive = serde_json::json!({
        "id": msg.get("id"),
        "thread_id": msg.get("thread_id"),
        "sequence": msg.get("sequence"),
        "sender_kind": msg.get("sender_kind"),
        "sender_id": msg.get("sender_id"),
        "status": msg.get("status"),
        "parts": msg.get("parts"),
    });
    deterministic_json_hash(&substantive)
}

/// Kind of `ChatDelta` wire frame observed on push or WebSocket streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChatDeltaKind {
    AppendText,
    AppendThinking,
    UpsertPart,
    FullMessage,
    Unknown,
}

impl ChatDeltaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AppendText => "append_text",
            Self::AppendThinking => "append_thinking",
            Self::UpsertPart => "upsert_part",
            Self::FullMessage => "full_message",
            Self::Unknown => "unknown",
        }
    }
}

/// Single observed `ChatDelta` push/WS wire frame for duplicate-transmission auditing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatDeltaWireRecord {
    pub channel: WireChannel,
    pub connection_id: String,
    pub frame_seq: Option<u64>,
    pub thread_id: String,
    pub message_id: String,
    pub delta_kind: ChatDeltaKind,
    pub part_index: Option<usize>,
    /// Optional explicit chunk sequence (defaults to `frame_seq` when `None`).
    pub chunk_seq: Option<u64>,
    /// Text chunk or deterministic hash string representing incremental payload.
    pub chunk_hash_or_text: Option<String>,
    /// Optional message `updated_at` timestamp (for `FullMessage` frames).
    pub updated_at: Option<u64>,
    /// Deterministic substantive content hash for `FullMessage` frames.
    pub full_message_hash: Option<u64>,
}

/// Observed paginated / list RPC wire response (`chat.messages.list`, `timeline.list`, `card.list`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRpcWireRecord {
    pub channel: WireChannel,
    pub client_id: String,
    pub host_id: String,
    pub method: String,
    /// Scope key such as `thread_id`, `card_id`, or `project_id`.
    pub scope_id: String,
    /// `after_sequence` requested by client (if any).
    pub requested_after_sequence: Option<u64>,
    /// `before_sequence` requested by client (if any).
    pub requested_before_sequence: Option<u64>,
    /// Pagination cursor requested by client (for cursor-based RPCs such as `card.list`).
    pub requested_cursor: Option<String>,
    /// Returned row `(id, optional sequence)` pairs in wire order.
    pub rows: Vec<(String, Option<u64>)>,
}

/// Observed `app.state` wire transfer record for redundant full-state detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppStateWireRecord {
    pub channel: WireChannel,
    pub client_id: String,
    pub host_id: String,
    pub view: String,
    pub had_if_none_match: bool,
    pub requested_if_none_match: Option<String>,
    pub unchanged_flag: bool,
    pub has_snapshot_payload: bool,
    pub state_hash: Option<String>,
    pub wire_bytes: usize,
}

/// Per-domain summary counters produced by [`WireDedupAudit`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireDedupSummary {
    pub chat_delta_frames: u64,
    pub full_message_frames: u64,
    pub state_changed_frames: u64,
    pub list_rpc_responses: u64,
    pub app_state_transfers: u64,
    pub app_state_unchanged_hits: u64,
    pub violations: usize,
}

type SequencedChunkKey = (
    WireChannel,
    String,
    String,
    String,
    ChatDeltaKind,
    Option<usize>,
    u64,
);
type UnsequencedChunkKey = (
    WireChannel,
    String,
    String,
    String,
    ChatDeltaKind,
    Option<usize>,
    String,
);
type UpsertPartKey = (WireChannel, String, String, String, Option<usize>);
type FullMessageKey = (WireChannel, String, String, String);
type FullMessageWatermark = (Option<u64>, Option<u64>);

#[derive(Clone, Debug, Default)]
struct WireDedupAuditState {
    // Counters
    chat_delta_frames: u64,
    full_message_frames: u64,
    state_changed_frames: u64,
    list_rpc_responses: u64,
    app_state_transfers: u64,
    app_state_unchanged_hits: u64,

    // Push / WS ChatDelta state
    last_frame_seq: BTreeMap<(WireChannel, String), u64>,
    seen_incremental_chunks: BTreeSet<SequencedChunkKey>,
    seen_unsequenced_chunks: BTreeSet<UnsequencedChunkKey>,
    last_upsert_part_payload: BTreeMap<UpsertPartKey, String>,
    last_full_message_state: BTreeMap<FullMessageKey, FullMessageWatermark>,
    suppressed_state_changed: BTreeSet<(WireChannel, String)>,

    // List / Paginated RPC state
    /// Highest synced sequence observed per `(client_id, host_id, method, scope_id)`.
    list_last_synced_seq: BTreeMap<(String, String, String, String), u64>,
    /// Seen row IDs across an active cursor pagination walk (`card.list`) per
    /// `(client_id, host_id, method, scope_id)`.
    cursor_walk_seen_ids: BTreeMap<(String, String, String, String), BTreeSet<String>>,

    // app.state redundant full-transfer state
    app_state_records: Vec<(u64, AppStateWireRecord)>,
    client_reset_epochs: BTreeMap<(String, String), u64>,
    last_app_state_hash: BTreeMap<(String, String, String), String>,
    idle_state_windows: BTreeSet<(String, String)>,

    // Recorded violations (deterministic order)
    violations: Vec<String>,
    app_state_violations: Vec<String>,
}

impl WireDedupAuditState {
    fn push_violation(&mut self, msg: String) {
        self.violations.push(msg);
    }

    fn push_app_state_violation(&mut self, msg: String) {
        self.app_state_violations.push(msg.clone());
        self.violations.push(msg);
    }
}

/// Thread-safe universal Wire-Level Zero-Duplicate Transmission Oracle.
///
/// Attachable directly to `MultiHostClient` push/RPC streams, `WebUiSimSession`,
/// `SimWebWsClient`, and HTTP `/api/rpc` handlers to assert:
/// - Strictly monotonic unique `frame_seq` and zero duplicate incremental/full `ChatDelta` frames.
/// - Zero spurious `StateChanged` bursts during active streaming suppression windows.
/// - Zero duplicate or already-synced rows in `chat.messages.list`, `timeline.list`, `card.list`.
/// - Zero redundant full `app.state` transfers when `if_none_match` matches or during idle windows.
#[derive(Clone, Debug, Default)]
pub struct WireDedupAudit {
    inner: Arc<Mutex<WireDedupAuditState>>,
}

impl WireDedupAudit {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables or disables the `StateChanged` streaming suppression window for `(channel, connection_id)`.
    /// Pass `connection_id = "*"` to suppress across all connections on `channel`.
    pub fn set_suppress_state_changed_window(
        &self,
        channel: WireChannel,
        connection_id: &str,
        active: bool,
    ) {
        let mut st = self.inner.lock().unwrap();
        let key = (channel, connection_id.to_owned());
        if active {
            st.suppressed_state_changed.insert(key);
        } else {
            st.suppressed_state_changed.remove(&key);
        }
    }

    /// Records a `StateChanged` push/WS frame and flags a violation if a streaming suppression
    /// window is currently active on that connection (or wildcard `"*"` on the channel).
    pub fn record_state_changed(
        &self,
        channel: WireChannel,
        connection_id: &str,
        topic: &str,
        card_id: Option<&str>,
    ) {
        let mut st = self.inner.lock().unwrap();
        st.state_changed_frames += 1;
        let conn_suppressed = st
            .suppressed_state_changed
            .contains(&(channel, connection_id.to_owned()))
            || st
                .suppressed_state_changed
                .contains(&(channel, "*".to_owned()));
        if conn_suppressed {
            st.push_violation(format!(
                "[{}][{}] SPURIOUS STATE_CHANGED BURST DURING STREAMING WINDOW: topic='{}' card_id={:?}",
                channel.as_str(),
                connection_id,
                topic,
                card_id
            ));
        }
    }

    /// Records a typed `ChatDelta` wire frame and enforces frame monotonicity + dedup invariants.
    pub fn record_chat_delta(&self, rec: ChatDeltaWireRecord) {
        let mut st = self.inner.lock().unwrap();
        st.chat_delta_frames += 1;

        // 1. Strictly monotonic unique `frame_seq` per `(channel, connection_id)` when present.
        if let Some(seq) = rec.frame_seq {
            let conn_key = (rec.channel, rec.connection_id.clone());
            if let Some(&prev) = st.last_frame_seq.get(&conn_key) {
                if seq <= prev {
                    st.push_violation(format!(
                        "[{}][{}] CHAT_DELTA NON-MONOTONIC/DUPLICATE FRAME_SEQ: seq={} <= prev={} (thread='{}' msg='{}' kind={})",
                        rec.channel.as_str(),
                        rec.connection_id,
                        seq,
                        prev,
                        rec.thread_id,
                        rec.message_id,
                        rec.delta_kind.as_str(),
                    ));
                }
                if seq > prev {
                    st.last_frame_seq.insert(conn_key, seq);
                }
            } else {
                st.last_frame_seq.insert(conn_key, seq);
            }
        }

        // 2. Per-kind duplicate detection.
        match rec.delta_kind {
            ChatDeltaKind::AppendText
            | ChatDeltaKind::AppendThinking
            | ChatDeltaKind::UpsertPart => {
                if let Some(cseq) = rec.chunk_seq.or(rec.frame_seq) {
                    let chunk_key = (
                        rec.channel,
                        rec.connection_id.clone(),
                        rec.thread_id.clone(),
                        rec.message_id.clone(),
                        rec.delta_kind,
                        rec.part_index,
                        cseq,
                    );
                    if !st.seen_incremental_chunks.insert(chunk_key) {
                        st.push_violation(format!(
                            "[{}][{}] CHAT_DELTA DUPLICATE INCREMENTAL CHUNK: thread='{}' msg='{}' kind={} part_index={:?} chunk_seq={}",
                            rec.channel.as_str(),
                            rec.connection_id,
                            rec.thread_id,
                            rec.message_id,
                            rec.delta_kind.as_str(),
                            rec.part_index,
                            cseq,
                        ));
                    }
                } else if let Some(ref payload) = rec.chunk_hash_or_text {
                    let unseq_key = (
                        rec.channel,
                        rec.connection_id.clone(),
                        rec.thread_id.clone(),
                        rec.message_id.clone(),
                        rec.delta_kind,
                        rec.part_index,
                        payload.clone(),
                    );
                    if !st.seen_unsequenced_chunks.insert(unseq_key) {
                        st.push_violation(format!(
                            "[{}][{}] CHAT_DELTA DUPLICATE UNSEQUENCED CHUNK: thread='{}' msg='{}' kind={} part_index={:?}",
                            rec.channel.as_str(),
                            rec.connection_id,
                            rec.thread_id,
                            rec.message_id,
                            rec.delta_kind.as_str(),
                            rec.part_index,
                        ));
                    }
                }

                if rec.delta_kind == ChatDeltaKind::UpsertPart
                    && let Some(ref payload) = rec.chunk_hash_or_text
                {
                    let upsert_key = (
                        rec.channel,
                        rec.connection_id.clone(),
                        rec.thread_id.clone(),
                        rec.message_id.clone(),
                        rec.part_index,
                    );
                    if st
                        .last_upsert_part_payload
                        .get(&upsert_key)
                        .is_some_and(|prev| prev == payload)
                    {
                        st.push_violation(format!(
                            "[{}][{}] CHAT_DELTA DUPLICATE IDENTICAL UPSERT_PART: thread='{}' msg='{}' part_index={:?} payload_hash={}",
                            rec.channel.as_str(),
                            rec.connection_id,
                            rec.thread_id,
                            rec.message_id,
                            rec.part_index,
                            payload,
                        ));
                    } else {
                        st.last_upsert_part_payload
                            .insert(upsert_key, payload.clone());
                    }
                }
            }
            ChatDeltaKind::FullMessage => {
                st.full_message_frames += 1;
                let msg_key = (
                    rec.channel,
                    rec.connection_id.clone(),
                    rec.thread_id.clone(),
                    rec.message_id.clone(),
                );
                if let Some(&(prev_updated, prev_hash)) = st.last_full_message_state.get(&msg_key) {
                    let same_hash =
                        rec.full_message_hash.is_some() && rec.full_message_hash == prev_hash;
                    let same_updated_without_hash = rec.full_message_hash.is_none()
                        && rec.updated_at.is_some()
                        && rec.updated_at == prev_updated;
                    if same_hash || same_updated_without_hash {
                        st.push_violation(format!(
                            "[{}][{}] CHAT_DELTA DUPLICATE FULL_MESSAGE: thread='{}' msg='{}' updated_at={:?} (prev={:?}) content_hash={:?} (prev={:?})",
                            rec.channel.as_str(),
                            rec.connection_id,
                            rec.thread_id,
                            rec.message_id,
                            rec.updated_at,
                            prev_updated,
                            rec.full_message_hash,
                            prev_hash,
                        ));
                    }
                }
                st.last_full_message_state
                    .insert(msg_key, (rec.updated_at, rec.full_message_hash));
            }
            ChatDeltaKind::Unknown => {}
        }
    }

    /// Convenience helper that extracts a [`ChatDeltaWireRecord`] directly from wire JSON
    /// `(patch, message)` fields delivered by `PushFrame::ChatDelta` or WebSocket `chat.delta`.
    pub fn record_chat_delta_from_wire(
        &self,
        channel: WireChannel,
        connection_id: &str,
        frame_seq: Option<u64>,
        thread_id: &str,
        patch: Option<&Value>,
        message: Option<&Value>,
    ) {
        let rec = if let Some(p) = patch {
            let op = p.get("op").and_then(Value::as_str).unwrap_or("");
            match op {
                "append_text" => ChatDeltaWireRecord {
                    channel,
                    connection_id: connection_id.to_owned(),
                    frame_seq,
                    thread_id: thread_id.to_owned(),
                    message_id: p
                        .get("message_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    delta_kind: ChatDeltaKind::AppendText,
                    part_index: p
                        .get("part_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    chunk_seq: frame_seq,
                    chunk_hash_or_text: p.get("delta").and_then(Value::as_str).map(str::to_owned),
                    updated_at: None,
                    full_message_hash: None,
                },
                "append_thinking" => ChatDeltaWireRecord {
                    channel,
                    connection_id: connection_id.to_owned(),
                    frame_seq,
                    thread_id: thread_id.to_owned(),
                    message_id: p
                        .get("message_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    delta_kind: ChatDeltaKind::AppendThinking,
                    part_index: p
                        .get("part_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    chunk_seq: frame_seq,
                    chunk_hash_or_text: p.get("delta").and_then(Value::as_str).map(str::to_owned),
                    updated_at: None,
                    full_message_hash: None,
                },
                "upsert_part" => {
                    let part_hash = p
                        .get("part")
                        .map(|pv| format!("{:016x}", deterministic_json_hash(pv)));
                    ChatDeltaWireRecord {
                        channel,
                        connection_id: connection_id.to_owned(),
                        frame_seq,
                        thread_id: thread_id.to_owned(),
                        message_id: p
                            .get("message_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        delta_kind: ChatDeltaKind::UpsertPart,
                        part_index: p
                            .get("part_index")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize),
                        chunk_seq: frame_seq,
                        chunk_hash_or_text: part_hash,
                        updated_at: None,
                        full_message_hash: None,
                    }
                }
                "full_message" => {
                    let msg_val = p.get("message").or(message);
                    ChatDeltaWireRecord {
                        channel,
                        connection_id: connection_id.to_owned(),
                        frame_seq,
                        thread_id: thread_id.to_owned(),
                        message_id: msg_val
                            .and_then(|m| m.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        delta_kind: ChatDeltaKind::FullMessage,
                        part_index: None,
                        chunk_seq: frame_seq,
                        chunk_hash_or_text: None,
                        updated_at: msg_val
                            .and_then(|m| m.get("updated_at"))
                            .and_then(Value::as_u64),
                        full_message_hash: msg_val.map(chat_message_content_hash),
                    }
                }
                _ => ChatDeltaWireRecord {
                    channel,
                    connection_id: connection_id.to_owned(),
                    frame_seq,
                    thread_id: thread_id.to_owned(),
                    message_id: message
                        .and_then(|m| m.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    delta_kind: ChatDeltaKind::Unknown,
                    part_index: None,
                    chunk_seq: frame_seq,
                    chunk_hash_or_text: Some(format!("{:016x}", deterministic_json_hash(p))),
                    updated_at: None,
                    full_message_hash: message.map(chat_message_content_hash),
                },
            }
        } else if let Some(msg_val) = message {
            ChatDeltaWireRecord {
                channel,
                connection_id: connection_id.to_owned(),
                frame_seq,
                thread_id: thread_id.to_owned(),
                message_id: msg_val
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                delta_kind: ChatDeltaKind::FullMessage,
                part_index: None,
                chunk_seq: frame_seq,
                chunk_hash_or_text: None,
                updated_at: msg_val.get("updated_at").and_then(Value::as_u64),
                full_message_hash: Some(chat_message_content_hash(msg_val)),
            }
        } else {
            ChatDeltaWireRecord {
                channel,
                connection_id: connection_id.to_owned(),
                frame_seq,
                thread_id: thread_id.to_owned(),
                message_id: String::new(),
                delta_kind: ChatDeltaKind::Unknown,
                part_index: None,
                chunk_seq: frame_seq,
                chunk_hash_or_text: None,
                updated_at: None,
                full_message_hash: None,
            }
        };
        self.record_chat_delta(rec);
    }

    /// Records a paginated / list RPC wire response (`chat.messages.list`, `timeline.list`,
    /// `card.list`) and enforces intra-response and incremental cursor zero-duplicate invariants.
    pub fn record_list_rpc(&self, rec: ListRpcWireRecord) {
        let mut st = self.inner.lock().unwrap();
        st.list_rpc_responses += 1;

        let mut seen_ids = BTreeSet::new();
        let mut seen_seqs = BTreeSet::new();
        let mut max_seq: Option<u64> = None;

        for (id, seq_opt) in &rec.rows {
            if !id.is_empty() && !seen_ids.insert(id.clone()) {
                st.push_violation(format!(
                    "[{}][{}][{}] LIST RPC DUPLICATE ROW ID in '{}' (scope='{}'): duplicate id='{}'",
                    rec.channel.as_str(),
                    rec.client_id,
                    rec.host_id,
                    rec.method,
                    rec.scope_id,
                    id,
                ));
            }
            if let Some(seq) = *seq_opt {
                if seq != u64::MAX && !seen_seqs.insert(seq) {
                    st.push_violation(format!(
                        "[{}][{}][{}] LIST RPC DUPLICATE SEQUENCE in '{}' (scope='{}'): duplicate seq={} (id='{}')",
                        rec.channel.as_str(),
                        rec.client_id,
                        rec.host_id,
                        rec.method,
                        rec.scope_id,
                        seq,
                        id,
                    ));
                }
                if let Some(after_seq) = rec.requested_after_sequence
                    && seq <= after_seq
                {
                    st.push_violation(format!(
                        "[{}][{}][{}] LIST RPC RETRANSMITTED ALREADY-SYNCED ROW in '{}' (scope='{}'): row id='{}' seq={} <= requested after_sequence={}",
                        rec.channel.as_str(),
                        rec.client_id,
                        rec.host_id,
                        rec.method,
                        rec.scope_id,
                        id,
                        seq,
                        after_seq,
                    ));
                }
                if seq != u64::MAX {
                    max_seq = Some(max_seq.map_or(seq, |cur| cur.max(seq)));
                }
            }
        }

        let scope_key = (
            rec.client_id.clone(),
            rec.host_id.clone(),
            rec.method.clone(),
            rec.scope_id.clone(),
        );

        // Track incremental `after_sequence` sync watermarks on sequence-ordered RPCs.
        if let Some(after_seq) = rec.requested_after_sequence {
            if let Some(&known_synced) = st.list_last_synced_seq.get(&scope_key)
                && after_seq >= known_synced
            {
                for (id, seq_opt) in &rec.rows {
                    if let Some(seq) = *seq_opt
                        && seq <= known_synced
                    {
                        st.push_violation(format!(
                            "[{}][{}][{}] LIST RPC INCREMENTAL RETRANSMISSION in '{}' (scope='{}'): row id='{}' seq={} <= last_synced_seq={}",
                            rec.channel.as_str(),
                            rec.client_id,
                            rec.host_id,
                            rec.method,
                            rec.scope_id,
                            id,
                            seq,
                            known_synced,
                        ));
                    }
                }
            }
            let new_watermark = max_seq.map_or(after_seq, |m| m.max(after_seq));
            st.list_last_synced_seq
                .entry(scope_key.clone())
                .and_modify(|cur| *cur = (*cur).max(new_watermark))
                .or_insert(new_watermark);
        } else if rec.requested_before_sequence.is_none()
            && let Some(m) = max_seq
        {
            st.list_last_synced_seq
                .entry(scope_key.clone())
                .and_modify(|cur| *cur = (*cur).max(m))
                .or_insert(m);
        }

        // Track cursor-based pagination walks (`card.list`) for cross-page duplicate row IDs.
        if rec.method == "card.list" {
            let is_continuation = rec
                .requested_cursor
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty());
            if !is_continuation {
                st.cursor_walk_seen_ids
                    .insert(scope_key.clone(), BTreeSet::new());
            }
            let seen_walk = st.cursor_walk_seen_ids.entry(scope_key).or_default();
            let mut dup_ids = Vec::new();
            for (id, _) in &rec.rows {
                if !id.is_empty() && !seen_walk.insert(id.clone()) && is_continuation {
                    dup_ids.push(id.clone());
                }
            }
            for id in dup_ids {
                st.push_violation(format!(
                    "[{}][{}][{}] CURSOR PAGINATION DUPLICATE ROW in '{}' (scope='{}'): row id='{}' retransmitted across cursor page (cursor={:?})",
                    rec.channel.as_str(),
                    rec.client_id,
                    rec.host_id,
                    rec.method,
                    rec.scope_id,
                    id,
                    rec.requested_cursor,
                ));
            }
        }
    }

    /// Marks an idle/unchanged window for `(client_id, host_id)` during which any repeated full
    /// `app.state` transfer with an identical `state_hash` is flagged as redundant.
    /// Pass `client_id = "*"` and/or `host_id = "*"` as a wildcard.
    pub fn set_idle_state_window(&self, client_id: &str, host_id: &str, active: bool) {
        let mut st = self.inner.lock().unwrap();
        let key = (client_id.to_owned(), host_id.to_owned());
        if active {
            st.idle_state_windows.insert(key);
        } else {
            st.idle_state_windows.remove(&key);
        }
    }

    /// Notes a cold client restart / cleared local snapshot cache for `(client_id, host_id)`,
    /// clearing the previous `last_app_state_hash` watermark so the single cold bootstrap fetch
    /// is not treated as a redundant transfer.
    pub fn note_client_reset(&self, client_id: &str, host_id: &str) {
        let mut st = self.inner.lock().unwrap();
        let epoch = st
            .client_reset_epochs
            .entry((client_id.to_owned(), host_id.to_owned()))
            .or_insert(0);
        *epoch = epoch.saturating_add(1);
        st.last_app_state_hash
            .retain(|(c, h, _), _| !(c == client_id && h == host_id));
        st.list_last_synced_seq
            .retain(|(c, h, _, _), _| !(c == client_id && h == host_id));
        st.cursor_walk_seen_ids
            .retain(|(c, h, _, _), _| !(c == client_id && h == host_id));
    }

    /// Notes a transient transport reconnect for `(client_id, host_id)` where the client's
    /// local snapshot cache, ETag, and `ReadCache` remain intact.
    ///
    /// Unlike [`Self::note_client_reset`], this preserves `last_app_state_hash`,
    /// `list_last_synced_seq`, `cursor_walk_seen_ids`, and `client_reset_epochs` so redundant
    /// full `app.state` transfers or duplicate list rows across reconnects are still caught,
    /// while permitting a fresh TCP/WS stream's `frame_seq` to start cleanly.
    pub fn note_transport_reconnect(&self, client_id: &str, host_id: &str) {
        let mut st = self.inner.lock().unwrap();
        st.last_frame_seq
            .retain(|(_, conn_id), _| !(conn_id.contains(client_id) && conn_id.contains(host_id)));
    }

    /// Records an `app.state` wire transfer and validates `if_none_match` / idle-window dedup.
    pub fn record_app_state_transfer(&self, rec: AppStateWireRecord) {
        let mut st = self.inner.lock().unwrap();
        st.app_state_transfers += 1;
        if rec.unchanged_flag {
            st.app_state_unchanged_hits += 1;
        }

        // 1. If client sent `if_none_match` matching server's `state_hash`, server MUST return `unchanged: true`.
        if let (Some(req_tag), Some(resp_hash)) = (
            rec.requested_if_none_match.as_deref(),
            rec.state_hash.as_deref(),
        ) && !req_tag.is_empty()
            && req_tag == resp_hash
            && !rec.unchanged_flag
        {
            st.push_app_state_violation(format!(
                "[{}][{}][{}] REDUNDANT FULL app.state TRANSFER: if_none_match='{}' matched server state_hash='{}' yet unchanged=false (bytes={})",
                rec.channel.as_str(),
                rec.client_id,
                rec.host_id,
                req_tag,
                resp_hash,
                rec.wire_bytes,
            ));
        }

        // 2. If server returned `unchanged: true`, it must NOT include a redundant full snapshot payload.
        if rec.unchanged_flag && rec.has_snapshot_payload {
            st.push_app_state_violation(format!(
                "[{}][{}][{}] REDUNDANT app.state PAYLOAD: unchanged=true response still carried full 'snapshot' object (bytes={})",
                rec.channel.as_str(),
                rec.client_id,
                rec.host_id,
                rec.wire_bytes,
            ));
        }

        // 3. Detect repeated full transfers of identical `state_hash` during idle/unchanged windows
        //    (or when client already holds that exact hash on the same view).
        let hash_key = (rec.client_id.clone(), rec.host_id.clone(), rec.view.clone());
        let in_idle_window = st
            .idle_state_windows
            .contains(&(rec.client_id.clone(), rec.host_id.clone()))
            || st
                .idle_state_windows
                .contains(&(rec.client_id.clone(), "*".to_owned()))
            || st
                .idle_state_windows
                .contains(&("*".to_owned(), rec.host_id.clone()))
            || st
                .idle_state_windows
                .contains(&("*".to_owned(), "*".to_owned()));

        if let Some(ref resp_hash) = rec.state_hash
            && !resp_hash.is_empty()
        {
            if !rec.unchanged_flag
                && st
                    .last_app_state_hash
                    .get(&hash_key)
                    .is_some_and(|prev| prev == resp_hash)
                && (in_idle_window || rec.had_if_none_match)
            {
                st.push_app_state_violation(format!(
                    "[{}][{}][{}] REDUNDANT IDENTICAL FULL app.state TRANSFER (view='{}'): state_hash='{}' transferred full again (idle_window={}, had_if_none_match={}, bytes={})",
                    rec.channel.as_str(),
                    rec.client_id,
                    rec.host_id,
                    rec.view,
                    resp_hash,
                    in_idle_window,
                    rec.had_if_none_match,
                    rec.wire_bytes,
                ));
            }
            st.last_app_state_hash.insert(hash_key, resp_hash.clone());
        }

        let reset_epoch = st
            .client_reset_epochs
            .get(&(rec.client_id.clone(), rec.host_id.clone()))
            .copied()
            .unwrap_or(0);
        st.app_state_records.push((reset_epoch, rec));
    }

    /// Unified wire hook for any RPC request/response JSON pair. Automatically inspects
    /// `app.state`, `chat.messages.list`, `timeline.list`, and `card.list`.
    pub fn record_rpc_response(
        &self,
        channel: WireChannel,
        client_id: &str,
        host_id: &str,
        method: &str,
        req: &Value,
        resp: &Value,
    ) {
        match method {
            "app.state" => {
                let wire_bytes = serde_json::to_vec(resp).map(|b| b.len()).unwrap_or(0);
                let requested_if_none_match = req
                    .get("if_none_match")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let unchanged_flag = resp
                    .get("unchanged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let has_snapshot_payload = resp.get("snapshot").is_some_and(|v| !v.is_null());
                let state_hash = resp
                    .get("state_hash")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        resp.get("snapshot")
                            .and_then(|s| s.get("state_hash"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned);
                let view = req
                    .get("view")
                    .and_then(Value::as_str)
                    .unwrap_or("full")
                    .to_owned();
                self.record_app_state_transfer(AppStateWireRecord {
                    channel,
                    client_id: client_id.to_owned(),
                    host_id: host_id.to_owned(),
                    view,
                    had_if_none_match: requested_if_none_match.is_some(),
                    requested_if_none_match,
                    unchanged_flag,
                    has_snapshot_payload,
                    state_hash,
                    wire_bytes,
                });
            }
            "chat.messages.list" => {
                let scope_id = req
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rows = resp
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|m| {
                                (
                                    m.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                                    m.get("sequence").and_then(Value::as_u64),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.record_list_rpc(ListRpcWireRecord {
                    channel,
                    client_id: client_id.to_owned(),
                    host_id: host_id.to_owned(),
                    method: method.to_owned(),
                    scope_id,
                    requested_after_sequence: req.get("after_sequence").and_then(Value::as_u64),
                    requested_before_sequence: req.get("before_sequence").and_then(Value::as_u64),
                    requested_cursor: None,
                    rows,
                });
            }
            "timeline.list" => {
                let scope_id = req
                    .get("card_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rows = resp
                    .get("events")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|e| {
                                (
                                    e.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                                    e.get("sequence").and_then(Value::as_u64),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.record_list_rpc(ListRpcWireRecord {
                    channel,
                    client_id: client_id.to_owned(),
                    host_id: host_id.to_owned(),
                    method: method.to_owned(),
                    scope_id,
                    requested_after_sequence: req.get("after_sequence").and_then(Value::as_u64),
                    requested_before_sequence: req.get("before_sequence").and_then(Value::as_u64),
                    requested_cursor: None,
                    rows,
                });
            }
            "card.list" => {
                let scope_id = req
                    .get("project_id")
                    .and_then(Value::as_str)
                    .unwrap_or("*")
                    .to_owned();
                let arr_opt = resp
                    .get("cards")
                    .or_else(|| resp.get("items"))
                    .and_then(Value::as_array);
                let rows = arr_opt
                    .map(|arr| {
                        arr.iter()
                            .map(|c| {
                                (
                                    c.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                                    None,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.record_list_rpc(ListRpcWireRecord {
                    channel,
                    client_id: client_id.to_owned(),
                    host_id: host_id.to_owned(),
                    method: method.to_owned(),
                    scope_id,
                    requested_after_sequence: None,
                    requested_before_sequence: None,
                    requested_cursor: req.get("cursor").and_then(Value::as_str).map(str::to_owned),
                    rows,
                });
            }
            _ => {}
        }
    }

    /// Asserts zero redundant full `app.state` transfers:
    /// 1. Every `if_none_match` matching server `state_hash` returned `unchanged: true`.
    /// 2. No `unchanged: true` response carried a full `snapshot` payload.
    /// 3. No consecutive full identical `state_hash` transfers occurred for the same
    ///    `(client_id, host_id, view)` without an intervening state change.
    pub fn assert_no_redundant_full_state_transfers(&self) -> Result<(), String> {
        let st = self.inner.lock().unwrap();
        let mut errs = st.app_state_violations.clone();
        let mut last_full_hash: BTreeMap<(String, String, String, u64), String> = BTreeMap::new();
        for (reset_epoch, rec) in &st.app_state_records {
            let key = (
                rec.client_id.clone(),
                rec.host_id.clone(),
                rec.view.clone(),
                *reset_epoch,
            );
            if let Some(ref hash) = rec.state_hash
                && !hash.is_empty()
            {
                if !rec.unchanged_flag {
                    if last_full_hash.get(&key).is_some_and(|prev| prev == hash) {
                        let msg = format!(
                            "[{}][{}][{}] REDUNDANT CONSECUTIVE FULL app.state TRANSFER (view='{}'): identical state_hash='{}' transferred full twice (had_if_none_match={}, bytes={})",
                            rec.channel.as_str(),
                            rec.client_id,
                            rec.host_id,
                            rec.view,
                            hash,
                            rec.had_if_none_match,
                            rec.wire_bytes,
                        );
                        if !errs.contains(&msg) {
                            errs.push(msg);
                        }
                    }
                    last_full_hash.insert(key, hash.clone());
                } else {
                    last_full_hash.insert(key, hash.clone());
                }
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "app.state redundant full-transfer audit failed ({} violation(s)):\n  - {}",
                errs.len(),
                errs.join("\n  - ")
            ))
        }
    }

    /// Asserts that zero wire-level duplicate transmission violations occurred across all domains,
    /// including redundant consecutive full `app.state` transfers.
    pub fn assert_all_clean(&self) -> Result<(), String> {
        {
            let st = self.inner.lock().unwrap();
            if !st.violations.is_empty() {
                return Err(format!(
                    "WireDedupAudit detected {} violation(s) [chat_deltas={}, full_msgs={}, state_changed={}, list_rpcs={}, app_state={}]:\n  - {}",
                    st.violations.len(),
                    st.chat_delta_frames,
                    st.full_message_frames,
                    st.state_changed_frames,
                    st.list_rpc_responses,
                    st.app_state_transfers,
                    st.violations.join("\n  - "),
                ));
            }
        }
        self.assert_no_redundant_full_state_transfers()
    }

    /// Returns per-domain summary counters.
    pub fn summary(&self) -> WireDedupSummary {
        let st = self.inner.lock().unwrap();
        WireDedupSummary {
            chat_delta_frames: st.chat_delta_frames,
            full_message_frames: st.full_message_frames,
            state_changed_frames: st.state_changed_frames,
            list_rpc_responses: st.list_rpc_responses,
            app_state_transfers: st.app_state_transfers,
            app_state_unchanged_hits: st.app_state_unchanged_hits,
            violations: st.violations.len(),
        }
    }

    /// Returns a cloned snapshot of all recorded violation messages.
    pub fn violations(&self) -> Vec<String> {
        self.inner.lock().unwrap().violations.clone()
    }

    /// Formats a compact one-line deterministic summary of wire dedup counters.
    pub fn format_report(&self) -> String {
        let s = self.summary();
        format!(
            "WireDedupAudit: chat_delta_frames={}, full_message_frames={}, state_changed_frames={}, list_rpc_responses={}, app_state_transfers={} (304_hits={}), violations={}",
            s.chat_delta_frames,
            s.full_message_frames,
            s.state_changed_frames,
            s.list_rpc_responses,
            s.app_state_transfers,
            s.app_state_unchanged_hits,
            s.violations,
        )
    }
}
