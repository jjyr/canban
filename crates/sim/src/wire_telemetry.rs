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
use std::{cell::RefCell, collections::BTreeMap, fmt::Write as _, io::Write as _};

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
